use std::io::{self, Read};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

pub const CALL_LIMIT: Duration = Duration::from_secs(60);
/// Variables that make gh colour, or page, output it writes to a pipe.
const TERMINAL_FORCING: [&str; 2] = ["CLICOLOR_FORCE", "GH_FORCE_TTY"];
const WAIT_STEP: Duration = Duration::from_millis(10);

pub struct Output {
    pub code: Option<i32>,
    pub stderr: String,
    pub stdout: String,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    TimedOut(Limit),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Limit {
    CallLimit,
    Deadline,
}

/// Runs an external command to completion, killing it at the run's wall-clock `deadline` or once it
/// has run for the call limit, whichever comes first.
pub trait Exec: Sync {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        deadline: Option<SystemTime>,
    ) -> Result<Output, Error>;
}

pub struct SystemExec {
    call_limit: Duration,
    /// Held while a child starts. macOS can't make a pipe close-on-exec in one step, so a child
    /// starting in between would inherit another's and hold it open.
    spawning: Mutex<()>,
}

impl Default for SystemExec {
    fn default() -> Self {
        Self {
            call_limit: CALL_LIMIT,
            spawning: Mutex::default(),
        }
    }
}

impl Exec for SystemExec {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        deadline: Option<SystemTime>,
    ) -> Result<Output, Error> {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for variable in TERMINAL_FORCING {
            command.env_remove(variable);
        }
        let mut child = {
            let _spawning = self.spawning.lock().unwrap_or_else(PoisonError::into_inner);
            command.spawn().map_err(Error::Io)?
        };
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        let call_limit = Instant::now() + self.call_limit;
        loop {
            // A grandchild can hold the pipes past the child's exit, so wait for both drains.
            if let Some(status) = child.try_wait().map_err(Error::Io)?
                && stdout.is_finished()
                && stderr.is_finished()
            {
                return Ok(Output {
                    code: status.code(),
                    stderr: collect(stderr),
                    stdout: collect(stdout),
                });
            }
            let limit = if deadline.is_some_and(|deadline| SystemTime::now() >= deadline) {
                Limit::Deadline
            } else if Instant::now() >= call_limit {
                Limit::CallLimit
            } else {
                thread::sleep(WAIT_STEP);
                continue;
            };
            // The drains are left running: a grandchild may still hold the pipes.
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::TimedOut(limit));
        }
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

fn collect(drained: JoinHandle<Vec<u8>>) -> String {
    String::from_utf8_lossy(&drained.join().unwrap_or_default()).into_owned()
}

/// A fake `Exec` that answers an ordered script of calls, asserting each call's command line.
#[cfg(test)]
pub struct Script {
    calls: Mutex<std::collections::VecDeque<(String, Result<Output, Error>)>>,
}

#[cfg(test)]
impl Script {
    pub fn new(calls: impl IntoIterator<Item = (String, Result<Output, Error>)>) -> Self {
        Self {
            calls: Mutex::new(calls.into_iter().collect()),
        }
    }
}

#[cfg(test)]
impl Output {
    pub fn exited(code: i32, stdout: &str) -> Self {
        Self {
            code: Some(code),
            stderr: String::new(),
            stdout: stdout.to_owned(),
        }
    }
}

#[cfg(test)]
impl Exec for Script {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        _deadline: Option<SystemTime>,
    ) -> Result<Output, Error> {
        let command_line = [&[program], args].concat().join(" ");
        let (expected, result) = self
            .calls
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected call: {command_line}"));
        assert_eq!(command_line, expected);
        result
    }
}

#[cfg(test)]
impl Drop for Script {
    fn drop(&mut self) {
        if !thread::panicking() {
            assert!(
                self.calls.lock().unwrap().is_empty(),
                "calls left in the script"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLOOD_BYTES: usize = 1_000_000;

    fn sh(exec: &SystemExec, script: &str, deadline: Option<SystemTime>) -> Result<Output, Error> {
        exec.run("sh", &["-c", script], deadline)
    }

    #[test]
    fn returns_exit_code_and_both_streams() {
        let output = sh(
            &SystemExec::default(),
            "echo out; echo err >&2; exit 3",
            None,
        )
        .unwrap();

        assert_eq!(output.code, Some(3));
        assert_eq!(output.stdout, "out\n");
        assert_eq!(output.stderr, "err\n");
    }

    #[test]
    fn drains_a_child_flooding_both_streams() {
        let script =
            format!("head -c {FLOOD_BYTES} /dev/zero; head -c {FLOOD_BYTES} /dev/zero >&2");

        let output = sh(&SystemExec::default(), &script, None).unwrap();

        assert_eq!(output.code, Some(0));
        assert_eq!(output.stdout.len(), FLOOD_BYTES);
        assert_eq!(output.stderr.len(), FLOOD_BYTES);
    }

    #[test]
    fn kills_a_call_at_the_run_deadline() {
        let started = Instant::now();
        let deadline = SystemTime::now() + Duration::from_millis(200);

        let result = sh(&SystemExec::default(), "exec sleep 30", Some(deadline));

        assert!(matches!(result, Err(Error::TimedOut(Limit::Deadline))));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn times_out_while_a_grandchild_holds_the_pipes() {
        let started = Instant::now();
        let deadline = SystemTime::now() + Duration::from_millis(200);

        let result = sh(
            &SystemExec::default(),
            "sleep 10 & echo started",
            Some(deadline),
        );

        assert!(matches!(result, Err(Error::TimedOut(Limit::Deadline))));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn kills_a_call_past_the_call_limit() {
        let exec = SystemExec {
            call_limit: Duration::from_millis(200),
            ..SystemExec::default()
        };
        let started = Instant::now();

        let result = sh(&exec, "exec sleep 30", None);

        assert!(matches!(result, Err(Error::TimedOut(Limit::CallLimit))));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn reports_a_missing_program_as_not_found() {
        let result = SystemExec::default().run("babysit-no-such-program", &[], None);

        assert!(matches!(result, Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound));
    }
}
