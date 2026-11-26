//! `sleep NUMBER[SUFFIX]...`: pause for the given time (suffixes: s, m, h, d).

use std::thread;
use std::time::Duration;

/// Runs the command and returns its exit status.
pub fn run(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("sleep: missing operand");
        return 1;
    }
    let mut total = Duration::ZERO;
    for arg in args {
        match parse_interval(arg) {
            Some(d) => total += d,
            None => {
                eprintln!("sleep: invalid time interval '{arg}'");
                return 1;
            }
        }
    }
    // std resumes the sleep after a SIGSTOP/SIGCONT or other interruptions,
    // and the default SIGINT/SIGTERM actions still kill the process.
    thread::sleep(total);
    0
}

fn parse_interval(s: &str) -> Option<Duration> {
    let (number, multiplier) = match s.chars().last()? {
        's' => (&s[..s.len() - 1], 1.0),
        'm' => (&s[..s.len() - 1], 60.0),
        'h' => (&s[..s.len() - 1], 3600.0),
        'd' => (&s[..s.len() - 1], 86400.0),
        _ => (s, 1.0),
    };
    let seconds: f64 = number.parse().ok()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(seconds * multiplier).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals() {
        assert_eq!(parse_interval("50"), Some(Duration::from_secs(50)));
        assert_eq!(parse_interval("0.5"), Some(Duration::from_millis(500)));
        assert_eq!(parse_interval("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_interval("abc"), None);
        assert_eq!(parse_interval("-1"), None);
        assert_eq!(parse_interval(""), None);
    }
}
