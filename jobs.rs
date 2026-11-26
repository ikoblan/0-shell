//! Job control for 0-shell (Rust + libc).
//!
//! Cargo.toml:  libc = "0.2"
//!
//! Design:
//!  * The shell is its own process-group leader and owns the terminal.
//!  * Every pipeline = one process group = one `Job`. pgid = pid of 1st process.
//!  * The shell IGNORES SIGINT/SIGQUIT/SIGTSTP/SIGTTIN/SIGTTOU, so Ctrl+C / Ctrl+Z
//!    only ever hit the foreground job (children reset these to SIG_DFL).
//!  * SIGCHLD handler only sets an atomic flag (async-signal-safe); the actual
//!    reaping happens with waitpid() in normal code => no zombies, no races.

use libc::{self, c_int, pid_t};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

const TTY: c_int = libc::STDIN_FILENO;

static SIGCHLD_SEEN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigchld(_: c_int) {
    SIGCHLD_SEEN.store(true, Ordering::Relaxed);
}

// ───────────────────────────── data model ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProcState {
    Running,
    Stopped(i32),
    Exited(i32),
    Signaled(i32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JobState {
    Running,
    Stopped,
    Done(i32),
    Terminated,
}

pub struct Process {
    pub pid: pid_t,
    pub state: ProcState,
}

pub struct Job {
    pub id: usize,
    pub pgid: pid_t,
    pub cmd: String, // command text WITHOUT trailing '&'
    pub procs: Vec<Process>,
    pub notified: bool,
    tmodes: Option<libc::termios>, // terminal modes saved when stopped
}

impl Job {
    pub fn state(&self) -> JobState {
        let finished =
            |p: &Process| matches!(p.state, ProcState::Exited(_) | ProcState::Signaled(_));
        if self.procs.iter().all(finished) {
            return match self.procs.last().map(|p| p.state) {
                Some(ProcState::Signaled(_)) => JobState::Terminated,
                Some(ProcState::Exited(c)) => JobState::Done(c),
                _ => JobState::Done(0),
            };
        }
        if self.procs.iter().any(|p| p.state == ProcState::Running) {
            JobState::Running
        } else {
            JobState::Stopped
        }
    }

    fn exit_status(&self) -> i32 {
        match self.procs.last().map(|p| p.state) {
            Some(ProcState::Exited(c)) => c,
            Some(ProcState::Signaled(s)) | Some(ProcState::Stopped(s)) => 128 + s,
            _ => 0,
        }
    }
}

// ───────────────────────────── job table ─────────────────────────────

pub struct JobTable {
    jobs: Vec<Job>,
    order: Vec<usize>, // recency list: last = current (+), second last = previous (-)
    next_id: usize,
    interactive: bool,
    shell_pgid: pid_t,
    shell_tmodes: libc::termios,
}

impl JobTable {
    /// Call once at startup, before the read loop.
    pub fn init() -> io::Result<Self> {
        let interactive = unsafe { libc::isatty(TTY) } == 1;
        let mut shell_pgid = unsafe { libc::getpgrp() };
        let mut tmodes: libc::termios = unsafe { std::mem::zeroed() };

        if interactive {
            unsafe {
                // Wait until we are in the foreground (e.g. started from another shell's job).
                while libc::tcgetpgrp(TTY) != libc::getpgrp() {
                    libc::kill(-libc::getpgrp(), libc::SIGTTIN);
                }
                for s in [
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTSTP,
                    libc::SIGTTIN,
                    libc::SIGTTOU,
                ] {
                    libc::signal(s, libc::SIG_IGN);
                }
                install_sigchld();

                shell_pgid = libc::getpid();
                if libc::setpgid(shell_pgid, shell_pgid) < 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::tcsetpgrp(TTY, shell_pgid);
                libc::tcgetattr(TTY, &mut tmodes);
            }
        }
        Ok(JobTable {
            jobs: vec![],
            order: vec![],
            next_id: 1,
            interactive,
            shell_pgid,
            shell_tmodes: tmodes,
        })
    }

    pub fn is_interactive(&self) -> bool {
        self.interactive
    }

    // ───────────── launching ─────────────

    /// Register a freshly spawned pipeline and either run it in the foreground
    /// (blocks, returns exit status) or announce it as background (`[id] pid`).
    ///
    /// `pids` are the children already forked (each calls `prepare_child(0, ..)` first);
    /// the job's pgid is pids[0]. `cmd` is the text without the trailing `&`.
    pub fn launch(&mut self, pids: Vec<pid_t>, cmd: String, background: bool) -> i32 {
        let pgid = pids[0];
        for &p in &pids {
            // Both parent and child call setpgid to avoid a race; errors are expected after exec.
            unsafe { libc::setpgid(p, pgid) };
        }
        let id = self.next_id;
        self.next_id += 1;
        self.jobs.push(Job {
            id,
            pgid,
            cmd,
            procs: pids
                .iter()
                .map(|&pid| Process {
                    pid,
                    state: ProcState::Running,
                })
                .collect(),
            notified: false,
            tmodes: None,
        });
        self.order.push(id);

        if background {
            println!("[{}] {}", id, pids[pids.len() - 1]);
            0
        } else {
            if self.interactive {
                unsafe { libc::tcsetpgrp(TTY, pgid) };
            }
            self.wait_foreground(id)
        }
    }

    // ───────────── waiting / reaping ─────────────

    fn wait_foreground(&mut self, id: usize) -> i32 {
        loop {
            match self.find(id).map(|j| j.state()) {
                Some(JobState::Running) => {}
                _ => break, // stopped, finished, or gone
            }
            let mut st: c_int = 0;
            let pid = unsafe { libc::waitpid(-1, &mut st, libc::WUNTRACED) };
            if pid > 0 {
                self.apply_status(pid, st);
            } else if pid == -1 {
                match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINTR) => continue,
                    _ => {
                        // ECHILD: children vanished (reaped elsewhere); consider job finished.
                        if let Some(j) = self.find_mut(id) {
                            for p in &mut j.procs {
                                if p.state == ProcState::Running {
                                    p.state = ProcState::Exited(0);
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }

        // Take the terminal back and restore the shell's modes.
        if self.interactive {
            unsafe { libc::tcsetpgrp(TTY, self.shell_pgid) };
        }

        let (state, status, line) = match self.find(id) {
            Some(j) => (j.state(), j.exit_status(), self.format_line(j, false)),
            None => return 0,
        };

        if state == JobState::Stopped {
            if self.interactive {
                let mut t: libc::termios = unsafe { std::mem::zeroed() };
                unsafe {
                    libc::tcgetattr(TTY, &mut t);
                    libc::tcsetattr(TTY, libc::TCSADRAIN, &self.shell_tmodes);
                }
                if let Some(j) = self.find_mut(id) {
                    j.tmodes = Some(t);
                }
            }
            println!("\n{}", line);
            if let Some(j) = self.find_mut(id) {
                j.notified = true;
            }
            self.touch(id);
        } else {
            if self.interactive {
                unsafe { libc::tcsetattr(TTY, libc::TCSADRAIN, &self.shell_tmodes) };
            }
            // The tty echoes "^C" without a newline; start the next output on a fresh line.
            let killed_by_sigint = self.find(id).map_or(false, |j| {
                j.procs
                    .iter()
                    .any(|p| p.state == ProcState::Signaled(libc::SIGINT))
            });
            if killed_by_sigint {
                println!();
            }
            self.remove(id);
        }
        status
    }

    /// Non-blocking reap of every child that changed state.
    pub fn reap_nonblocking(&mut self) {
        SIGCHLD_SEEN.store(false, Ordering::Relaxed);
        loop {
            let mut st: c_int = 0;
            let pid = unsafe {
                libc::waitpid(
                    -1,
                    &mut st,
                    libc::WNOHANG | libc::WUNTRACED | libc::WCONTINUED,
                )
            };
            if pid <= 0 {
                break;
            }
            self.apply_status(pid, st);
        }
    }

    fn apply_status(&mut self, pid: pid_t, st: c_int) {
        let new = if libc::WIFEXITED(st) {
            ProcState::Exited(libc::WEXITSTATUS(st))
        } else if libc::WIFSIGNALED(st) {
            ProcState::Signaled(libc::WTERMSIG(st))
        } else if libc::WIFSTOPPED(st) {
            ProcState::Stopped(libc::WSTOPSIG(st))
        } else if libc::WIFCONTINUED(st) {
            ProcState::Running
        } else {
            return;
        };
        let mut stopped_id = None;
        for j in &mut self.jobs {
            if let Some(p) = j.procs.iter_mut().find(|p| p.pid == pid) {
                p.state = new;
                if new != ProcState::Running {
                    j.notified = false;
                }
                if matches!(new, ProcState::Stopped(_)) {
                    stopped_id = Some(j.id);
                }
                break;
            }
        }
        if let Some(id) = stopped_id {
            self.touch(id);
        }
    }

    /// Call right before printing each prompt: reaps, then reports Done/Stopped/Terminated once.
    pub fn notify(&mut self) {
        self.reap_nonblocking();
        let mut lines = vec![];
        let mut remove = vec![];
        for j in &mut self.jobs {
            let s = j.state();
            if s == JobState::Running || j.notified {
                continue;
            }
            j.notified = true;
            lines.push((j.id, s));
            if s != JobState::Stopped {
                remove.push(j.id);
            }
        }
        for (id, _) in &lines {
            if let Some(j) = self.find(*id) {
                println!("{}", self.format_line(j, false));
            }
        }
        for id in remove {
            self.remove(id);
        }
    }

    // ───────────── builtins ─────────────

    pub fn builtin_jobs(&mut self, args: &[String]) -> i32 {
        self.reap_nonblocking();
        let long = args.iter().any(|a| a == "-l");

        let lines: Vec<String> = self
            .jobs
            .iter()
            .map(|j| self.format_line(j, long))
            .collect();
        for line in lines {
            println!("{}", line);
        }

        let mut done = vec![];
        for j in &mut self.jobs {
            j.notified = true; // `jobs` already told the user about every state
            if matches!(j.state(), JobState::Done(_) | JobState::Terminated) {
                done.push(j.id);
            }
        }
        for id in done {
            self.remove(id);
        }
        0
    }

    pub fn builtin_fg(&mut self, args: &[String]) -> i32 {
        let id = match self.resolve(args.first().map(|s| s.as_str())) {
            Ok(id) => id,
            Err(e) => return err("fg", &e),
        };
        let (pgid, cmd, tm) = {
            let j = self.find_mut(id).unwrap();
            for p in &mut j.procs {
                if matches!(p.state, ProcState::Stopped(_)) {
                    p.state = ProcState::Running;
                }
            }
            j.notified = false;
            (j.pgid, j.cmd.clone(), j.tmodes)
        };
        println!("{}", cmd);
        self.touch(id);
        if self.interactive {
            unsafe {
                if let Some(t) = tm {
                    libc::tcsetattr(TTY, libc::TCSADRAIN, &t);
                }
                libc::tcsetpgrp(TTY, pgid); // give the job the terminal BEFORE continuing it
            }
        }
        unsafe { libc::kill(-pgid, libc::SIGCONT) };
        self.wait_foreground(id)
    }

    pub fn builtin_bg(&mut self, args: &[String]) -> i32 {
        let id = match self.resolve(args.first().map(|s| s.as_str())) {
            Ok(id) => id,
            Err(e) => return err("bg", &e),
        };
        let (pgid, line) = {
            let j = self.find_mut(id).unwrap();
            for p in &mut j.procs {
                if matches!(p.state, ProcState::Stopped(_)) {
                    p.state = ProcState::Running;
                }
            }
            j.notified = false;
            (j.pgid, format!("[{}]{} {} &", j.id, '+', j.cmd))
        };
        self.touch(id);
        println!("{}", line);
        unsafe { libc::kill(-pgid, libc::SIGCONT) };
        0
    }

    /// kill [-SIGNAL|-N] <pid | %job>...
    pub fn builtin_kill(&mut self, args: &[String]) -> i32 {
        let mut sig = libc::SIGTERM;
        let mut targets: Vec<&String> = vec![];
        for a in args {
            if targets.is_empty() && a.len() > 1 && a.starts_with('-') {
                match parse_signal(&a[1..]) {
                    Some(s) => sig = s,
                    None => return err("kill", &format!("invalid signal: {}", a)),
                }
            } else {
                targets.push(a);
            }
        }
        if targets.is_empty() {
            return err("kill", "usage: kill [-signal] <pid | %job_id> ...");
        }

        let mut status = 0;
        for t in targets {
            let (pid, pgid, stopped) = if t.starts_with('%') {
                match self.resolve(Some(t)) {
                    Ok(id) => {
                        let j = self.find(id).unwrap();
                        (-j.pgid, j.pgid, j.state() == JobState::Stopped)
                    }
                    Err(e) => {
                        status = err("kill", &e);
                        continue;
                    }
                }
            } else {
                match t.parse::<pid_t>() {
                    Ok(p) => {
                        let job = self
                            .jobs
                            .iter()
                            .find(|j| j.procs.iter().any(|q| q.pid == p));
                        (
                            p,
                            job.map_or(0, |j| j.pgid),
                            job.map_or(false, |j| j.state() == JobState::Stopped),
                        )
                    }
                    Err(_) => {
                        status = err("kill", &format!("invalid pid or job spec: {}", t));
                        continue;
                    }
                }
            };
            if unsafe { libc::kill(pid, sig) } < 0 {
                status = err("kill", &format!("{}: {}", t, io::Error::last_os_error()));
                continue;
            }
            // A stopped process won't act on a pending SIGTERM until it is continued.
            if stopped
                && sig != libc::SIGCONT
                && sig != libc::SIGSTOP
                && sig != libc::SIGTSTP
                && sig != 0
            {
                let target = if pgid != 0 && pid < 0 { -pgid } else { pid };
                unsafe { libc::kill(target, libc::SIGCONT) };
            }
        }
        // Give the kernel a moment so the status change is reported at the very next prompt.
        if sig != 0 {
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                self.reap_nonblocking();
            }
        }
        status
    }

    /// Call on shell exit: don't leave stopped/background jobs orphaned.
    pub fn shutdown(&mut self) {
        for j in &self.jobs {
            unsafe {
                libc::kill(-j.pgid, libc::SIGHUP);
                libc::kill(-j.pgid, libc::SIGCONT);
            }
        }
        self.reap_nonblocking();
    }

    // ───────────── helpers ─────────────

    fn find(&self, id: usize) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }
    fn find_mut(&mut self, id: usize) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }
    fn touch(&mut self, id: usize) {
        self.order.retain(|&x| x != id);
        self.order.push(id);
    }
    fn remove(&mut self, id: usize) {
        self.jobs.retain(|j| j.id != id);
        self.order.retain(|&x| x != id);
        // next id = highest live id + 1, so finished foreground jobs don't burn numbers
        self.next_id = self.jobs.iter().map(|j| j.id).max().map_or(1, |m| m + 1);
    }

    fn resolve(&self, spec: Option<&str>) -> Result<usize, String> {
        let cur = self.order.last().copied();
        let prev = if self.order.len() >= 2 {
            Some(self.order[self.order.len() - 2])
        } else {
            None
        };
        match spec {
            None | Some("%") | Some("%%") | Some("%+") => {
                cur.ok_or_else(|| "no current job".into())
            }
            Some("%-") => prev.ok_or_else(|| "no previous job".into()),
            Some(s) if s.starts_with('%') => {
                let n: usize = s[1..]
                    .parse()
                    .map_err(|_| format!("{}: invalid job spec", s))?;
                self.find(n)
                    .map(|j| j.id)
                    .ok_or_else(|| format!("{}: no such job", s))
            }
            Some(s) => Err(format!("{}: job spec must look like %N", s)),
        }
    }

    fn mark(&self, id: usize) -> char {
        let n = self.order.len();
        if n >= 1 && self.order[n - 1] == id {
            '+'
        } else if n >= 2 && self.order[n - 2] == id {
            '-'
        } else {
            ' '
        }
    }

    /// `[1]-  Running                 cmd &`   /   `[1]- 8287 Running                 cmd &` (-l)
    fn format_line(&self, j: &Job, long: bool) -> String {
        let s = j.state();
        let status = match s {
            JobState::Running => "Running".to_string(),
            JobState::Stopped => "Stopped".to_string(),
            JobState::Done(0) => "Done".to_string(),
            JobState::Done(c) => format!("Exit {}", c),
            JobState::Terminated => "Terminated".to_string(),
        };
        let cmd = if s == JobState::Running {
            format!("{} &", j.cmd)
        } else {
            j.cmd.clone()
        };
        let mark = self.mark(j.id);
        if long {
            let mut out = format!(
                "[{}]{} {} {:<24}{}",
                j.id, mark, j.procs[0].pid, status, cmd
            );
            for p in j.procs.iter().skip(1) {
                out.push_str(&format!("\n     {}", p.pid));
            }
            out
        } else {
            format!("[{}]{}  {:<24}{}", j.id, mark, status, cmd)
        }
    }
}

// ───────────────────────────── free functions ─────────────────────────────

/// Call in EVERY forked child, right after `fork()` and before doing any work.
/// `pgid` = 0 for the first process of a pipeline, otherwise the first child's pid.
pub fn prepare_child(pgid: pid_t, foreground: bool, interactive: bool) -> io::Result<()> {
    unsafe {
        let pg = if pgid == 0 { libc::getpid() } else { pgid };
        libc::setpgid(0, pg);
        if foreground && interactive {
            libc::tcsetpgrp(TTY, pg); // SIGTTOU is still ignored here, so this can't stop us
        }
        for s in [
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGCHLD,
            libc::SIGPIPE, // Rust's runtime ignores SIGPIPE
        ] {
            libc::signal(s, libc::SIG_DFL);
        }
    }
    Ok(())
}

unsafe fn install_sigchld() {
    let mut sa: libc::sigaction = std::mem::zeroed();
    sa.sa_sigaction = on_sigchld as extern "C" fn(c_int) as usize;
    libc::sigemptyset(&mut sa.sa_mask);
    sa.sa_flags = libc::SA_RESTART;
    libc::sigaction(libc::SIGCHLD, &sa, std::ptr::null_mut());
}

fn parse_signal(s: &str) -> Option<c_int> {
    if let Ok(n) = s.parse::<c_int>() {
        return Some(n);
    }
    let name = s.trim_start_matches("SIG").to_ascii_uppercase();
    Some(match name.as_str() {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "KILL" => libc::SIGKILL,
        "TERM" => libc::SIGTERM,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "CONT" => libc::SIGCONT,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        _ => return None,
    })
}

fn err(cmd: &str, msg: &str) -> i32 {
    let _ = writeln!(io::stderr(), "{}: {}", cmd, msg);
    1
}
