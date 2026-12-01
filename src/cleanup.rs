//! Remove exactly the VPS resources Runberth recorded.
//!
//! The default is a dry run. Execution requires root and either a GitHub
//! token on stdin to unregister the runners or an explicit assertion that
//! they were already removed from GitHub.

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::bail;
use crate::error::{Context, Result};
use crate::gate::try_lock;
use crate::github::{API, Api};
use crate::names::{runner_name, unit_name, valid_package, valid_repo};
use crate::packages;
use crate::paths;
use crate::registry::{RunnerEntry, SwapEntry, read_record};
use crate::swap::fstab_without_swap;
use crate::system::{self, private_root_file};

pub struct RunnerRecord {
    pub entry: RunnerEntry,
    pub unit: Option<String>,
    pub agent_id: Option<u64>,
}

pub struct Inventory {
    pub root: PathBuf,
    pub runners: Vec<RunnerRecord>,
    pub swap: Option<SwapEntry>,
    pub packages: Vec<String>,
}

fn require_private_dir(path: &Path, what: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path).context(path.display())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("{what} is not a directory: {}", path.display());
    }
    if system::is_root() && (meta.uid() != 0 || meta.mode() & 0o077 != 0) {
        bail!("{what} must be root-owned and mode 0700: {}", path.display());
    }
    Ok(())
}

/// A registry record that must be private to root when running as root.
fn read_private<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let value = read_record(path)?;
    if value.is_some() {
        private_root_file(path)?;
    }
    Ok(value)
}

pub fn has_shared_marker(root: &Path) -> Result<bool> {
    let marker = root.join("shared-owned");
    if system::is_symlink(&marker) {
        bail!("Shared ownership marker is a symlink");
    }
    private_root_file(&marker)
}

fn runner_record(path: &Path) -> Result<RunnerRecord> {
    let Some(entry) = read_private::<RunnerEntry>(path)? else {
        bail!("Runner record vanished: {}", path.display());
    };
    if !valid_repo(&entry.repo) || RunnerEntry::expected(&entry.repo)? != entry {
        bail!("Invalid runner record: {}", path.display());
    }
    if path.file_name() != Some(format!("{}.json", entry.runner_id).as_ref()) {
        bail!("Runner ID mismatch: {}", path.display());
    }
    let runner_dir = Path::new(&entry.runner_dir);

    // The unit name is derived from the repository, never read from the
    // runner account's writable files, so a job cannot redirect or block it.
    let unit = unit_name(&entry.repo);
    let unit_file = Path::new(paths::UNIT_DIR).join(&unit);
    if system::is_symlink(&unit_file) {
        bail!("Service file is a symlink: {}", unit_file.display());
    }
    let unit = if unit_file.exists() {
        let text = fs::read_to_string(&unit_file).context(unit_file.display())?;
        let expected = [
            format!("ExecStart={}/runsvc.sh", entry.runner_dir),
            format!("User={}", entry.user),
        ];
        if !expected
            .iter()
            .all(|line| text.lines().any(|candidate| candidate.trim() == line))
        {
            bail!("Service does not match runner record: {}", unit_file.display());
        }
        Some(unit)
    } else {
        None
    };

    let agent_id = match read_record::<Value>(&runner_dir.join(".runner"))? {
        None => None,
        Some(config) => {
            let Some(id) = config["agentId"].as_u64().filter(|id| *id > 0) else {
                bail!("Invalid GitHub runner ID in {}/.runner", entry.runner_dir);
            };
            if config["agentName"].as_str() != Some(runner_name(&entry.repo).as_str()) {
                bail!("Unexpected GitHub runner name in {}/.runner", entry.runner_dir);
            }
            Some(id)
        }
    };
    Ok(RunnerRecord {
        entry,
        unit,
        agent_id,
    })
}

pub fn inventory(root: &Path) -> Result<Inventory> {
    let empty = Inventory {
        root: root.to_owned(),
        runners: Vec::new(),
        swap: None,
        packages: Vec::new(),
    };
    if system::is_symlink(root) {
        bail!("Registry root is a symlink");
    }
    if !root.is_dir() {
        return Ok(empty);
    }
    require_private_dir(root, "Registry root")?;
    has_shared_marker(root)?;

    let runners_dir = root.join("runners");
    let mut runners = Vec::new();
    if system::present(&runners_dir) {
        require_private_dir(&runners_dir, "Runner registry directory")?;
        let mut files: Vec<PathBuf> = fs::read_dir(&runners_dir)
            .context(runners_dir.display())?
            .map(|item| item.map(|item| item.path()))
            .collect::<std::io::Result<_>>()?;
        files.retain(|path| path.extension().is_some_and(|ext| ext == "json"));
        files.sort();
        for path in files {
            runners.push(runner_record(&path)?);
        }
    }

    let swap = read_private::<SwapEntry>(&root.join("swap.json"))?;
    if let Some(swap) = &swap {
        if SwapEntry::new(swap.size_gib).ok().as_ref() != Some(swap) {
            bail!("Unexpected swap record");
        }
    }
    let mut packages: Vec<String> = read_private(&root.join("packages.json"))?.unwrap_or_default();
    if packages.iter().any(|package| !valid_package(package)) {
        bail!("Invalid package record");
    }
    packages.sort();
    packages.dedup();
    Ok(Inventory {
        runners,
        swap,
        packages,
        ..empty
    })
}

pub fn show_plan(inventory: &Inventory) -> Result<()> {
    println!("Runberth server cleanup plan:");
    for runner in &inventory.runners {
        let entry = &runner.entry;
        let github_id = runner.agent_id.map_or_else(
            || format!("unknown, will look up {}", runner_name(&entry.repo)),
            |id| id.to_string(),
        );
        println!(
            "  runner {}: GitHub ID {github_id}, service {}, user {}, home {}",
            entry.repo,
            runner.unit.as_deref().unwrap_or("none"),
            entry.user,
            entry.home
        );
    }
    if crate::dock::on_demand() {
        println!("  on-demand dock: {}", crate::dock::DOCK_UNIT);
    }
    match sudoers_rule() {
        Some(true) => println!("  passwordless sudo rule: {SUDOERS}"),
        Some(false) => println!("  {SUDOERS} exists but is not Runberth's rule; it stays"),
        None => {}
    }
    if has_shared_marker(&inventory.root)? {
        println!("  shared paths: /opt/runberth, /var/lib/runberth, /var/lock/runberth, /etc/runberth");
    } else {
        println!("  shared paths: no Runberth ownership marker");
    }
    println!(
        "  swap: {}",
        inventory
            .swap
            .as_ref()
            .map_or("none recorded", |swap| swap.path.as_str())
    );
    let packages = if inventory.packages.is_empty() {
        "none recorded".into()
    } else {
        inventory.packages.join(", ")
    };
    println!("  newly installed apt packages: {packages}");
    println!("  source repository workflows are outside this cleanup");
    Ok(())
}

/// Hash every resource and identity used by the cleanup plan. The desktop
/// app sends this back on execute; an intervening management change then
/// makes execution fail before removal starts.
pub fn plan_fingerprint(inventory: &Inventory) -> Result<String> {
    let runners: Vec<_> = inventory
        .runners
        .iter()
        .map(|runner| {
            serde_json::json!({
                "entry": runner.entry,
                "unit": runner.unit,
                "agent_id": runner.agent_id,
            })
        })
        .collect();
    let state = serde_json::json!({
        "runners": runners,
        "swap": inventory.swap,
        "packages": inventory.packages,
        "dock": crate::dock::on_demand(),
        "sudoers": sudoers_rule(),
        "shared": has_shared_marker(&inventory.root)?,
    });
    Ok(format!("{:x}", Sha256::digest(state.to_string().as_bytes())))
}

/// Find a registration whose local .runner was never written or was lost.
pub fn find_github_runner(api: &dyn Api, repo: &str) -> Result<Option<u64>> {
    let name = runner_name(repo);
    let listing = api.json(
        "GET",
        &format!("{API}/repos/{repo}/actions/runners?name={name}&per_page=100"),
    )?;
    let matches: Vec<u64> = listing["runners"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|runner| runner["name"].as_str() == Some(name.as_str()))
        .filter_map(|runner| runner["id"].as_u64())
        .collect();
    match matches[..] {
        [] => Ok(None),
        [id] => Ok(Some(id)),
        _ => bail!("Several GitHub runners named {name} in {repo}; review manually"),
    }
}

/// Before treating a 404 as "already removed", confirm the token can see
/// the repository at all.
fn confirm_absent(api: &dyn Api, repo: &str, id: u64) -> Result<()> {
    api.json("GET", &format!("{API}/repos/{repo}"))?;
    println!("GitHub runner {id} already absent from {repo}");
    Ok(())
}

pub fn delete_github_runner(api: &dyn Api, repo: &str, id: u64) -> Result<()> {
    let url = format!("{API}/repos/{repo}/actions/runners/{id}");
    let remote = api.call("GET", &url)?;
    match remote.status {
        404 => return confirm_absent(api, repo, id),
        200..=299 => {}
        status => bail!("GitHub returned {status} for GET {url}"),
    }
    if remote.body["id"].as_u64() != Some(id)
        || remote.body["name"].as_str() != Some(runner_name(repo).as_str())
    {
        bail!("GitHub runner identity mismatch for {repo} ID {id}");
    }
    match api.call("DELETE", &url)?.status {
        204 => println!("Unregistered {repo} runner {id} from GitHub"),
        // A previous cleanup attempt may have deleted this runner already.
        404 => confirm_absent(api, repo, id)?,
        status => bail!("Unexpected GitHub response for {repo}: {status}"),
    }
    Ok(())
}

fn remove_swap(swap: &Option<SwapEntry>) -> Result<()> {
    let Some(swap) = swap else { return Ok(()) };
    if swap.path != paths::SWAP_FILE || system::is_symlink(Path::new(&swap.path)) {
        bail!("Unexpected managed path: {}", swap.path);
    }
    let active = fs::read_to_string("/proc/swaps").unwrap_or_default();
    if active
        .lines()
        .skip(1)
        .any(|line| line.split_whitespace().next() == Some(&swap.path))
    {
        system::run("swapoff", &[&swap.path])?;
    }
    let fstab = Path::new("/etc/fstab");
    if system::is_symlink(fstab) {
        bail!("/etc/fstab is a symlink");
    }
    let text = fs::read_to_string(fstab).context("/etc/fstab")?;
    if let Some(updated) = fstab_without_swap(&text)? {
        let mode = fs::metadata(fstab)?.mode() & 0o7777;
        system::write_atomic(fstab, updated.as_bytes(), mode)?;
    }
    system::remove_file_if_present(Path::new(&swap.path))
}

pub const SUDOERS: &str = "/etc/sudoers.d/runberth";

/// Whether a sudoers file only grants Runberth's own commands, as
/// `install-vps.sh --sudoers` and the setup guide write it.
pub fn sudoers_is_runberths(text: &str) -> bool {
    let text = text.replace("\\\n", " ");
    let rules: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    !rules.is_empty()
        && rules.iter().all(|rule| {
            let Some((who, commands)) = rule.split_once("NOPASSWD:") else {
                return false;
            };
            who.trim_end().ends_with("ALL=(root)")
                && commands
                    .split(',')
                    .all(|command| command.trim().starts_with(&format!("{} ", paths::BIN)))
        })
}

/// The installed sudo rule: Some(true) if it is Runberth's to remove,
/// Some(false) if something else is there, None if absent.
fn sudoers_rule() -> Option<bool> {
    let path = Path::new(SUDOERS);
    let meta = fs::symlink_metadata(path).ok()?;
    let owned = meta.is_file() && meta.uid() == 0;
    Some(owned && fs::read_to_string(path).is_ok_and(|text| sudoers_is_runberths(&text)))
}

fn remove_packages(recorded: &[String]) -> Result<()> {
    let installed: Vec<&str> = recorded
        .iter()
        .map(String::as_str)
        .filter(|package| packages::is_installed(package))
        .collect();
    if installed.is_empty() {
        return Ok(());
    }
    let mut simulate = vec!["-s", "purge", "--"];
    simulate.extend(&installed);
    let simulation = system::output("apt-get", &simulate)?;
    let native = system::output("dpkg", &["--print-architecture"])?;
    let untracked = packages::untracked_removals(&simulation, &installed, native.trim());
    if !untracked.is_empty() {
        bail!("apt would remove untracked packages: {untracked:?}");
    }
    println!(
        "Removing {} apt packages; this can take a few minutes",
        installed.len()
    );
    let mut purge = vec!["purge", "-y", "--"];
    purge.extend(&installed);
    system::run("apt-get", &purge)
}

/// Delete a runner's GitHub registration, found by its local ID or its name.
fn unregister(api: &dyn Api, runner: &RunnerRecord) -> Result<()> {
    let repo = &runner.entry.repo;
    match runner
        .agent_id
        .map_or_else(|| find_github_runner(api, repo), |id| Ok(Some(id)))?
    {
        Some(id) => delete_github_runner(api, repo, id),
        None => {
            println!("No GitHub runner named {} in {repo}", runner_name(repo));
            Ok(())
        }
    }
}

/// Disable a stopped runner unit and remove its files; the caller reloads.
fn remove_service(unit: &str) -> Result<()> {
    system::run("systemctl", &["disable", unit])?;
    system::remove_file_if_present(&Path::new(paths::UNIT_DIR).join(unit))?;
    system::remove_tree(&Path::new(paths::UNIT_DIR).join(format!("{unit}.d")))
}

/// Remove a runner's account and home, including the runner and its caches.
fn remove_account(entry: &RunnerEntry) -> Result<()> {
    if let Some(account) = system::lookup_user(&entry.user)? {
        if account.home != Path::new(&entry.home) {
            bail!("User home changed for {}; review manually", entry.user);
        }
        system::run("userdel", &["-r", &entry.user])?;
    }
    system::remove_tree(Path::new(&entry.home))
}

/// Remove one connected repository's runner: its GitHub registration,
/// service, account, home, and state. Runberth itself, other runners, swap,
/// and packages stay. The registry record goes last, so an interrupted run
/// can be repeated.
pub fn disconnect(repo: &str, api: Option<&dyn Api>, github_removed: bool) -> Result<()> {
    if !system::is_root() {
        bail!("Run with sudo: sudo /opt/runberth/bin/runberth disconnect OWNER/REPO < github-token");
    }
    system::require_installed()?;
    let inventory = inventory(Path::new(paths::REGISTRY))?;
    let Some(runner) = inventory.runners.iter().find(|runner| runner.entry.repo == repo) else {
        bail!("{repo} is not connected; `runberth cleanup` lists the connected repositories");
    };
    if !github_removed && api.is_none() {
        bail!("Provide a GitHub token on stdin or --github-removed");
    }
    let entry = &runner.entry;
    let lock = lock_idle_job(Path::new(paths::LOCK_FILE), runner.unit.is_some())?;
    if runner.unit.as_deref().is_some_and(crate::dock::worker_running) {
        bail!("A job worker is starting on {repo}; wait for it to finish, then run disconnect again");
    }
    // The dock may hold a broker session for this runner; close it first.
    let dock_was_running = crate::dock::pause_dock()?;
    let result = (|| {
        if runner.unit.as_deref().is_some_and(crate::dock::worker_running) {
            bail!("A job worker is starting on {repo}; wait for it to finish, then run disconnect again");
        }
        println!(
            "Disconnecting {repo}: service {}, user {}, home {}",
            runner.unit.as_deref().unwrap_or("none"),
            entry.user,
            entry.home
        );
        use crate::progress::{DISCONNECT, step};
        // Withdraw the registration while the unit still exists. If GitHub
        // rejects the request, its runner remains available when the dock
        // resumes, and no service has been stopped yet.
        step(1, DISCONNECT, "Removing its GitHub registration");
        if let (false, Some(api)) = (github_removed, api) {
            unregister(api, runner)?;
        }
        if runner.unit.as_deref().is_some_and(crate::dock::worker_running) {
            bail!(
                "A job worker appeared while disconnecting {repo}; leave its service running and retry later"
            );
        }
        step(2, DISCONNECT, "Stopping the runner");
        if let Some(unit) = &runner.unit {
            system::run("systemctl", &["stop", unit])?;
        }
        step(3, DISCONNECT, "Removing its service and account");
        if let Some(unit) = &runner.unit {
            remove_service(unit)?;
            system::run("systemctl", &["daemon-reload"])?;
        }
        remove_account(entry)?;
        system::remove_tree(&Path::new(paths::STATE_ROOT).join(&entry.runner_id))?;
        // Keep the runner record until its package requests are released.
        // If apt fails, a second disconnect can finish the partial removal.
        step(4, DISCONNECT, "Removing packages nothing needs");
        let registry = crate::registry::Registry::host();
        crate::packages::request(&registry, repo, &[])?.print(repo);
        let record = inventory
            .root
            .join("runners")
            .join(format!("{}.json", entry.runner_id));
        system::remove_file_if_present(&record)?;
        registry.set_manifest(repo, None)?;
        Ok(())
    })();
    drop(lock);
    let resumed = crate::dock::resume_dock(dock_was_running);
    match (result, resumed) {
        (Err(error), Err(resume)) => bail!("{error}; also could not restart the on-demand dock: {resume}"),
        (Err(error), _) => return Err(error),
        (Ok(()), Err(resume)) => return Err(resume),
        (Ok(()), Ok(())) => {}
    }
    println!("Disconnected {repo}. Remove .github/runberth.json there if it should not reconnect.");
    Ok(())
}

/// How long a change waits for a running build to release the job lock.
pub const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

pub fn lock_idle_job(path: &Path, services_exist: bool) -> Result<Option<File>> {
    lock_idle_job_within(path, services_exist, LOCK_WAIT)
}

pub fn lock_idle_job_within(
    path: &Path,
    services_exist: bool,
    wait: std::time::Duration,
) -> Result<Option<File>> {
    if system::present(path) {
        if system::is_symlink(path) {
            bail!("Job lock is a symlink: {}", path.display());
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .context(path.display())?;
        // Another repository's build holds it: wait for that build rather
        // than fail at once, saying so, as builds take minutes.
        let started = std::time::Instant::now();
        let mut said = false;
        while !try_lock(lock.as_raw_fd())? {
            if started.elapsed() >= wait {
                bail!(
                    "A job lock is still held: a build has run for more than {} minutes; try again after it finishes",
                    wait.as_secs() / 60
                );
            }
            if !said {
                println!("Waiting for a running build to finish before changing the server");
                said = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(500).min(wait));
        }
        Ok(Some(lock))
    } else if services_exist {
        // As after a reboot of a server installed before the lock was
        // recreated at boot: `runberth update` restores it.
        bail!(
            "Job lock {} is missing while runner services exist; run `runberth update` to restore it",
            path.display()
        );
    } else {
        Ok(None)
    }
}

pub fn execute(inventory: &Inventory, api: Option<&dyn Api>, github_removed: bool) -> Result<()> {
    if !system::is_root() {
        bail!("Execution requires root");
    }
    if inventory.root != Path::new(paths::REGISTRY) {
        bail!("Execution only accepts the default /etc/runberth registry");
    }
    if !inventory.root.is_dir() {
        bail!("No Runberth registry exists; nothing to remove");
    }
    // Every recorded runner may be registered on GitHub, even without a local
    // .runner file, so each one needs a token or an explicit assertion.
    if !inventory.runners.is_empty() && !github_removed && api.is_none() {
        bail!("Provide a GitHub token on stdin or --github-removed");
    }

    // Hold the job gate before touching any service. Stopping a runner uses
    // KillMode=control-group and would otherwise kill an active job before
    // the old, later lock check could observe it.
    let lock = lock_idle_job(
        Path::new(paths::LOCK_FILE),
        inventory.runners.iter().any(|runner| runner.unit.is_some()),
    )?;
    for unit in inventory
        .runners
        .iter()
        .filter_map(|runner| runner.unit.as_deref())
    {
        if crate::dock::worker_running(unit) {
            bail!("A job worker is starting in {unit}; wait for it to finish before cleanup");
        }
    }

    // The dock holds broker sessions and starts runners: stop and remove it
    // before anything else.
    // Each step says what it does before it starts: the desktop app shows
    // these lines while a cleanup of several minutes runs.
    use crate::dock::Services;
    use crate::progress::{CLEANUP, step};
    step(1, CLEANUP, "Closing the on-demand sessions");
    let dock_was_running = crate::dock::pause_dock()?;
    // Undoes steps 1 and 2: the runners that were running start again, and
    // the dock resumes, so a refusal leaves every repository as it was.
    let restore = |stopped: &[&str]| -> Result<()> {
        for unit in stopped {
            crate::dock::Systemd.start(unit)?;
        }
        crate::dock::resume_dock(dock_was_running)
    };
    // Stop every runner before removing anything: once stopped, none can
    // take a new job, so a worker that appears here leaves nothing changed.
    step(2, CLEANUP, "Stopping the runners");
    let mut stopped = Vec::new();
    for unit in inventory
        .runners
        .iter()
        .filter_map(|runner| runner.unit.as_deref())
    {
        if crate::dock::worker_running(unit) {
            let refused = format!("A job worker appeared in {unit}; retry cleanup after it finishes");
            if let Err(resume) = restore(&stopped) {
                bail!("{refused}; also could not restart the runners: {resume}");
            }
            bail!("{refused}");
        }
        let was_active = crate::dock::Systemd.is_active(unit);
        system::run("systemctl", &["stop", unit])?;
        if was_active {
            stopped.push(unit);
        }
    }
    // Keep services and the dock configuration intact until GitHub accepts
    // removal. A rejected token must not switch every repository offline.
    let unregister_result = (|| {
        if let (false, Some(api)) = (github_removed, api) {
            for runner in &inventory.runners {
                unregister(api, runner)?;
            }
        }
        Ok(())
    })();
    if let Err(error) = unregister_result {
        if let Err(resume) = restore(&stopped) {
            bail!("{error}; also could not restart the runners: {resume}");
        }
        return Err(error);
    }
    // Only now, with the registrations gone, the dock itself goes.
    if crate::dock::on_demand() {
        system::run("systemctl", &["disable", "--now", crate::dock::DOCK_UNIT])?;
        system::remove_file_if_present(&crate::dock::unit_path())?;
        system::run("systemctl", &["daemon-reload"])?;
    }
    step(3, CLEANUP, "Removing runner services");
    for unit in inventory
        .runners
        .iter()
        .filter_map(|runner| runner.unit.as_deref())
    {
        remove_service(unit)?;
    }
    if !inventory.runners.is_empty() {
        system::run("systemctl", &["daemon-reload"])?;
    }
    step(4, CLEANUP, "Removing the runners' accounts and caches");
    for runner in &inventory.runners {
        remove_account(&runner.entry)?;
    }

    step(5, CLEANUP, "Removing the swap file");
    remove_swap(&inventory.swap)?;
    step(6, CLEANUP, "Removing the packages Runberth installed");
    remove_packages(&inventory.packages)?;
    match sudoers_rule() {
        Some(true) => system::remove_file_if_present(Path::new(SUDOERS))?,
        Some(false) => println!("Left {SUDOERS} in place: it is not only Runberth's rule; review it"),
        None => {}
    }
    let shared = has_shared_marker(&inventory.root)?;
    step(7, CLEANUP, "Removing Runberth's files");
    if shared {
        system::remove_tree(Path::new(paths::OPT))?;
        system::remove_tree(Path::new(paths::STATE_ROOT))?;
    }
    // Close our lock before removing its file and directory.
    drop(lock);
    if shared {
        system::remove_tree(Path::new(paths::LOCK_DIR))?;
        system::remove_file_if_present(Path::new(paths::LOCK_TMPFILES))?;
        if system::group_id(paths::RUNNER_GROUP)?.is_some() {
            system::run("groupdel", &[paths::RUNNER_GROUP])?;
        }
    }
    system::remove_tree(&inventory.root)?;
    println!("Runberth server cleanup complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::github::testing::Fake;

    const REPO: &str = "vantalter/example";
    const RUNNER_URL: &str = "https://api.github.com/repos/vantalter/example/actions/runners/123";
    const REPO_URL: &str = "https://api.github.com/repos/vantalter/example";
    const LIST_URL: &str =
        "https://api.github.com/repos/vantalter/example/actions/runners?name=runberth-example&per_page=100";

    #[test]
    fn busy_job_blocks_cleanup_before_any_service_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.lock");
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        assert!(try_lock(held.as_raw_fd()).unwrap());
        assert!(
            lock_idle_job_within(&path, true, std::time::Duration::ZERO)
                .unwrap_err()
                .0
                .contains("job lock is still held")
        );
        // A build that ends during the wait lets the change go ahead.
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(held);
        });
        assert!(
            lock_idle_job_within(&path, true, std::time::Duration::from_secs(10))
                .unwrap()
                .is_some()
        );
        releaser.join().unwrap();
        assert!(lock_idle_job(&path, true).unwrap().is_some());
        assert!(lock_idle_job(&dir.path().join("missing"), true).is_err());
    }

    #[test]
    fn plan_fingerprint_changes_with_managed_resources() {
        let root = tempfile::tempdir().unwrap();
        let mut inventory = Inventory {
            root: root.path().to_owned(),
            runners: Vec::new(),
            swap: None,
            packages: Vec::new(),
        };
        let original = plan_fingerprint(&inventory).unwrap();
        assert_eq!(original.len(), 64);
        inventory.packages.push("gcc".into());
        assert_ne!(plan_fingerprint(&inventory).unwrap(), original);
    }

    #[test]
    fn only_runberths_sudo_rule_is_recognized() {
        let installed = "ubuntu ALL=(root) NOPASSWD: /opt/runberth/bin/runberth connect *, \
            /opt/runberth/bin/runberth disconnect *, /opt/runberth/bin/runberth cleanup, \
            /opt/runberth/bin/runberth cleanup *, /opt/runberth/bin/runberth status, \
            /opt/runberth/bin/runberth status *, /opt/runberth/bin/runberth logs *\n";
        assert!(sudoers_is_runberths(installed));
        assert!(sudoers_is_runberths(
            "# Runberth\nubuntu ALL=(root) NOPASSWD: /opt/runberth/bin/runberth cleanup\n"
        ));
        for other in [
            "",
            "ubuntu ALL=(ALL) NOPASSWD: ALL\n",
            "ubuntu ALL=(root) NOPASSWD: /opt/runberth/bin/runberth status, /usr/bin/bash\n",
            "ubuntu ALL=(root) NOPASSWD: /opt/runberth/bin/runberth status\nubuntu ALL=(ALL) ALL\n",
            "ubuntu ALL=(root) NOPASSWD: /opt/runberth/bin/runberthX status\n",
        ] {
            assert!(!sudoers_is_runberths(other), "{other:?}");
        }
    }

    #[test]
    fn github_runner_name_must_match_before_delete() {
        let api = Fake::default().reply("GET", RUNNER_URL, 200, json!({"id": 123, "name": "unrelated"}));
        assert!(
            delete_github_runner(&api, REPO, 123)
                .unwrap_err()
                .0
                .contains("identity mismatch")
        );
        assert_eq!(*api.calls.borrow(), [format!("GET {RUNNER_URL}")]);
    }

    #[test]
    fn matching_runner_is_deleted() {
        let api = Fake::default()
            .reply(
                "GET",
                RUNNER_URL,
                200,
                json!({"id": 123, "name": "runberth-example"}),
            )
            .reply("DELETE", RUNNER_URL, 204, Value::Null);
        delete_github_runner(&api, REPO, 123).unwrap();
    }

    #[test]
    fn absent_runner_needs_a_visible_repository() {
        let api =
            Fake::default()
                .reply("GET", RUNNER_URL, 404, Value::Null)
                .reply("GET", REPO_URL, 200, json!({}));
        delete_github_runner(&api, REPO, 123).unwrap();
        let api = Fake::default().reply("GET", RUNNER_URL, 404, Value::Null).reply(
            "GET",
            REPO_URL,
            404,
            Value::Null,
        );
        assert!(
            delete_github_runner(&api, REPO, 123).is_err(),
            "a 404 for the repository must not count as removed"
        );
    }

    #[test]
    fn runner_without_local_identity_is_found_by_exact_name() {
        let listing = json!({"runners": [{"id": 7, "name": "runberth-example-old"},
                                         {"id": 9, "name": "runberth-example"}]});
        let api = Fake::default().reply("GET", LIST_URL, 200, listing);
        assert_eq!(find_github_runner(&api, REPO).unwrap(), Some(9));
    }

    #[test]
    fn missing_or_ambiguous_runner_name() {
        let api = Fake::default().reply("GET", LIST_URL, 200, json!({"runners": []}));
        assert_eq!(find_github_runner(&api, REPO).unwrap(), None);
        let twins = json!({"runners": [{"id": 1, "name": "runberth-example"},
                                       {"id": 2, "name": "runberth-example"}]});
        let api = Fake::default().reply("GET", LIST_URL, 200, twins);
        assert!(
            find_github_runner(&api, REPO)
                .unwrap_err()
                .0
                .contains("review manually")
        );
    }
}
