//! Runs a helper program (`systemctl`, `gst-inspect-1.0`) with an explicit argument list (never a shell), a deadline
//! and a cap on what is read back, so a stuck or chatty helper cannot hang or flood the app.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// At most this much of a helper's stdout and of its stderr is kept.
const MAX_OUTPUT: u64 = 64 * 1024;
const POLL: Duration = Duration::from_millis(10);
#[cfg(target_os = "windows")]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// `program args...`, killed if it is not done within `timeout`.
pub fn run(program: &str, args: &[&str], timeout: Duration) -> std::io::Result<CmdOutput> {
    let mut command = Command::new(program);
    command.args(args);
    run_command(command, timeout)
}

pub fn run_command(mut command: Command, timeout: Duration) -> std::io::Result<CmdOutput> {
    #[cfg(target_os = "windows")]
    std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    let mut child = command
        // As the host does: a library path meant for something else must not leak into system tools.
        .env_remove("LD_PRELOAD")
        .env_remove("LD_LIBRARY_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read both pipes while waiting, so a helper that writes a lot does not block on a full pipe.
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = pipe {
                // A read error leaves what was read so far, which is all that is wanted.
                let _ = pipe.take(MAX_OUTPUT).read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = reader(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = reader(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "{} did not finish within {} s",
                        command.get_program().to_string_lossy(),
                        timeout.as_secs_f32()
                    ),
                ));
            }
            Ok(None) => std::thread::sleep(POLL),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    };
    let text = |handle: std::thread::JoinHandle<Vec<u8>>| {
        String::from_utf8_lossy(&handle.join().unwrap_or_default()).into_owned()
    };
    Ok(CmdOutput {
        success: status.success(),
        stdout: text(out),
        stderr: text(err),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn runs_with_arguments_as_given() {
        let out = run(
            "printf",
            &["%s|", "a b", "$(echo no)"],
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(out.success);
        assert_eq!(
            out.stdout, "a b|$(echo no)|",
            "no shell ever sees the arguments"
        );
    }

    #[test]
    fn a_stuck_helper_is_killed_at_its_deadline() {
        let started = Instant::now();
        let err = run("sleep", &["10"], Duration::from_millis(200)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_missing_program_is_an_error_and_a_failure_is_reported() {
        assert!(run("streamdeck-no-such-program", &[], Duration::from_secs(1)).is_err());
        assert!(!run("false", &[], Duration::from_secs(5)).unwrap().success);
    }

    #[test]
    fn output_is_capped() {
        let out = run(
            "head",
            &["-c", "1000000", "/dev/zero"],
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(out.stdout.len() as u64, MAX_OUTPUT);
    }
}
