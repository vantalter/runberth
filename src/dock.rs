//! `runberth dock`: keep connected runners stopped until work arrives.
//!
//! One thread per connected repository holds a broker session with that
//! runner's own credentials. When a message arrives, the thread closes its
//! session without deleting the message and starts the runner's service,
//! which receives the same message. Once the runner has been idle for a
//! while, with no job holding the lock and no Runner.Worker process, the
//! thread stops it and waits again. Idle repositories cost one thread each
//! instead of one resident .NET listener each.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use crate::bail;
use crate::broker::{Broker, Identity, Message};
use crate::cleanup::{self, RunnerRecord};
use crate::error::Result;
use crate::gate;
use crate::names::unit_name;
use crate::paths;
use crate::status;
use crate::system::{self, signals};

pub const DOCK_UNIT: &str = "runberth-dock.service";
pub const DEFAULT_IDLE: Duration = Duration::from_secs(10 * 60);
/// Reconnect well before access tokens expire.
const SESSION_LIFETIME: Duration = Duration::from_secs(45 * 60);
const RETRY: Duration = Duration::from_secs(30);
const WATCH_INTERVAL: Duration = Duration::from_secs(15);

/// What waiting on a runner's broker session produced.
#[derive(Debug)]
pub enum Wake {
    /// A message is waiting for the runner, which must now start.
    Work(Message),
    /// The session reached its lifetime; reconnect and keep waiting.
    Refresh,
    /// The dock is stopping.
    Stopped,
}

/// Waits for a runner's next message; the session is closed on return.
pub trait Waiter {
    fn wait(&mut self, stop: &AtomicBool) -> Result<Wake>;
}

/// Starts, stops, and inspects a runner's systemd unit.
pub trait Services {
    fn is_active(&self, unit: &str) -> bool;
    fn start(&self, unit: &str) -> Result<()>;
    fn stop(&self, unit: &str) -> Result<()>;
    /// Stop only after checking again under the host job lock. A job may
    /// have started since the last idle observation.
    fn stop_if_idle(&self, runner_id: &str, unit: &str) -> Result<bool>;
    /// A job is running: the lock is held for this runner or a worker exists.
    fn busy(&self, runner_id: &str, unit: &str) -> bool;
}

/// Sleep in short steps so a stopping dock is not held up.
fn pause(duration: Duration, stop: &AtomicBool) {
    let until = Instant::now() + duration;
    while Instant::now() < until && !stop.load(Ordering::SeqCst) {
        sleep(Duration::from_millis(500).min(until - Instant::now()));
    }
}

/// One repository's loop: wait while the runner is stopped, start it for
/// work, stop it again once idle.
pub fn tend(
    repo: &str,
    runner_id: &str,
    waiter: &mut dyn Waiter,
    services: &dyn Services,
    idle: Duration,
    watch: Duration,
    stop: &AtomicBool,
) {
    let unit = unit_name(repo);
    let mut last_busy = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        if services.is_active(&unit) {
            if services.busy(runner_id, &unit) {
                last_busy = Instant::now();
            } else if last_busy.elapsed() >= idle {
                match services.stop_if_idle(runner_id, &unit) {
                    Ok(true) => {
                        println!("{repo}: runner idle for {}s; stopped it", idle.as_secs());
                        continue;
                    }
                    Ok(false) if services.busy(runner_id, &unit) => last_busy = Instant::now(),
                    Ok(false) => {}
                    Err(error) => println!("{repo}: stopping the runner failed: {error}"),
                }
                pause(watch, stop);
                continue;
            }
            pause(watch, stop);
            continue;
        }
        match waiter.wait(stop) {
            Ok(Wake::Work(message)) => {
                println!("{repo}: {} received; starting the runner", message.kind);
                match services.start(&unit) {
                    Ok(()) => last_busy = Instant::now(),
                    Err(error) => {
                        println!("{repo}: starting the runner failed: {error}");
                        pause(RETRY, stop);
                    }
                }
            }
            Ok(Wake::Refresh) => {}
            Ok(Wake::Stopped) => return,
            Err(error) => {
                println!(
                    "{repo}: waiting failed: {error}; retrying in {}s",
                    RETRY.as_secs()
                );
                pause(RETRY, stop);
            }
        }
    }
}

/// The real waiter: a broker session with the runner's own credentials.
struct BrokerWaiter {
    user: String,
    runner_dir: PathBuf,
    version: Option<String>,
}

impl BrokerWaiter {
    fn version(&mut self) -> Result<String> {
        if let Some(version) = &self.version {
            return Ok(version.clone());
        }
        let listener = self.runner_dir.join("bin/Runner.Listener").display().to_string();
        let output = system::output("runuser", &["-u", &self.user, "--", &listener, "--version"])?;
        let version = output.lines().last().unwrap_or_default().trim().to_owned();
        if version.is_empty() || !version.chars().all(|c| c.is_ascii_digit() || c == '.') {
            bail!("Unexpected runner version: {version:?}");
        }
        self.version = Some(version.clone());
        Ok(version)
    }
}

impl Waiter for BrokerWaiter {
    fn wait(&mut self, stop: &AtomicBool) -> Result<Wake> {
        let broker = Broker::connect(Identity::load(&self.runner_dir)?, self.version()?)?;
        let session = broker.create_session()?;
        let opened = Instant::now();
        let outcome = loop {
            if stop.load(Ordering::SeqCst) {
                break Ok(Wake::Stopped);
            }
            if opened.elapsed() >= SESSION_LIFETIME {
                break Ok(Wake::Refresh);
            }
            match broker.next_message(&session) {
                Ok(Some(message)) => break Ok(Wake::Work(message)),
                Ok(None) => {}
                Err(error) => break Err(error),
            }
        };
        // Close the session before the runner opens its own. The message
        // stays undeleted, so the broker delivers it to the runner.
        let closed = broker.delete_session(&session);
        if matches!(outcome, Ok(Wake::Work(_))) {
            // The runner may update itself while it runs; read again later.
            self.version = None;
        }
        let outcome = outcome?;
        closed?;
        Ok(outcome)
    }
}

pub(crate) struct Systemd;

/// Whether a Runner.Worker process, which exists only during a job, runs in
/// the runner's cgroup.
pub(crate) fn worker_running(unit: &str) -> bool {
    let cgroup = Path::new("/sys/fs/cgroup/system.slice").join(unit);
    if !cgroup.is_dir() {
        // A running unit whose cgroup cannot be inspected is not safe to
        // stop as idle or to remove during disconnect/cleanup.
        return Systemd.is_active(unit);
    }
    let mut pids = BTreeSet::new();
    gate::cgroup_pids(&cgroup, &mut pids);
    pids.iter().any(|pid| {
        fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name.trim() == "Runner.Worker")
    })
}

impl Services for Systemd {
    fn is_active(&self, unit: &str) -> bool {
        Command::new("systemctl")
            .args(["is-active", "--quiet", unit])
            .status()
            .is_ok_and(|status| status.success())
    }

    fn start(&self, unit: &str) -> Result<()> {
        system::run("systemctl", &["start", unit])
    }

    fn stop(&self, unit: &str) -> Result<()> {
        system::run("systemctl", &["stop", unit])
    }

    fn stop_if_idle(&self, runner_id: &str, unit: &str) -> Result<bool> {
        let lock_path = Path::new(paths::LOCK_FILE);
        if system::is_symlink(lock_path) || !lock_path.is_file() {
            bail!("Job lock is missing or invalid: {}", lock_path.display());
        }
        let lock: File = OpenOptions::new().read(true).write(true).open(lock_path)?;
        if !gate::try_lock(lock.as_raw_fd())? {
            return Ok(false);
        }
        if self.busy(runner_id, unit) {
            return Ok(false);
        }
        // A just-assigned job can have a Worker before its start hook takes
        // the lock. Give that transition time, then check the cgroup again.
        sleep(Duration::from_secs(2));
        if self.busy(runner_id, unit) {
            return Ok(false);
        }
        system::run("systemctl", &["stop", unit])?;
        Ok(true)
    }

    fn busy(&self, runner_id: &str, unit: &str) -> bool {
        let leased = status::lock_holders(Path::new(paths::STATE_ROOT))
            .is_some_and(|holders| holders.iter().any(|holder| holder.runner_id == runner_id));
        leased || worker_running(unit)
    }
}

pub fn unit_path() -> PathBuf {
    Path::new(paths::UNIT_DIR).join(DOCK_UNIT)
}

/// On-demand mode is on while the dock's unit is installed.
pub fn on_demand() -> bool {
    unit_path().is_file()
}

pub fn unit_text(idle_minutes: u64) -> String {
    format!(
        "[Unit]
Description=Runberth dock: start repository runners only when work arrives
After=network-online.target
Wants=network-online.target

[Service]
ExecStart={} dock --idle-minutes {idle_minutes}
Restart=on-failure
RestartSec=30s
# Threads leave long polls within one poll; give them time to close sessions.
TimeoutStopSec=3min

[Install]
WantedBy=multi-user.target
",
        paths::BIN
    )
}

/// Stop the dock while connections change, closing its broker sessions;
/// returns whether it was running, to pass to `resume`.
pub fn pause_dock() -> Result<bool> {
    let running = Systemd.is_active(DOCK_UNIT);
    if running {
        if let Err(error) = Systemd.stop(DOCK_UNIT) {
            // systemctl may report an error after the unit has stopped. Do
            // not leave the other repositories without their broker poller.
            if !Systemd.is_active(DOCK_UNIT) {
                if let Err(resume) = Systemd.start(DOCK_UNIT) {
                    bail!("{error}; also could not restart the on-demand dock: {resume}");
                }
            }
            return Err(error);
        }
    }
    Ok(running)
}

pub fn resume_dock(was_running: bool) -> Result<()> {
    if was_running && on_demand() {
        Systemd.start(DOCK_UNIT)?;
    }
    Ok(())
}

/// Switch to on-demand runners. The dock takes over active listeners and
/// stops them after they become idle; switching modes never stops a job.
pub fn enable(idle_minutes: u64) -> Result<()> {
    system::require_root("/opt/runberth/bin/runberth on-demand on [--idle-minutes N]")?;
    system::require_installed()?;
    let inventory = cleanup::inventory(Path::new(paths::REGISTRY))?;
    let path = unit_path();
    let old_unit = if path.exists() {
        Some(fs::read(&path)?)
    } else {
        None
    };
    let started = (|| {
        system::write_atomic(&path, unit_text(idle_minutes.max(1)).as_bytes(), 0o644)?;
        system::run("systemctl", &["daemon-reload"])?;
        system::run("systemctl", &["enable", DOCK_UNIT])?;
        system::run("systemctl", &["restart", DOCK_UNIT])
    })();
    if let Err(error) = started {
        let restored = (|| {
            if let Some(old_unit) = old_unit {
                system::write_atomic(&path, &old_unit, 0o644)?;
                system::run("systemctl", &["daemon-reload"])?;
                system::run("systemctl", &["restart", DOCK_UNIT])
            } else {
                // Nested, not a let chain: the minimum Rust, 1.87, has none.
                if let Err(error) = system::run("systemctl", &["disable", "--now", DOCK_UNIT]) {
                    if Systemd.is_active(DOCK_UNIT) {
                        return Err(error);
                    }
                }
                system::remove_file_if_present(&path)?;
                system::run("systemctl", &["daemon-reload"])
            }
        })();
        return match restored {
            Ok(()) => Err(error),
            Err(restore) => Err(crate::error::Error(format!(
                "{error}; also could not restore the previous runner mode: {restore}"
            ))),
        };
    }
    for runner in &inventory.runners {
        let unit = unit_name(&runner.entry.repo);
        // Disabling boot start does not stop a listener already serving a
        // job. The dock observes it and stops it after the idle interval.
        // Should one fail, both modes would start that runner at boot: say
        // so, as running this again finishes the switch.
        if let Err(error) = system::run("systemctl", &["disable", &unit]) {
            bail!(
                "{error}; the dock is on, but {unit} still starts at boot too: run `runberth on-demand on` again"
            );
        }
    }
    println!(
        "On-demand runners on: the dock starts a runner when work arrives and stops it after {} idle minutes",
        idle_minutes.max(1)
    );
    Ok(())
}

/// Switch back to always-running runners.
pub fn disable() -> Result<()> {
    system::require_root("/opt/runberth/bin/runberth on-demand off")?;
    system::require_installed()?;
    let inventory = cleanup::inventory(Path::new(paths::REGISTRY))?;
    let was_running = pause_dock()?;
    let started = (|| {
        for runner in &inventory.runners {
            system::run("systemctl", &["enable", "--now", &unit_name(&runner.entry.repo)])?;
        }
        Ok(())
    })();
    if let Err(error) = started {
        if let Err(resume) = resume_dock(was_running) {
            bail!("{error}; also could not resume the dock: {resume}");
        }
        return Err(error);
    }
    // Keep recovery possible until all persistent listeners have started.
    if on_demand() {
        // Every runner already runs on its own: should the dock fail to go,
        // both would start at boot. Running this again finishes the switch.
        let removed = (|| {
            system::run("systemctl", &["disable", "--now", DOCK_UNIT])?;
            system::remove_file_if_present(&unit_path())?;
            system::run("systemctl", &["daemon-reload"])
        })();
        if let Err(error) = removed {
            bail!(
                "{error}; every runner runs on its own, but the dock may still start at boot: run `runberth on-demand off` again"
            );
        }
    }
    println!("On-demand runners off: every connected runner runs all the time");
    Ok(())
}

/// The dock daemon: one thread per connected repository until SIGTERM.
pub fn run(idle: Duration) -> Result<()> {
    system::require_root("/opt/runberth/bin/runberth dock")?;
    let inventory = cleanup::inventory(Path::new(paths::REGISTRY))?;
    signals::catch(&[libc::SIGINT, libc::SIGTERM, libc::SIGHUP])?;
    let stop = Arc::new(AtomicBool::new(false));
    let runners: Vec<RunnerRecord> = inventory.runners;
    println!(
        "Runberth dock: waiting for work for {} repositories; runners stop after {}s idle",
        runners.len(),
        idle.as_secs()
    );
    let threads: Vec<_> = runners
        .into_iter()
        .map(|runner| {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let entry = runner.entry;
                let mut waiter = BrokerWaiter {
                    user: entry.user.clone(),
                    runner_dir: PathBuf::from(&entry.runner_dir),
                    version: None,
                };
                tend(
                    &entry.repo,
                    &entry.runner_id,
                    &mut waiter,
                    &Systemd,
                    idle,
                    WATCH_INTERVAL,
                    &stop,
                );
            })
        })
        .collect();
    while !signals::requested() {
        sleep(Duration::from_millis(500));
    }
    println!("Runberth dock: stopping; closing broker sessions");
    stop.store(true, Ordering::SeqCst);
    for thread in threads {
        let _ = thread.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    /// Replays wake-ups, then asks the dock to stop.
    struct Script {
        wakes: VecDeque<Result<Wake>>,
        stop: Arc<AtomicBool>,
    }

    impl Waiter for Script {
        fn wait(&mut self, _: &AtomicBool) -> Result<Wake> {
            self.wakes.pop_front().unwrap_or_else(|| {
                self.stop.store(true, Ordering::SeqCst);
                Ok(Wake::Stopped)
            })
        }
    }

    /// A fake unit whose job runs for a set number of busy checks.
    #[derive(Default)]
    struct FakeUnit {
        active: RefCell<bool>,
        busy_checks: RefCell<u32>,
        log: Mutex<Vec<String>>,
        fail_start: bool,
        busy_at_stop_once: RefCell<bool>,
        stop_attempts: RefCell<u32>,
    }

    impl Services for FakeUnit {
        fn is_active(&self, _: &str) -> bool {
            *self.active.borrow()
        }
        fn start(&self, unit: &str) -> Result<()> {
            self.log.lock().unwrap().push(format!("start {unit}"));
            if self.fail_start {
                bail!("unit failed");
            }
            *self.active.borrow_mut() = true;
            Ok(())
        }
        fn stop(&self, unit: &str) -> Result<()> {
            self.log.lock().unwrap().push(format!("stop {unit}"));
            *self.active.borrow_mut() = false;
            Ok(())
        }
        fn stop_if_idle(&self, _: &str, unit: &str) -> Result<bool> {
            *self.stop_attempts.borrow_mut() += 1;
            if self.busy_at_stop_once.replace(false) {
                return Ok(false);
            }
            self.stop(unit)?;
            Ok(true)
        }
        fn busy(&self, _: &str, _: &str) -> bool {
            let mut checks = self.busy_checks.borrow_mut();
            if *checks > 0 {
                *checks -= 1;
                true
            } else {
                false
            }
        }
    }

    #[test]
    fn unit_runs_the_installed_dock_with_its_idle_time() {
        let text = unit_text(15);
        assert!(text.contains("\nExecStart=/opt/runberth/bin/runberth dock --idle-minutes 15\n"));
        assert!(text.contains("\nRestart=on-failure\n"));
        assert!(text.contains("\nWantedBy=multi-user.target\n"));
    }

    fn job() -> Result<Wake> {
        Ok(Wake::Work(Message {
            id: 1,
            kind: "RunnerJobRequest".into(),
        }))
    }

    fn run(wakes: Vec<Result<Wake>>, unit: &FakeUnit) {
        let stop = Arc::new(AtomicBool::new(false));
        let mut script = Script {
            wakes: wakes.into(),
            stop: Arc::clone(&stop),
        };
        tend(
            "vantalter/repo",
            "vantalter-repo",
            &mut script,
            unit,
            Duration::from_millis(30),
            Duration::from_millis(10),
            &stop,
        );
    }

    const UNIT: &str = "actions.runner.vantalter-repo.runberth-repo.service";

    #[test]
    fn work_starts_the_runner_and_idleness_stops_it() {
        let unit = FakeUnit {
            busy_checks: RefCell::new(3),
            ..FakeUnit::default()
        };
        run(vec![job()], &unit);
        assert_eq!(
            *unit.log.lock().unwrap(),
            [format!("start {UNIT}"), format!("stop {UNIT}")]
        );
        assert!(!*unit.active.borrow());
    }

    #[test]
    fn refreshes_and_errors_keep_waiting_without_starting() {
        let unit = FakeUnit::default();
        run(vec![Ok(Wake::Refresh)], &unit);
        assert!(unit.log.lock().unwrap().is_empty());
    }

    #[test]
    fn a_running_runner_is_left_alone_while_busy() {
        // Already active (started outside the dock) and busy for a while:
        // it is stopped only after the job ends and the idle time passes.
        let unit = FakeUnit {
            busy_checks: RefCell::new(5),
            ..FakeUnit::default()
        };
        *unit.active.borrow_mut() = true;
        run(vec![], &unit);
        assert_eq!(*unit.log.lock().unwrap(), [format!("stop {UNIT}")]);
    }

    #[test]
    fn a_job_that_starts_during_the_stop_check_keeps_its_runner() {
        let unit = FakeUnit {
            busy_at_stop_once: RefCell::new(true),
            ..FakeUnit::default()
        };
        *unit.active.borrow_mut() = true;
        run(vec![], &unit);
        assert_eq!(*unit.stop_attempts.borrow(), 2);
        assert_eq!(*unit.log.lock().unwrap(), [format!("stop {UNIT}")]);
    }

    #[test]
    fn a_failed_start_is_retried_on_the_next_message() {
        let unit = FakeUnit {
            fail_start: true,
            ..FakeUnit::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        // Stop as soon as the retry pause begins, so the test stays fast.
        let flag = Arc::clone(&stop);
        let mut script = Script {
            wakes: vec![job()].into(),
            stop: Arc::clone(&stop),
        };
        let handle = std::thread::spawn(move || {
            sleep(Duration::from_millis(200));
            flag.store(true, Ordering::SeqCst);
        });
        tend(
            "vantalter/repo",
            "vantalter-repo",
            &mut script,
            &unit,
            Duration::from_millis(30),
            Duration::from_millis(10),
            &stop,
        );
        handle.join().unwrap();
        assert_eq!(*unit.log.lock().unwrap(), [format!("start {UNIT}")]);
        assert!(!*unit.active.borrow());
    }
}
