mod commands;
mod executor;
mod for_loop;
mod jobs;
mod parser;
mod terminal;

use jobs::JobTable;
use parser::ParseError;
use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};

const PROMPT: &str = "$ ";
const CONTINUATION_PROMPT: &str = "> ";

fn show_prompt(prompt: &str) {
    print!("{prompt}");
    let _ = io::stdout().flush();
}

fn read_input() -> Option<String> {
    let stdin = io::stdin();
    let mut buffer = String::new();
    loop {
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => {
                if buffer.is_empty() {
                    return None;
                }
                eprintln!("0-shell: unexpected EOF while reading input");
                return Some(String::new());
            }
            Ok(_) => {
                buffer.push_str(&line);
                if for_loop::is_for_loop(&buffer) {
                    if for_loop::is_complete(&buffer) {
                        return Some(buffer);
                    }
                    show_prompt(CONTINUATION_PROMPT);
                    continue;
                }
                match parser::parse(&buffer) {
                    Ok(_) => return Some(buffer),
                    Err(ParseError::UnterminatedQuote) => show_prompt(CONTINUATION_PROMPT),
                    Err(ParseError::MissingRedirectTarget) => {
                        eprintln!("0-shell: syntax error: missing redirection target");
                        return Some(String::new());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("0-shell: input error: {e}");
                return None;
            }
        }
    }
}

fn execute_input(jobs: &mut JobTable, input: &str) -> Option<i32> {
    if for_loop::is_for_loop(input) {
        let loop_block = match for_loop::parse(input) {
            Ok(loop_block) => loop_block,
            Err(error) => {
                eprintln!("0-shell: syntax error: {error}");
                return None;
            }
        };
        return match loop_block.run(|body| {
            let commands = parser::parse(body).map_err(|error| format!("{error:?}"))?;
            for command in &commands {
                if let Some(code) = executor::run(jobs, command) {
                    return Ok(Some(code));
                }
            }
            Ok(None)
        }) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("0-shell: {error}");
                None
            }
        };
    }

    match parser::parse(input) {
        Ok(commands) => {
            for command in &commands {
                if let Some(code) = executor::run(jobs, command) {
                    return Some(code);
                }
            }
        }
        Err(error) => eprintln!("0-shell: parse error: {error:?}"),
    }
    None
}

fn main() {
    let mut jobs = JobTable::init().unwrap_or_else(|e| {
        eprintln!("0-shell: cannot initialise job control: {e}");
        std::process::exit(1);
    });
    terminal::install_sigint_handler();

    let args: Vec<String> = env::args().collect();

    if args.len() > 1 {
        let script_path = &args[1];
        let file = File::open(script_path).unwrap_or_else(|e| {
            eprintln!("0-shell: error opening script '{script_path}': {e}");
            std::process::exit(1);
        });

        let reader = BufReader::new(file);
        let mut block = String::new();
        let mut in_loop = false;
        for line_result in reader.lines() {
            let line = match line_result {
                Ok(line) => line,
                Err(error) => {
                    eprintln!("0-shell: error reading script: {error}");
                    continue;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() || (!in_loop && trimmed.starts_with('#')) {
                continue;
            }
            if in_loop || for_loop::is_for_loop(trimmed) {
                if !block.is_empty() {
                    block.push('\n');
                }
                block.push_str(trimmed);
                in_loop = !for_loop::is_complete(&block);
                if !in_loop {
                    if let Some(code) = execute_input(&mut jobs, &block) {
                        std::process::exit(code);
                    }
                    block.clear();
                }
            } else if let Some(code) = execute_input(&mut jobs, trimmed) {
                std::process::exit(code);
            }
        }
        if in_loop {
            eprintln!("0-shell: unexpected EOF while reading for-loop");
        }
        jobs.shutdown();
        return;
    }

    loop {
        jobs.notify();
        show_prompt(PROMPT);
        let input = match read_input() {
            Some(input) => input,
            None => {
                println!();
                jobs.shutdown();
                break;
            }
        };
        if let Some(code) = execute_input(&mut jobs, &input) {
            std::process::exit(code);
        }
    }
}
