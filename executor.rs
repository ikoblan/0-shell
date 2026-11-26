//! Process execution: fork, redirections, builtin dispatch, job-control hookup.
//!
//! Policy:
//!  * `cd`, `exit` and the job builtins (`jobs`, `fg`, `bg`, `kill`) run INSIDE the shell
//!    process (they must change shell state) when used in the foreground.
//!  * Every other builtin and external command (ls, cat, sleep, bash, ...) runs in a
//!    forked child in its own process group, so it can be backgrounded, stopped with Ctrl+Z and killed.
//!  * Unknown names or external binaries are resolved via PATH.

use crate::commands::{self, Flow};
use crate::jobs::{prepare_child, JobTable};
use crate::parser::{Command, RedirKind};
use std::env;
use std::ffi::CString;
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::Command as StdCommand;

/// Names implemented natively in `commands/`. Keep in sync with `commands/mod.rs`.
const BUILTINS: &[&str] = &[
    "cat", "cd", "cp", "echo", "ls", "mkdir", "mv", "pwd", "rm", "sleep", "exit",
];

/// Runs one command. Returns `Some(code)` if the shell must exit.
pub fn run(jobs: &mut JobTable, cmd: &Command) -> Option<i32> {
    if cmd.argv.is_empty() {
        return None;
    }

    let name = cmd.argv[0].as_str();
    let args = &cmd.argv[1..];

    if !cmd.background {
        match name {
            "jobs" => {
                jobs.builtin_jobs(args);
                return None;
            }
            "fg" => {
                jobs.builtin_fg(args);
                return None;
            }
            "bg" => {
                jobs.builtin_bg(args);
                return None;
            }
            "kill" => {
                jobs.builtin_kill(args);
                return None;
            }
            "cd" | "exit" => {
                if let Flow::Exit(code) = commands::execute(&cmd.argv) {
                    jobs.shutdown();
                    return Some(code);
                }
                return None;
            }
            _ => {}
        }
    }

    // Flush our buffers first, otherwise the child would inherit and re-print them.
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();

    match unsafe { libc::fork() } {
        -1 => {
            eprintln!("0-shell: fork failed: {}", io::Error::last_os_error());
            None
        }
        0 => child_main(cmd, jobs.is_interactive()),
        pid => {
            jobs.launch(vec![pid], cmd.text.clone(), cmd.background);
            None
        }
    }
}

/// Runs in the forked child; never returns.
fn child_main(cmd: &Command, interactive: bool) -> ! {
    // New process group (+ terminal if foreground), default signal dispositions.
    let _ = prepare_child(0, !cmd.background, interactive);

    // Redirections are applied left to right: `2>1 >/dev/null` behaves like in sh.
    for r in &cmd.redirs {
        let flags = match r.kind {
            RedirKind::In => libc::O_RDONLY,
            RedirKind::Out => libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
            RedirKind::Append => libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
        };
        let path = CString::new(r.target.as_str()).unwrap_or_default();
        let fd = unsafe { libc::open(path.as_ptr(), flags, 0o644 as libc::c_uint) };
        if fd < 0 {
            eprintln!("0-shell: {}: {}", r.target, io::Error::last_os_error());
            unsafe { libc::_exit(1) };
        }
        if fd != r.fd {
            unsafe {
                libc::dup2(fd, r.fd);
                libc::close(fd);
            }
        }
    }

    let name = &cmd.argv[0];
    let args = &cmd.argv[1..];

    // A panic must NOT unwind back into the shell's main loop inside the child.
    let ok = catch_unwind(AssertUnwindSafe(|| {
        if BUILTINS.contains(&name.as_str()) {
            let _ = commands::execute(&cmd.argv);
        } else {
            // Ищем и запускаем внешние команды (включая bash) через системный PATH
            let mut command = StdCommand::new(name);
            command.args(args);
            let err = command.exec(); // exec заменяет процесс дочерним

            // Если exec вернул ошибку, значит команда не найдена или не может быть запущена
            eprintln!("0-shell: {}: {}", name, err);
            std::process::exit(127);
        }
    }))
    .is_ok();

    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    unsafe { libc::_exit(if ok { 0 } else { 1 }) }
}
