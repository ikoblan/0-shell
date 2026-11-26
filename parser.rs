//! Command line parser: quotes, escapes, `$VAR`, `~`, `;` chaining,
//! `&` (background) and redirections (`<`, `>`, `>>`, `2>`, `2>>`).

use std::env;
use std::iter::Peekable;
use std::str::Chars;

#[derive(Debug)]
pub enum ParseError {
    UnterminatedQuote,
    MissingRedirectTarget,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RedirKind {
    In,
    Out,
    Append,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Redir {
    pub fd: i32,
    pub kind: RedirKind,
    pub target: String,
}

/// One simple command.
#[derive(Debug, Default, Clone)]
pub struct Command {
    pub argv: Vec<String>,
    pub redirs: Vec<Redir>,
    pub background: bool,
    /// Command text without the trailing `&` (shown by `jobs`).
    pub text: String,
}

struct State {
    cmd: Command,
    pending: Option<(i32, RedirKind)>,
    current: String,
    in_word: bool,
    quoted: bool,
}

impl State {
    fn new() -> Self {
        State {
            cmd: Command::default(),
            pending: None,
            current: String::new(),
            in_word: false,
            quoted: false,
        }
    }

    fn finish_word(&mut self) {
        if !self.in_word {
            return;
        }
        let w = std::mem::take(&mut self.current);
        self.in_word = false;
        self.quoted = false;
        if !self.cmd.text.is_empty() {
            self.cmd.text.push(' ');
        }
        match self.pending.take() {
            Some((fd, kind)) => {
                let (op, default_fd) = match kind {
                    RedirKind::In => ("<", 0),
                    RedirKind::Out => (">", 1),
                    RedirKind::Append => (">>", 1),
                };
                if fd != default_fd {
                    self.cmd.text.push_str(&fd.to_string());
                }
                self.cmd.text.push_str(op);
                self.cmd.text.push_str(&display_word(&w));
                self.cmd.redirs.push(Redir {
                    fd,
                    kind,
                    target: w,
                });
            }
            None => {
                self.cmd.text.push_str(&display_word(&w));
                self.cmd.argv.push(w);
            }
        }
    }

    fn end_command(&mut self, out: &mut Vec<Command>) {
        let cmd = std::mem::take(&mut self.cmd);
        if !cmd.argv.is_empty() {
            out.push(cmd);
        }
    }
}

/// Re-quotes a word for display in `jobs` output.
fn display_word(w: &str) -> String {
    let special = w.is_empty()
        || w.chars()
            .any(|c| c.is_whitespace() || "'\"\\;&<>|$".contains(c));
    if special {
        format!("'{}'", w.replace('\'', "'\\''"))
    } else {
        w.to_string()
    }
}

/// Splits a line into commands (separated by unquoted `;` or `&`).
pub fn parse(line: &str) -> Result<Vec<Command>, ParseError> {
    let mut out: Vec<Command> = Vec::new();
    let mut st = State::new();
    let mut chars = line.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                st.in_word = true;
                st.quoted = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => st.current.push(ch),
                        None => return Err(ParseError::UnterminatedQuote),
                    }
                }
            }
            '"' => {
                st.in_word = true;
                st.quoted = true;
                parse_double_quoted(&mut chars, &mut st.current)?;
            }
            '\\' => {
                st.in_word = true;
                st.quoted = true;
                match chars.next() {
                    Some('\n') => {}
                    Some(next) => st.current.push(next),
                    None => st.current.push('\\'),
                }
            }
            '$' => {
                expand_variable(&mut chars, &mut st.current);
                if !st.current.is_empty() {
                    st.in_word = true;
                }
            }
            '~' if !st.in_word && tilde_is_home(chars.peek().copied()) => {
                st.in_word = true;
                st.current
                    .push_str(&env::var("HOME").unwrap_or_else(|_| "~".to_string()));
            }
            ';' | '&' => {
                st.finish_word();
                if st.pending.is_some() {
                    return Err(ParseError::MissingRedirectTarget);
                }
                if c == '&' {
                    st.cmd.background = true;
                }
                st.end_command(&mut out);
            }
            '<' | '>' => {
                let mut fd = if c == '<' { 0 } else { 1 };
                // `2>file` / `1>file`: a bare unquoted digit right before `>` is the fd.
                if c == '>' && st.in_word && !st.quoted && (st.current == "1" || st.current == "2")
                {
                    fd = st.current.parse().unwrap_or(1);
                    st.current.clear();
                    st.in_word = false;
                } else {
                    st.finish_word();
                }
                if st.pending.is_some() {
                    return Err(ParseError::MissingRedirectTarget);
                }
                let kind = if c == '<' {
                    RedirKind::In
                } else if chars.peek() == Some(&'>') {
                    chars.next();
                    RedirKind::Append
                } else {
                    RedirKind::Out
                };
                st.pending = Some((fd, kind));
            }
            c if c.is_whitespace() => st.finish_word(),
            c => {
                st.in_word = true;
                st.current.push(c);
            }
        }
    }
    st.finish_word();
    if st.pending.is_some() {
        return Err(ParseError::MissingRedirectTarget);
    }
    st.end_command(&mut out);
    Ok(out)
}

fn tilde_is_home(next: Option<char>) -> bool {
    match next {
        None => true,
        Some(c) => c == '/' || c == ';' || c == '&' || c == '<' || c == '>' || c.is_whitespace(),
    }
}

fn parse_double_quoted(
    chars: &mut Peekable<Chars>,
    current: &mut String,
) -> Result<(), ParseError> {
    loop {
        match chars.next() {
            Some('"') => return Ok(()),
            Some('\\') => match chars.peek().copied() {
                Some(next) if next == '"' || next == '\\' || next == '$' => {
                    current.push(next);
                    chars.next();
                }
                Some('\n') => {
                    chars.next();
                }
                _ => current.push('\\'),
            },
            Some('$') => expand_variable(chars, current),
            Some(ch) => current.push(ch),
            None => return Err(ParseError::UnterminatedQuote),
        }
    }
}

/// Called right after a `$` was consumed; appends the variable's value.
fn expand_variable(chars: &mut Peekable<Chars>, out: &mut String) {
    let mut name = String::new();
    if chars.peek() == Some(&'{') {
        chars.next();
        let mut closed = false;
        for c in chars.by_ref() {
            if c == '}' {
                closed = true;
                break;
            }
            name.push(c);
        }
        if !closed {
            out.push_str("${");
            out.push_str(&name);
            return;
        }
    } else {
        while let Some(&c) = chars.peek() {
            if c.is_alphanumeric() || c == '_' {
                name.push(c);
                chars.next();
            } else {
                break;
            }
        }
        if name.is_empty() {
            out.push('$');
            return;
        }
    }
    out.push_str(&env::var(&name).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argvs(s: &str) -> Vec<Vec<String>> {
        parse(s).unwrap().into_iter().map(|c| c.argv).collect()
    }

    #[test]
    fn quotes_and_chaining() {
        assert_eq!(
            argvs("echo \"Hello   There\""),
            vec![vec!["echo", "Hello   There"]]
        );
        assert_eq!(
            argvs("a b; c 'd e'"),
            vec![vec!["a", "b"], vec!["c", "d e"]]
        );
        assert_eq!(argvs("echo \"\""), vec![vec!["echo", ""]]);
    }

    #[test]
    fn unterminated() {
        assert!(parse("echo \"abc").is_err());
    }

    #[test]
    fn background() {
        let c = parse("sleep 50 &").unwrap();
        assert_eq!(c.len(), 1);
        assert!(c[0].background);
        assert_eq!(c[0].text, "sleep 50");
        let c = parse("sleep 1 & echo hi").unwrap();
        assert!(c[0].background && !c[1].background);
        assert!(!parse("echo '&'").unwrap()[0].background);
    }

    #[test]
    fn redirections() {
        let c = parse("ls -lRr / 2>1 >/dev/null &").unwrap();
        assert_eq!(c[0].argv, vec!["ls", "-lRr", "/"]);
        assert_eq!(c[0].redirs.len(), 2);
        assert_eq!(
            c[0].redirs[0],
            Redir {
                fd: 2,
                kind: RedirKind::Out,
                target: "1".into()
            }
        );
        assert_eq!(
            c[0].redirs[1],
            Redir {
                fd: 1,
                kind: RedirKind::Out,
                target: "/dev/null".into()
            }
        );
        assert_eq!(c[0].text, "ls -lRr / 2>1 >/dev/null");
        assert!(parse("echo >").is_err());
    }
}
