//! A snapshot of the host for an operator: memory, swap, load, disk, which
//! job holds the lock, and each runner's service state.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::arch::Arch;
use crate::cleanup;
use crate::error::Result;
use crate::gate::alive;
use crate::host::HostConfig;
use crate::names::unit_name;
use crate::paths;
use crate::preflight::{free_disk, meminfo_bytes};

const MIB: u64 = 1024 * 1024;

/// A job holding the host lock, from its helper's lease.
#[derive(Debug, PartialEq, Eq)]
pub struct Holder {
    pub runner_id: String,
    pub pid: i64,
    pub seconds: u64,
}

/// Lock holders from the lease files under the state root, or None when
/// they cannot be read, as for a user other than root.
pub fn lock_holders(state_root: &Path) -> Option<Vec<Holder>> {
    let mut holders = Vec::new();
    for entry in fs::read_dir(state_root).ok()?.flatten() {
        let runner_id = entry.file_name().to_string_lossy().into_owned();
        let lease = entry.path().join(format!("{runner_id}.json"));
        let text = match fs::read_to_string(&lease) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let Some(pid) = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|lease| lease["pid"].as_i64())
        else {
            continue;
        };
        if !i32::try_from(pid).is_ok_and(alive) {
            continue;
        }
        let seconds = fs::metadata(&lease)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .map_or(0, |age| age.as_secs());
        holders.push(Holder {
            runner_id,
            pid,
            seconds,
        });
    }
    Some(holders)
}

fn duration(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

pub fn render_memory(meminfo: &str) -> String {
    let total = meminfo_bytes(meminfo, "MemTotal");
    if total == 0 {
        return "Memory:  unavailable (no /proc/meminfo)".into();
    }
    let available = meminfo_bytes(meminfo, "MemAvailable");
    let swap_total = meminfo_bytes(meminfo, "SwapTotal");
    let swap_free = meminfo_bytes(meminfo, "SwapFree");
    format!(
        "Memory:  {} MiB used of {} MiB ({} MiB available)\nSwap:    {} MiB used of {} MiB",
        total.saturating_sub(available) / MIB,
        total / MIB,
        available / MIB,
        swap_total.saturating_sub(swap_free) / MIB,
        swap_total / MIB
    )
}

pub fn render_lock(holders: Option<&[Holder]>) -> String {
    match holders {
        None => "Lock:    run with sudo to see which job holds it".into(),
        Some([]) => "Lock:    free".into(),
        Some(holders) => {
            let held: Vec<String> = holders
                .iter()
                .map(|holder| {
                    format!(
                        "{} (helper {}, {})",
                        holder.runner_id,
                        holder.pid,
                        duration(holder.seconds)
                    )
                })
                .collect();
            format!("Lock:    held by {}", held.join(", "))
        }
    }
}

fn service_state(unit: &str) -> String {
    std::process::Command::new("systemctl")
        .args(["is-active", unit])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .ok()
        .filter(|state| !state.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

/// One runner's service, as `systemctl is-active` names it.
struct Runner {
    repo: String,
    runner_id: String,
    service: String,
    ready: bool,
}

fn runner_ready(record: &cleanup::RunnerRecord) -> bool {
    let dir = Path::new(&record.entry.runner_dir);
    let Ok(Some(config)) = crate::registry::read_record::<Value>(&dir.join(".runner")) else {
        return false;
    };
    let expected_url = format!("https://github.com/{}", record.entry.repo);
    if config["agentId"].as_u64() != record.agent_id
        || !config["gitHubUrl"]
            .as_str()
            .is_some_and(|url| url.trim_end_matches('/').eq_ignore_ascii_case(&expected_url))
    {
        return false;
    }
    let Ok(env) = fs::read_to_string(dir.join(".env")) else {
        return false;
    };
    let entries = [
        format!("ACTIONS_RUNNER_HOOK_JOB_STARTED={}", paths::HOOK_STARTED),
        format!("ACTIONS_RUNNER_HOOK_JOB_COMPLETED={}", paths::HOOK_COMPLETED),
        format!("RUNBERTH_RUNNER_ID={}", record.entry.runner_id),
        format!(
            "RUNBERTH_STATE_DIR={}/{}",
            paths::STATE_ROOT,
            record.entry.runner_id
        ),
        format!("RUNBERTH_LOCK_FILE={}", paths::LOCK_FILE),
    ];
    record.unit.is_some()
        && record.agent_id.is_some()
        && fs::metadata(dir.join("runsvc.sh"))
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        && entries.iter().all(|entry| env.lines().any(|line| line == entry))
}

/// Everything `status` reports, read once and rendered as text or JSON.
struct Snapshot {
    meminfo: String,
    load: Option<Vec<String>>,
    disk_free: Option<u64>,
    holders: Option<Vec<Holder>>,
    on_demand: bool,
    dock: Option<String>,
    /// None when the registry cannot be read, as for a user other than root.
    runners: Option<Vec<Runner>>,
    /// The installation's host config, which each repository's opt-in file
    /// repeats; None before installation.
    host: Option<HostConfig>,
    /// The processor, which GitHub adds to the runners' labels.
    arch: Option<Arch>,
    /// Each repository's manifest SHA when connected or last synced, so the
    /// app can tell when one changed; None without sudo.
    manifests: Option<std::collections::BTreeMap<String, String>>,
    /// The packages Runberth installed on request, and who needs each.
    requests: Option<crate::registry::Requests>,
}

impl Snapshot {
    fn read() -> Self {
        let on_demand = crate::dock::on_demand();
        let runners = cleanup::inventory(Path::new(paths::REGISTRY))
            .ok()
            .map(|inventory| {
                inventory
                    .runners
                    .iter()
                    .map(|runner| Runner {
                        repo: runner.entry.repo.clone(),
                        runner_id: runner.entry.runner_id.clone(),
                        service: service_state(&unit_name(&runner.entry.repo)),
                        ready: runner_ready(runner),
                    })
                    .collect()
            });
        Self {
            meminfo: fs::read_to_string("/proc/meminfo").unwrap_or_default(),
            load: fs::read_to_string("/proc/loadavg")
                .ok()
                .map(|load| load.split_whitespace().take(3).map(str::to_owned).collect()),
            disk_free: free_disk(Path::new("/")).ok(),
            holders: lock_holders(Path::new(paths::STATE_ROOT)),
            on_demand,
            dock: on_demand.then(|| service_state(crate::dock::DOCK_UNIT)),
            runners,
            host: HostConfig::load(Path::new(paths::HOST_CONFIG)).ok(),
            arch: Arch::host().ok(),
            manifests: crate::registry::Registry::host().manifests().ok(),
            requests: crate::registry::Registry::host().requests().ok(),
        }
    }

    fn text(&self) -> String {
        let mut lines = vec![render_memory(&self.meminfo)];
        if let Some(load) = &self.load {
            lines.push(format!("Load:    {} (1, 5, 15 min)", load.join(" ")));
        }
        if let Some(free) = self.disk_free {
            lines.push(format!("Disk:    {} GiB free on /", free / (1024 * MIB)));
        }
        lines.push(render_lock(self.holders.as_deref()));
        lines.push(match &self.dock {
            Some(dock) => format!("Mode:    on demand (dock {dock})"),
            None => "Mode:    always on".into(),
        });
        match &self.runners {
            Some(runners) if runners.is_empty() => lines.push("Runners: none connected".into()),
            Some(runners) => {
                lines.push("Runners:".into());
                for runner in runners {
                    let state = if self.on_demand
                        && self.dock.as_deref() == Some("active")
                        && runner.ready
                        && runner.service != "active"
                    {
                        "waiting (on demand)"
                    } else {
                        &runner.service
                    };
                    lines.push(format!("  {:<32} {state}", runner.repo));
                }
            }
            None => lines.push("Runners: run with sudo to list them".into()),
        }
        lines.join("\n")
    }

    /// The machine-readable form the desktop app reads over SSH. `format`
    /// changes only when a field is removed or changes meaning.
    fn json(&self) -> Value {
        let mib = |key| meminfo_bytes(&self.meminfo, key) / MIB;
        let swap_total = mib("SwapTotal");
        let holder_repo = |holder: &Holder| {
            self.runners
                .iter()
                .flatten()
                .find(|runner| runner.runner_id == holder.runner_id)
                .map(|runner| runner.repo.clone())
        };
        serde_json::json!({
            "format": 1,
            "version": env!("CARGO_PKG_VERSION"),
            "memory": (mib("MemTotal") > 0).then(|| serde_json::json!({
                "total_mib": mib("MemTotal"),
                "available_mib": mib("MemAvailable"),
                "swap_total_mib": swap_total,
                "swap_used_mib": swap_total.saturating_sub(mib("SwapFree")),
            })),
            "load": self.load,
            "disk_free_gib": self.disk_free.map(|free| free / (1024 * MIB)),
            "mode": if self.on_demand { "on-demand" } else { "always-on" },
            "dock": self.dock,
            "lock": self.holders.as_ref().map(|holders| holders.iter().map(|holder| serde_json::json!({
                "runner_id": holder.runner_id,
                "repo": holder_repo(holder),
                "seconds": holder.seconds,
            })).collect::<Vec<_>>()),
            "runners": self.runners.as_ref().map(|runners| runners.iter().map(|runner| serde_json::json!({
                "repo": runner.repo,
                "service": runner.service,
                "ready": runner.ready,
                "waiting": self.on_demand && self.dock.as_deref() == Some("active") && runner.ready && runner.service != "active",
                "manifest_sha": self.manifests.as_ref().and_then(|manifests| manifests.get(&runner.repo)),
            })).collect::<Vec<_>>()),
            // For `runberth init`, which writes a repository's opt-in file.
            "host": self.host.as_ref().map(|host| serde_json::json!({
                "owner": host.owner,
                "runberth": host.runberth,
                "runner_label": host.runner_label,
            })),
            "arch": self.arch.map(Arch::runner),
            "packages": self.requests,
        })
    }
}

/// Print the snapshot as JSON, for the desktop app.
pub fn status_json() -> Result<()> {
    println!("{}", Snapshot::read().json());
    Ok(())
}

fn snapshot() -> String {
    Snapshot::read().text()
}

/// Print a snapshot, or refresh it every `watch` seconds until interrupted.
pub fn status(watch: Option<u64>) -> Result<()> {
    let Some(seconds) = watch else {
        println!("{}", snapshot());
        return Ok(());
    };
    let interval = Duration::from_secs(seconds.max(1));
    loop {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let now = format!("{:02}:{:02}:{:02} UTC", now / 3600 % 24, now / 60 % 60, now % 60);
        // Clear the screen, then redraw; Ctrl-C ends the loop.
        print!(
            "\x1b[H\x1b[2J{}\n\n{now}, every {}s. Ctrl-C to stop.\n",
            snapshot(),
            interval.as_secs()
        );
        io::stdout().flush()?;
        sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_runner_is_not_reported_ready() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("actions-runner");
        fs::create_dir(&dir).unwrap();
        let record = cleanup::RunnerRecord {
            entry: crate::registry::RunnerEntry {
                repo: "owner/repo".into(),
                runner_id: "owner-repo".into(),
                user: "runberth-test".into(),
                home: temp.path().display().to_string(),
                runner_dir: dir.display().to_string(),
            },
            unit: Some("actions.runner.owner-repo.runberth-repo.service".into()),
            agent_id: Some(1),
        };
        assert!(!runner_ready(&record));
        fs::write(dir.join("runsvc.sh"), "").unwrap();
        fs::write(
            dir.join(".runner"),
            r#"{"agentId":1,"gitHubUrl":"https://github.com/owner/repo"}"#,
        )
        .unwrap();
        fs::set_permissions(dir.join("runsvc.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            dir.join(".env"),
            format!(
                "ACTIONS_RUNNER_HOOK_JOB_STARTED={}\nACTIONS_RUNNER_HOOK_JOB_COMPLETED={}\nRUNBERTH_RUNNER_ID=owner-repo\nRUNBERTH_STATE_DIR={}/owner-repo\nRUNBERTH_LOCK_FILE={}\n",
                paths::HOOK_STARTED, paths::HOOK_COMPLETED, paths::STATE_ROOT, paths::LOCK_FILE
            ),
        ).unwrap();
        assert!(runner_ready(&record));
    }

    #[test]
    fn memory_and_swap() {
        let meminfo = "MemTotal: 973824 kB\nMemFree: 1 kB\nMemAvailable: 347136 kB\n\
                       SwapTotal: 3145724 kB\nSwapFree: 1906684 kB\n";
        assert_eq!(
            render_memory(meminfo),
            "Memory:  612 MiB used of 951 MiB (339 MiB available)\nSwap:    1210 MiB used of 3071 MiB"
        );
    }

    #[test]
    fn missing_meminfo_is_named() {
        assert_eq!(render_memory(""), "Memory:  unavailable (no /proc/meminfo)");
    }

    #[test]
    fn lock_holders_come_from_live_leases() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        fs::create_dir(state.join("vantalter-a")).unwrap();
        fs::create_dir(state.join("vantalter-b")).unwrap();
        fs::create_dir(state.join("vantalter-c")).unwrap();
        let mut helper = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        fs::write(
            state.join("vantalter-a/vantalter-a.json"),
            format!(r#"{{"pid": {}}}"#, helper.id()),
        )
        .unwrap();
        fs::write(
            state.join("vantalter-b/vantalter-b.json"),
            r#"{"pid": 999999999}"#,
        )
        .unwrap();
        let holders = lock_holders(state).unwrap();
        assert_eq!(holders.len(), 1, "{holders:?}");
        assert_eq!(holders[0].runner_id, "vantalter-a");
        assert!(render_lock(Some(&holders)).starts_with("Lock:    held by vantalter-a (helper "));
        helper.kill().unwrap();
        helper.wait().unwrap();
        assert_eq!(render_lock(lock_holders(state).as_deref()), "Lock:    free");
    }

    #[test]
    fn unreadable_state_is_reported_as_such() {
        assert!(lock_holders(Path::new("/nonexistent/runberth")).is_none());
        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().join("vantalter-a");
        fs::create_dir(&private).unwrap();
        fs::write(private.join("vantalter-a.json"), "{}").unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o000)).unwrap();
        // Root can read anything, so only an unprivileged run can check this.
        if !crate::system::is_root() {
            assert!(lock_holders(temp.path()).is_none());
            assert!(render_lock(None).contains("run with sudo"));
        }
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn json_names_the_repository_holding_the_lock() {
        let snapshot = Snapshot {
            meminfo:
                "MemTotal: 973824 kB\nMemAvailable: 347136 kB\nSwapTotal: 3145724 kB\nSwapFree: 1906684 kB\n"
                    .into(),
            load: Some(vec!["0.10".into(), "0.20".into(), "0.30".into()]),
            disk_free: Some(35 * 1024 * MIB),
            holders: Some(vec![Holder {
                runner_id: "vantalter-portfolio".into(),
                pid: 42,
                seconds: 90,
            }]),
            on_demand: true,
            dock: Some("active".into()),
            runners: Some(vec![
                Runner {
                    repo: "vantalter/portfolio".into(),
                    runner_id: "vantalter-portfolio".into(),
                    service: "active".into(),
                    ready: true,
                },
                Runner {
                    repo: "vantalter/site".into(),
                    runner_id: "vantalter-site".into(),
                    service: "inactive".into(),
                    ready: true,
                },
            ]),
            host: Some(
                HostConfig::parse(
                    r#"{"version": 1, "owner": "vantalter", "runberth": "vantalter/runberth", "runner_label": "runberth-ci"}"#,
                )
                .unwrap(),
            ),
            arch: Some(Arch::Arm64),
            manifests: Some(std::collections::BTreeMap::from([(
                "vantalter/portfolio".to_owned(),
                "3f2a".to_owned(),
            )])),
            requests: Some(crate::registry::Requests::from([(
                "gcc".to_owned(),
                std::collections::BTreeSet::from(["vantalter/portfolio".to_owned()]),
            )])),
        };
        let json = snapshot.json();
        assert_eq!(json["format"], 1);
        assert_eq!(json["memory"]["total_mib"], 951);
        assert_eq!(json["memory"]["swap_used_mib"], 1210);
        assert_eq!(json["mode"], "on-demand");
        assert_eq!(json["lock"][0]["repo"], "vantalter/portfolio");
        assert_eq!(json["lock"][0]["seconds"], 90);
        assert_eq!(json["runners"][1]["waiting"], true);
        assert_eq!(
            json["host"],
            serde_json::json!({"owner": "vantalter", "runberth": "vantalter/runberth", "runner_label": "runberth-ci"})
        );
        assert_eq!(json["arch"], "arm64");
        assert_eq!(json["runners"][0]["manifest_sha"], "3f2a");
        assert!(json["runners"][1]["manifest_sha"].is_null());
        assert_eq!(json["packages"]["gcc"][0], "vantalter/portfolio");
        assert!(
            snapshot
                .text()
                .contains("vantalter/site                   waiting (on demand)")
        );

        let unprivileged = Snapshot {
            holders: None,
            runners: None,
            host: None,
            manifests: None,
            requests: None,
            ..snapshot
        };
        let json = unprivileged.json();
        assert!(json["lock"].is_null() && json["runners"].is_null() && json["host"].is_null());
    }

    #[test]
    fn durations() {
        assert_eq!(duration(42), "42s");
        assert_eq!(duration(252), "4m12s");
        assert_eq!(duration(7380), "2h03m");
    }
}
