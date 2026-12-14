//! What the macOS and Linux implementations share: the programs they run,
//! described as [`Step`]s so tests can check them without running them.
use std::io::Write;
use std::process::{Command, Stdio};

use zeroize::Zeroizing;

/// A program to run: its arguments, which never hold a password, and what
/// it reads on its standard input, which may.
pub(super) struct Step {
    pub program: &'static str,
    pub args: Vec<String>,
    pub stdin: Option<Zeroizing<String>>,
}

impl Step {
    pub fn new(program: &'static str, args: &[&str]) -> Self {
        Self {
            program,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            stdin: None,
        }
    }

    pub fn with_stdin(mut self, stdin: Zeroizing<String>) -> Self {
        self.stdin = Some(stdin);
        self
    }

    /// Runs it, and returns what it wrote to its standard output and error.
    /// A program that fails is an error naming it, with what it wrote.
    #[cfg_attr(test, allow(dead_code))]
    pub fn run(&self) -> Result<String, String> {
        let mut command = Command::new(self.program);
        command
            .args(&self.args)
            .env("LC_ALL", "C")
            .stdin(if self.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| format!("could not run {}: {error}", self.program))?;
        if let Some(stdin) = &self.stdin {
            let mut pipe = child.stdin.take().expect("stdin was piped");
            let written = pipe.write_all(stdin.as_bytes());
            drop(pipe);
            if let Err(error) = written {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("could not write to {}: {error}", self.program));
            }
        }
        let output = child
            .wait_with_output()
            .map_err(|error| format!("{} failed: {error}", self.program))?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if output.status.success() {
            Ok(text)
        } else {
            Err(format!(
                "{} {} failed ({}): {}",
                self.program,
                self.args.first().map(String::as_str).unwrap_or_default(),
                output.status,
                text.trim()
            ))
        }
    }
}
