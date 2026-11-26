use std::env;

#[derive(Debug)]
pub struct ForLoop {
    variable: String,
    current: i64,
    condition: Condition,
    step: i64,
    body: String,
}

#[derive(Debug)]
enum Condition {
    Less(i64),
    LessEqual(i64),
    Greater(i64),
    GreaterEqual(i64),
    Equal(i64),
    NotEqual(i64),
}

impl Condition {
    fn test(&self, value: i64) -> bool {
        match self {
            Self::Less(limit) => value < *limit,
            Self::LessEqual(limit) => value <= *limit,
            Self::Greater(limit) => value > *limit,
            Self::GreaterEqual(limit) => value >= *limit,
            Self::Equal(limit) => value == *limit,
            Self::NotEqual(limit) => value != *limit,
        }
    }
}

pub fn is_for_loop(input: &str) -> bool {
    input.trim_start().starts_with("for ((")
}

pub fn is_complete(input: &str) -> bool {
    let input = input.trim_end();
    input.ends_with("done") || input.ends_with("done;")
}

pub fn parse(input: &str) -> Result<ForLoop, String> {
    let input = input.trim();
    let header = input
        .strip_prefix("for ((")
        .ok_or_else(|| "expected `for ((...))`".to_string())?;
    let close = header
        .find("))")
        .ok_or_else(|| "expected `))` after arithmetic expression".to_string())?;
    let arithmetic = &header[..close];
    let remainder = header[close + 2..].trim_start();
    let remainder = remainder
        .strip_prefix(';')
        .unwrap_or(remainder)
        .trim_start();
    let body_start = remainder
        .strip_prefix("do")
        .filter(|tail| tail.is_empty() || tail.chars().next().is_some_and(char::is_whitespace))
        .ok_or_else(|| "expected `do` after arithmetic expression".to_string())?;
    let body = body_start.trim_start();

    let body = body.trim_end().strip_suffix(';').unwrap_or(body.trim_end());
    let end = body
        .strip_suffix("done")
        .ok_or_else(|| "expected `done` after loop body".to_string())?
        .trim_end();
    let body = end.strip_suffix(';').unwrap_or(end).trim_end().to_string();

    let clauses: Vec<_> = arithmetic.split(';').map(str::trim).collect();
    if clauses.len() != 3 {
        return Err("arithmetic for-loop requires initialization, condition, and increment".into());
    }

    let (variable, start) = clauses[0]
        .split_once('=')
        .ok_or_else(|| "invalid loop initialization".to_string())?;
    let variable = variable.trim();
    if !valid_identifier(variable) {
        return Err("invalid loop variable".into());
    }
    let current = start
        .trim()
        .parse::<i64>()
        .map_err(|_| "loop initialization must use an integer".to_string())?;

    let condition = parse_condition(clauses[1], variable)?;
    let step = parse_step(clauses[2], variable)?;
    Ok(ForLoop {
        variable: variable.to_string(),
        current,
        condition,
        step,
        body,
    })
}

impl ForLoop {
    pub fn run(
        mut self,
        mut run_command: impl FnMut(&str) -> Result<Option<i32>, String>,
    ) -> Result<Option<i32>, String> {
        while self.condition.test(self.current) {
            env::set_var(&self.variable, self.current.to_string());
            if let Some(code) = run_command(&self.body)? {
                return Ok(Some(code));
            }
            self.current = self
                .current
                .checked_add(self.step)
                .ok_or_else(|| "loop counter overflow".to_string())?;
        }
        env::set_var(&self.variable, self.current.to_string());
        Ok(None)
    }
}

fn valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn parse_condition(condition: &str, variable: &str) -> Result<Condition, String> {
    for (operator, constructor) in [
        ("<=", 0),
        (">=", 1),
        ("==", 2),
        ("!=", 3),
        ("<", 4),
        (">", 5),
    ] {
        if let Some((left, right)) = condition.split_once(operator) {
            if left.trim() != variable {
                break;
            }
            let limit = right
                .trim()
                .parse::<i64>()
                .map_err(|_| "loop condition must compare against an integer".to_string())?;
            return Ok(match constructor {
                0 => Condition::LessEqual(limit),
                1 => Condition::GreaterEqual(limit),
                2 => Condition::Equal(limit),
                3 => Condition::NotEqual(limit),
                4 => Condition::Less(limit),
                _ => Condition::Greater(limit),
            });
        }
    }
    Err("invalid loop condition".into())
}

fn parse_step(step: &str, variable: &str) -> Result<i64, String> {
    let step = step.trim();
    if step == format!("{variable}++") || step == format!("++{variable}") {
        return Ok(1);
    }
    if step == format!("{variable}--") || step == format!("--{variable}") {
        return Ok(-1);
    }
    for (operator, sign) in [("+=", 1), ("-=", -1)] {
        if let Some(value) = step
            .strip_prefix(variable)
            .and_then(|s| s.trim().strip_prefix(operator))
        {
            let value = value
                .trim()
                .parse::<i64>()
                .map_err(|_| "loop increment must be an integer".to_string())?;
            return value
                .checked_mul(sign)
                .ok_or_else(|| "loop increment overflow".to_string());
        }
    }
    Err("unsupported loop increment (use i++, i--, i += N, or i -= N)".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_line_loop() {
        let parsed = parse("for ((i = 0 ; i < 5 ; i++)); do echo $i; done").unwrap();
        assert_eq!(parsed.variable, "i");
        assert_eq!(parsed.current, 0);
        assert_eq!(parsed.body, "echo $i");
    }

    #[test]
    fn runs_loop_and_leaves_final_counter() {
        let mut values = Vec::new();
        let parsed = parse("for ((i = 0; i < 5; i++)); do echo $i; done").unwrap();
        parsed
            .run(|_| {
                values.push(env::var("i").unwrap());
                Ok(None)
            })
            .unwrap();
        assert_eq!(values, ["0", "1", "2", "3", "4"]);
        assert_eq!(env::var("i").unwrap(), "5");
    }

    #[test]
    fn supports_decrementing_loops() {
        let parsed = parse("for ((n = 3; n >= 1; n--)); do echo $n; done").unwrap();
        let mut values = Vec::new();
        parsed
            .run(|_| {
                values.push(env::var("n").unwrap());
                Ok(None)
            })
            .unwrap();
        assert_eq!(values, ["3", "2", "1"]);
    }
}
