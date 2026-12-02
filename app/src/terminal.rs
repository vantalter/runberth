//! Run an interactive command and observe its actual outcome, including cancellation.
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static NEXT_SESSION: AtomicU64 = AtomicU64::new(0);

struct Session(PathBuf);
impl Session {
    fn new() -> Result<Self, String> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos();
        let sequence = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "runberth-terminal-{}-{nonce}-{sequence}",
            std::process::id()
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
        let session = Self(path);
        fs::create_dir(session.0.join("pending")).map_err(|e| e.to_string())?;
        Ok(session)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn script(directory: &Path, command: &str) -> String {
    format!(
        r#"#!/bin/sh
cd {} || exit 1
# A delayed Terminal launch must not run after the app abandoned this session.
printf '%s\n' "$$" > pid.tmp && mv pid.tmp pid || exit 1
# Claim startup atomically against the app's timeout.
rmdir pending || exit 1
finish() {{
    result=$?
    trap - EXIT HUP INT TERM
    printf '%s\n' "$result" > result.tmp
    mv result.tmp result
}}
trap finish EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
{command}
result=$?
# Publish the outcome before keeping the window open for reading.
trap - EXIT HUP INT TERM
printf '%s\n' "$result" > result.tmp
mv result.tmp result
printf '\nPress Return to close this window.\n'
read answer
"#,
        quote(&directory.display().to_string())
    )
}

fn outcome(directory: &Path) -> Option<Result<(), String>> {
    if let Ok(text) = fs::read_to_string(directory.join("result")) {
        if let Ok(code) = text.trim().parse::<i32>() {
            return Some(if code == 0 {
                Ok(())
            } else {
                Err(format!(
                    "The Terminal command ended with status {code}; see its output in Terminal"
                ))
            });
        }
        return Some(Err("The Terminal command reported an invalid exit status".into()));
    }
    if let Ok(text) = fs::read_to_string(directory.join("pid")) {
        if let Ok(pid) = text.trim().parse::<i32>() {
            if pid > 0
                && unsafe { libc::kill(pid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                // Recheck the result after observing exit: it may have just been published.
                if directory.join("result").exists() {
                    return outcome(directory);
                }
                return Some(Err(
                    "The Terminal command stopped without reporting a result".into()
                ));
            }
        }
    }
    None
}

pub fn run(args: &[String], target: &str) -> Result<(), String> {
    let session = Session::new()?;
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let command = std::iter::once(quote(&executable.display().to_string()))
        .chain(args.iter().map(|arg| quote(arg)))
        .collect::<Vec<_>>()
        .join(" ");
    let command = format!("{}={} {command}", crate::install::TARGET_ENV, quote(target));
    let path = session.0.join("run.command");
    fs::write(&path, script(&session.0, &command)).map_err(|e| e.to_string())?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    if cfg!(target_os = "macos") {
        let status = Command::new("open")
            .args(["-a", "Terminal"])
            .arg(&path)
            .status()
            .map_err(|e| format!("Cannot open Terminal: {e}"))?;
        if !status.success() {
            return Err("Cannot open Terminal".into());
        }
    } else {
        let opened = [
            ("x-terminal-emulator", "-e"),
            ("gnome-terminal", "--"),
            ("konsole", "-e"),
            ("xfce4-terminal", "-x"),
            ("xterm", "-e"),
        ]
        .iter()
        .any(|(terminal, flag)| Command::new(terminal).arg(flag).arg(&path).spawn().is_ok());
        if !opened {
            return Err("No terminal found".into());
        }
    }
    wait_for_result(&session.0, Duration::from_secs(60))
}

fn wait_for_result(directory: &Path, startup_timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    loop {
        if let Some(result) = outcome(directory) {
            return result;
        }
        if !directory.join("pid").exists() && started.elapsed() > startup_timeout {
            // Only abandon if the shell has not claimed startup. If it wins
            // this race, its PID was published first and must be monitored.
            match fs::remove_dir(directory.join("pending")) {
                Ok(()) => {
                    return Err("The command did not start in Terminal within 60 seconds; try again".into());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("Cannot cancel the Terminal launch: {error}")),
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn observes_success_failure_and_interruption() {
        for (command, expected) in [
            ("true", true),
            ("false", false),
            ("kill -HUP $$", false),
            ("kill -INT $$", false),
        ] {
            let session = Session::new().unwrap();
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(script(&session.0, command))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            child.wait().unwrap();
            assert_eq!(outcome(&session.0).unwrap().is_ok(), expected, "{command}");
        }
    }
    #[test]
    fn detects_a_shell_killed_without_a_result() {
        let session = Session::new().unwrap();
        let mut child = Command::new("/bin/sh").arg("-c").arg("exit 0").spawn().unwrap();
        fs::write(session.0.join("pid"), child.id().to_string()).unwrap();
        child.wait().unwrap();
        assert!(outcome(&session.0).unwrap().is_err());
    }
    #[test]
    fn a_launch_that_never_starts_times_out() {
        let session = Session::new().unwrap();
        assert!(wait_for_result(&session.0, Duration::ZERO).is_err());
        // Even a shell that already read the script cannot execute the command later.
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(script(&session.0, "touch executed"))
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success());
        assert!(!session.0.join("executed").exists());
    }

    #[test]
    fn completion_does_not_wait_for_the_window_to_close() {
        let session = Session::new().unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(script(&session.0, "false"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let result = wait_for_result(&session.0, Duration::from_secs(5));
        let still_open = child.try_wait().unwrap().is_none();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(result.is_err());
        assert!(still_open);
    }

    #[test]
    fn abandoned_launch_cannot_execute_later() {
        let session = Session::new().unwrap();
        let script = script(&session.0, "exit 0");
        drop(session);
        assert!(
            !Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    }
}
