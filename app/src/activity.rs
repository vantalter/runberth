//! Work the app does on its own or on request that takes a while, such as
//! connecting a repository or cleaning up the server: one list, shown the
//! same way everywhere. The tray spins while one runs, the menu shows each
//! at its top, and the Activity window on macOS shows a card for each:
//!
//!   Connecting aerofoil… 0:42 · Installing runner dependencies
//!   ✓ Connected aerofoil · took 1:12
//!   ✗ Couldn't connect aerofoil: GitHub rejected the token · took 0:03
//!
//! A result stays for a few minutes, or until the next activity starts.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use serde::Serialize;

/// How long a finished activity's result stays shown, in seconds.
const KEEP_RESULT: i64 = 5 * 60;
/// The most output lines an activity keeps; the oldest go first.
const KEEP_OUTPUT: usize = 5000;
/// The longest line kept whole: output is for reading, and a runaway line,
/// as a minified file printed by mistake, must not hold megabytes.
const KEEP_LINE: usize = 4000;

/// A line as kept: whole, or cut at KEEP_LINE characters with a note.
fn bounded(line: &str) -> String {
    match line.char_indices().nth(KEEP_LINE) {
        None => line.to_owned(),
        Some((end, _)) => format!(
            "{} … [{} more characters not kept]",
            &line[..end],
            line[end..].chars().count()
        ),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Activity {
    pub id: u64,
    /// What it is about, so the same work never runs twice at once: such as
    /// "cleanup", or "repo:OWNER/REPO" for connect, disconnect, and sync.
    pub key: String,
    /// What it does, as "Connecting aerofoil".
    pub title: String,
    /// The latest line from the server, or empty.
    pub step: String,
    /// When it started and finished, in seconds since the epoch.
    pub started: i64,
    pub finished: Option<i64>,
    pub ok: bool,
    /// Ended without failing, but with something to do next, as a test that
    /// reached a server without Runberth: neither a success nor an error.
    pub notice: bool,
    /// How it ended, as "Connected aerofoil" or "Couldn't connect
    /// aerofoil: the reason".
    pub result: String,
    /// The repository it changes, for the menu's repository submenus.
    pub repo: Option<String>,
    /// "Connecting", "Disconnecting", or "Syncing" for a repository.
    pub verb: String,
    /// Every line the work printed, for Show Output.
    #[serde(skip)]
    pub output: VecDeque<String>,
    /// Step n of m, from the work's numbered lines, as `[3/7] Installing
    /// Runberth`; None from work that prints none, as an older server.
    pub progress: Option<(u8, u8)>,
    /// The server it works on, as the menu names it: `ubuntu@203.0.113.10`.
    pub target: String,
    /// When it last printed a line, in seconds since the epoch.
    pub heard: Option<i64>,
}

/// What a percentage counter line says before its number, as `(Reading
/// database ... ` in `(Reading database ... 45%`; None for other lines.
fn counter_prefix(line: &str) -> Option<&str> {
    let number = line.trim_end().strip_suffix('%')?;
    let prefix = number.trim_end_matches(|c: char| c.is_ascii_digit());
    (prefix.len() < number.len() && !prefix.trim().is_empty()).then_some(prefix)
}

/// Whether work with this key changes the server: an install or update, a
/// cleanup, and a repository's connect, disconnect, or sync. A connection
/// test only reads.
fn changes(key: &str) -> bool {
    key == "install" || key == "cleanup" || key.starts_with("repo:")
}

/// "Installing Runberth" as "installing Runberth", to follow a colon.
fn lowercase_first(title: &str) -> String {
    let mut chars = title.chars();
    chars
        .next()
        .map_or_else(String::new, |first| first.to_lowercase().chain(chars).collect())
}

/// A numbered step line, as `[3/7] Installing Runberth`: 3, 7, and its name.
pub fn numbered(line: &str) -> Option<(u8, u8, &str)> {
    let rest = line.strip_prefix('[')?;
    let (count, name) = rest.split_once("] ")?;
    let (number, total) = count.split_once('/')?;
    let (number, total) = (number.parse().ok()?, total.parse().ok()?);
    (number >= 1 && number <= total && !name.trim().is_empty()).then(|| (number, total, name.trim()))
}

impl Activity {
    pub fn running(&self) -> bool {
        self.finished.is_none()
    }

    pub fn has_output(&self) -> bool {
        !self.output.is_empty()
    }

    /// The whole output as a file to read: what it was, when it started,
    /// every line, and how it ended.
    pub fn report(&self, now: i64, started: &str) -> String {
        let mut text = format!("{}\nStarted {started}\n\n", self.title);
        for line in &self.output {
            text.push_str(line);
            text.push('\n');
        }
        text.push('\n');
        text.push_str(&match self.finished {
            None => format!("Still running after {}\n", clock(now - self.started)),
            Some(_) => format!("{}\n", self.line(now)),
        });
        text
    }

    /// The lines the menu shows: two while it runs, one after.
    pub fn menu_lines(&self, now: i64) -> Vec<String> {
        match self.finished {
            None => {
                let mut lines = vec![match self.progress {
                    Some((number, total)) => format!("{} · {number} of {total}", self.title),
                    None => format!("{}… {}", self.title, clock(now - self.started)),
                }];
                if !self.step.is_empty() {
                    lines.push(self.step.clone());
                }
                lines
            }
            Some(finished) => vec![self.outcome(finished)],
        }
    }

    /// One line, as the output's report ends with it.
    pub fn line(&self, now: i64) -> String {
        match self.finished {
            // The bar beside it shows how far it is.
            None if self.progress.is_some() => format!("{} · {}", self.title, self.step),
            None if self.step.is_empty() => format!("{}… {}", self.title, clock(now - self.started)),
            None => format!("{}… {} · {}", self.title, clock(now - self.started), self.step),
            Some(finished) => self.outcome(finished),
        }
    }

    fn outcome(&self, finished: i64) -> String {
        let mark = match (self.ok, self.notice) {
            (true, true) => "ⓘ",
            (true, false) => "✓",
            (false, _) => "✗",
        };
        // Work done at once has no time worth saying.
        match finished - self.started {
            0 => format!("{mark} {}", self.result),
            took => format!("{mark} {} · took {}", self.result, clock(took)),
        }
    }
}

/// "2:05" for a running time in seconds.
pub fn clock(seconds: i64) -> String {
    let seconds = seconds.max(0);
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// The activities, and what to do when they change.
#[derive(Default)]
pub struct Activities {
    list: Vec<Activity>,
    next: u64,
}

impl Activities {
    /// Starts one, unless one with the same key runs; the finished ones'
    /// results go, as the new one is now the latest news.
    pub fn begin(&mut self, key: &str, title: &str, repo: Option<&str>, verb: &str, now: i64) -> Option<u64> {
        if self
            .list
            .iter()
            .any(|activity| activity.key == key && activity.running())
        {
            return None;
        }
        // One change to the server at a time: a second would race the first
        // on the same host, so it ends at once, saying what it waits for.
        if let Some(blocker) = changes(key).then(|| self.change_running()).flatten() {
            let reason = if blocker.contains("needs verification") {
                blocker
            } else {
                format!("{blocker} is still running")
            };
            let refused = format!("Couldn't start {}: {reason}", lowercase_first(title));
            let id = self.begin_unchecked(key, title, repo, verb, now);
            self.finish(id, false, &refused, now);
            return None;
        }
        Some(self.begin_unchecked(key, title, repo, verb, now))
    }

    /// The title of the change to the server under way, if one is.
    pub fn change_running(&self) -> Option<String> {
        self.list
            .iter()
            .find(|activity| activity.running() && changes(&activity.key))
            .map(|activity| activity.title.clone())
            .or_else(uncertain_change)
    }

    fn begin_unchecked(&mut self, key: &str, title: &str, repo: Option<&str>, verb: &str, now: i64) -> u64 {
        self.list.retain(Activity::running);
        self.next += 1;
        self.list.push(Activity {
            id: self.next,
            key: key.to_owned(),
            title: title.to_owned(),
            step: String::new(),
            started: now,
            finished: None,
            ok: false,
            result: String::new(),
            repo: repo.map(str::to_owned),
            verb: verb.to_owned(),
            notice: false,
            output: VecDeque::new(),
            progress: None,
            target: String::new(),
            heard: None,
        });
        self.next
    }

    pub fn step(&mut self, id: u64, step: &str) {
        if let Some(activity) = self.list.iter_mut().find(|activity| activity.id == id) {
            // The output keeps the line as it came, except that a counter
            // redrawn in place, as apt's `(Reading database ... 45%`,
            // replaces its previous count rather than adding a line each time.
            let redrawn = activity.output.back().is_some_and(|last| {
                counter_prefix(last).is_some_and(|prefix| counter_prefix(step) == Some(prefix))
            });
            if redrawn {
                activity.output.pop_back();
            }
            activity.output.push_back(bounded(step));
            // The oldest go first, without moving the rest.
            if activity.output.len() > KEEP_OUTPUT {
                activity.output.pop_front();
            }
            let name = if let Some((number, total, name)) = numbered(step) {
                activity.progress = Some((number, total));
                name
            } else if activity.progress.is_some() {
                // Between numbered steps, other lines go to the output only.
                return;
            } else {
                step
            };
            // apt's lines end in "...", and the menu adds its own "…".
            name.trim_end_matches(['.', ' ', '…'])
                .clone_into(&mut activity.step);
        }
    }

    fn find_mut(&mut self, id: u64) -> Option<&mut Activity> {
        self.list.iter_mut().find(|activity| activity.id == id)
    }

    pub fn finish(&mut self, id: u64, ok: bool, result: &str, now: i64) {
        if let Some(activity) = self.list.iter_mut().find(|activity| activity.id == id) {
            activity.finished = Some(now);
            activity.ok = ok;
            result.clone_into(&mut activity.result);
            activity.step.clear();
        }
    }

    /// Ends one without a result, as a step that leads to a question.
    pub fn dismiss(&mut self, id: u64) {
        self.list.retain(|activity| activity.id != id);
    }

    /// Running ones, and results from the last few minutes.
    pub fn current(&self, now: i64) -> Vec<Activity> {
        self.list
            .iter()
            .filter(|activity| {
                activity
                    .finished
                    .is_none_or(|finished| now - finished < KEEP_RESULT)
            })
            .cloned()
            .collect()
    }
}

static ACTIVITIES: Mutex<Activities> = Mutex::new(Activities {
    list: Vec::new(),
    next: 0,
});
/// Called after every change, to redraw the menu and Settings.
static ON_CHANGE: OnceLock<fn()> = OnceLock::new();

pub fn on_change(callback: fn()) {
    let _ = ON_CHANGE.set(callback);
}

fn changed() {
    if let Some(callback) = ON_CHANGE.get() {
        callback();
    }
}

fn now() -> i64 {
    crate::runs::now()
}

/// A running activity, ended with `finish` or `dismiss`.
pub struct Handle(u64);

impl Handle {
    pub fn id(&self) -> u64 {
        self.0
    }

    pub fn set_target(&self, server: &crate::config::Server) -> Result<(), String> {
        if let Ok(mut activities) = ACTIVITIES.lock() {
            if let Some(activity) = activities.find_mut(self.0) {
                activity.target = server.label();
                if changes(&activity.key) {
                    note_change(activity, Some(&server.identity()))?;
                }
            }
        }
        changed();
        Ok(())
    }

    pub fn step(&self, step: &str) {
        if let Ok(mut activities) = ACTIVITIES.lock() {
            activities.step(self.0, step);
            if let Some(activity) = activities.find_mut(self.0) {
                activity.heard = Some(now());
            }
        }
        changed();
    }

    pub fn finish(self, ok: bool, result: &str) {
        if let Ok(mut activities) = ACTIVITIES.lock() {
            forget_change(&activities, self.0);
            activities.finish(self.0, ok, result, now());
        }
        changed();
    }

    /// End an operation whose remote outcome is not established. The journal
    /// remains as a fallback if the separate retry guard could not be saved.
    pub fn finish_unverified(self, result: &str) {
        if let Ok(mut activities) = ACTIVITIES.lock() {
            // Once the guard is saved it reports this change; the journal
            // would also say at the next launch that the app quit partway,
            // which it did not.
            if uncertain_path().exists() {
                forget_change(&activities, self.0);
            }
            activities.finish(self.0, false, result, now());
        }
        changed();
    }

    /// Ends it without failing, with a next step, as a neutral notice.
    pub fn notice(self, result: &str) {
        if let Ok(mut activities) = ACTIVITIES.lock() {
            activities.finish(self.0, true, result, now());
            if let Some(activity) = activities.find_mut(self.0) {
                activity.notice = true;
            }
        }
        changed();
    }

    pub fn dismiss(self) {
        if let Ok(mut activities) = ACTIVITIES.lock() {
            forget_change(&activities, self.0);
            activities.dismiss(self.0);
        }
        changed();
    }
}

/// A change to the server under way, kept in a file while it runs: if the
/// app quits or crashes before it ends, the next launch says so, rather than
/// leaving the server's state unknown or starting it again.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unfinished {
    #[serde(default)]
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub verb: String,
    pub target: String,
    #[serde(default)]
    pub target_identity: String,
    pub started: i64,
}

fn unfinished_path() -> std::path::PathBuf {
    crate::config::config_dir().join("unfinished-change.json")
}

fn uncertain_path() -> std::path::PathBuf {
    crate::config::config_dir().join("unverified-change")
}

static UNCERTAIN_IN_MEMORY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The server the settings name now, as the guard records servers.
fn current_identity() -> Option<String> {
    crate::config::load(&crate::config::settings_path())
        .ok()?
        .server()
        .map(crate::config::Server::identity)
}

/// Why changes wait: an earlier change on the server the settings name now,
/// or on an unknown one, ended without its result being verified. A record
/// for another server blocks nothing here: changes go to this one.
fn uncertain_change() -> Option<String> {
    // Unit tests never read the real app's state.
    if cfg!(test) {
        return None;
    }
    let saved = UNCERTAIN_IN_MEMORY
        .lock()
        .ok()
        .and_then(|current| current.clone())
        .or_else(|| std::fs::read_to_string(uncertain_path()).ok())?;
    let mut lines = saved.splitn(3, '\n');
    let kind = lines.next()?;
    let identity = lines.next()?;
    if !identity.is_empty() && current_identity().as_deref() != Some(identity) {
        return None;
    }
    let target = lines.next().unwrap_or("the server");
    let recovery = if kind == "cleanup" {
        "review a fresh cleanup plan before trying again"
    } else if kind.starts_with("repo:") {
        "use Test Connection to check the repository on this server and GitHub"
    } else {
        "use Test Connection before trying again"
    };
    Some(format!(
        "an earlier change on {target} needs verification; {recovery}"
    ))
}

/// The kind of the record for this server, or for an unknown one, which a
/// test of the server in the settings may verify.
pub fn uncertain_kind(identity: &str) -> Option<String> {
    let saved = UNCERTAIN_IN_MEMORY
        .lock()
        .ok()
        .and_then(|current| current.clone())
        .or_else(|| std::fs::read_to_string(uncertain_path()).ok())?;
    let mut lines = saved.splitn(3, '\n');
    let kind = lines.next()?;
    let recorded = lines.next()?;
    (recorded == identity || recorded.is_empty()).then(|| kind.to_owned())
}

pub fn mark_uncertain(kind: &str, identity: &str, label: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = uncertain_path();
    let _ = std::fs::create_dir_all(path.parent().expect("a settings folder"));
    let saved = format!("{kind}\n{identity}\n{label}");
    let temporary = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut persisted = false;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
    {
        if file.write_all(saved.as_bytes()).is_ok() && file.sync_all().is_ok() {
            persisted = std::fs::rename(&temporary, &path).is_ok();
        }
    }
    if let Ok(mut current) = UNCERTAIN_IN_MEMORY.lock() {
        *current = (!persisted).then_some(saved);
    }
    changed();
}

pub fn clear_uncertain(kind: &str, identity: &str) {
    let current = UNCERTAIN_IN_MEMORY
        .lock()
        .ok()
        .and_then(|value| value.clone())
        .or_else(|| std::fs::read_to_string(uncertain_path()).ok());
    let recorded = current.as_deref().and_then(|value| value.split('\n').nth(1));
    if (recorded == Some(identity) || recorded == Some(""))
        && current
            .as_deref()
            .is_some_and(|value| value.starts_with(&format!("{kind}\n")))
    {
        if let Ok(mut value) = UNCERTAIN_IN_MEMORY.lock() {
            *value = None;
        }
        let _ = std::fs::remove_file(uncertain_path());
        let _ = std::fs::remove_file(unfinished_path());
        changed();
    }
}

/// Notes the change that starts, readable only by you.
fn note_change(activity: &Activity, identity: Option<&str>) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let note = Unfinished {
        key: activity.key.clone(),
        title: activity.title.clone(),
        verb: activity.verb.clone(),
        target: activity.target.clone(),
        target_identity: identity.map(str::to_owned).unwrap_or_else(|| {
            crate::config::load(&crate::config::settings_path())
                .ok()
                .and_then(|config| config.server().map(crate::config::Server::identity))
                .unwrap_or_default()
        }),
        started: activity.started,
    };
    let path = unfinished_path();
    let dir = path.parent().expect("a settings folder");
    std::fs::create_dir_all(dir).map_err(|error| format!("Cannot save operation journal: {error}"))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| format!("Cannot save operation journal: {error}"))?
        .as_nanos();
    let temporary = path.with_extension(format!("tmp.{}.{nonce}", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(
            serde_json::to_string(&note)
                .expect("journal serializes")
                .as_bytes(),
        )?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|error| format!("Cannot save operation journal: {error}"))
}

/// Forgets the change once it ends, however it ends.
fn forget_change(activities: &Activities, id: u64) {
    let change = activities
        .list
        .iter()
        .any(|activity| activity.id == id && activity.running() && changes(&activity.key));
    if change {
        let _ = std::fs::remove_file(unfinished_path());
    }
}

/// A change the app did not see end, from its last run. Keep the journal until
/// recovery clears its guard, so another crash cannot lose both records.
pub fn take_unfinished() -> Result<Option<Unfinished>, String> {
    take_unfinished_at(&unfinished_path())
}

/// Removes the journal of an interrupted change once its hold is saved,
/// which then reports it; kept while only the journal remembers it.
pub fn forget_unfinished_once_held() {
    if uncertain_path().exists() {
        let _ = std::fs::remove_file(unfinished_path());
    }
}

fn take_unfinished_at(path: &std::path::Path) -> Result<Option<Unfinished>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Cannot read operation journal: {error}")),
    };
    let unfinished =
        serde_json::from_str(&text).map_err(|error| format!("Operation journal is invalid: {error}"))?;
    Ok(Some(unfinished))
}

/// Starts an activity, or None when the same work already runs.
pub fn begin(key: &str, title: &str) -> Option<Handle> {
    begin_for(key, title, None, "")
}

/// Starts an activity that changes a repository.
pub fn begin_for(key: &str, title: &str, repo: Option<&str>, verb: &str) -> Option<Handle> {
    let id = {
        let mut activities = ACTIVITIES.lock().ok()?;
        let Some(id) = activities.begin(key, title, repo, verb, now()) else {
            // Refused, as while another change runs: the reason is listed.
            drop(activities);
            changed();
            return None;
        };
        // The server it works on, as set when it starts.
        if let Some(activity) = activities.find_mut(id) {
            activity.target = crate::config::load(&crate::config::settings_path())
                .ok()
                .and_then(|config| config.server().map(crate::config::Server::label))
                .unwrap_or_default();
            if changes(key) {
                if let Err(error) = note_change(activity, None) {
                    activities.finish(id, false, &error, now());
                    drop(activities);
                    changed();
                    return None;
                }
            }
        }
        id
    };
    changed();
    Some(Handle(id))
}

/// The change to the server under way, by its title, if one is: automatic
/// work, as a sync, waits for its next turn instead of being refused.
pub fn change_running() -> Option<String> {
    ACTIVITIES.lock().ok()?.change_running()
}

/// Records work that already ended, such as one done by the native side.
pub fn record(key: &str, title: &str, ok: bool, result: &str) {
    if let Some(handle) = begin(key, title) {
        handle.finish(ok, result);
    }
}

/// One activity, while it is shown.
pub fn find(id: u64) -> Option<Activity> {
    current().into_iter().find(|activity| activity.id == id)
}

pub fn current() -> Vec<Activity> {
    ACTIVITIES
        .lock()
        .map(|activities| activities.current(now()))
        .unwrap_or_default()
}

/// Whether any activity runs, which turns the tray's spinner.
pub fn any_running() -> bool {
    current().iter().any(Activity::running)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_journal_remains_until_recovery() {
        let dir = std::env::temp_dir().join(format!("runberth-journal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("unfinished-change.json");
        std::fs::write(&path, "{incomplete").unwrap();
        assert!(take_unfinished_at(&path).unwrap_err().contains("invalid"));
        assert!(path.exists());
        let valid = Unfinished {
            key: "repo:o/r".into(),
            title: "Connecting r".into(),
            verb: "Connecting".into(),
            target: "ubuntu@host".into(),
            target_identity: "host-id".into(),
            started: 1,
        };
        std::fs::write(&path, serde_json::to_string(&valid).unwrap()).unwrap();
        assert_eq!(take_unfinished_at(&path).unwrap(), Some(valid));
        assert!(path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn running_and_finished_lines_read_the_same_everywhere() {
        let mut activities = Activities::default();
        let id = activities.begin(
            "repo:o/aerofoil",
            "Connecting aerofoil",
            Some("o/aerofoil"),
            "Connecting",
            100,
        );
        let id = id.unwrap();
        let running = &activities.current(142)[0];
        assert_eq!(running.menu_lines(142), ["Connecting aerofoil… 0:42"]);
        activities.step(id, "Installing runner dependencies ...");
        let running = &activities.current(142)[0];
        assert_eq!(
            running.menu_lines(142),
            ["Connecting aerofoil… 0:42", "Installing runner dependencies"]
        );
        assert_eq!(
            running.line(142),
            "Connecting aerofoil… 0:42 · Installing runner dependencies"
        );
        activities.finish(id, true, "Connected aerofoil", 172);
        let done = &activities.current(180)[0];
        assert_eq!(done.menu_lines(180), ["✓ Connected aerofoil · took 1:12"]);
        assert_eq!(done.line(180), "✓ Connected aerofoil · took 1:12");
    }

    #[test]
    fn the_same_work_never_runs_twice_and_results_make_way() {
        let mut activities = Activities::default();
        let cleanup = activities
            .begin("cleanup", "Removing Runberth from the server", None, "", 0)
            .unwrap();
        assert_eq!(activities.begin("cleanup", "again", None, "", 1), None);
        activities.finish(cleanup, false, "Couldn't remove Runberth: no token", 3);
        assert_eq!(
            activities.current(4)[0].line(4),
            "✗ Couldn't remove Runberth: no token · took 0:03"
        );
        // A new activity is the latest news: the old result goes.
        activities
            .begin("install", "Installing Runberth on the server", None, "", 10)
            .unwrap();
        let current = activities.current(11);
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].key, "install");
    }

    #[test]
    fn numbered_steps_give_progress_and_a_clean_step() {
        assert_eq!(
            numbered("[3/7] Installing Runberth"),
            Some((3, 7, "Installing Runberth"))
        );
        for not in [
            "[0/7] x",
            "[8/7] x",
            "[3/7]",
            "[a/7] x",
            "3/7 x",
            "(Reading database ... 5%",
        ] {
            assert_eq!(numbered(not), None, "{not}");
        }
        let mut activities = Activities::default();
        let id = activities
            .begin("install", "Updating Runberth on the server", None, "", 0)
            .unwrap();
        activities.step(id, "[2/7] Downloading Runberth v0.2.5 (runberth-x86_64)");
        activities.step(id, "Valid Runberth host: vantalter/runberth");
        let running = &activities.current(42)[0];
        assert_eq!(running.progress, Some((2, 7)));
        // The step stays the numbered one's name; the other line is output.
        assert_eq!(running.step, "Downloading Runberth v0.2.5 (runberth-x86_64)");
        assert_eq!(running.output.len(), 2);
        assert_eq!(
            running.menu_lines(42),
            [
                "Updating Runberth on the server · 2 of 7",
                "Downloading Runberth v0.2.5 (runberth-x86_64)"
            ]
        );
        assert_eq!(
            running.line(42),
            "Updating Runberth on the server · Downloading Runberth v0.2.5 (runberth-x86_64)"
        );
    }

    #[test]
    fn one_change_to_the_server_runs_at_a_time() {
        let mut activities = Activities::default();
        let install = activities
            .begin("install", "Installing Runberth on the server", None, "", 0)
            .unwrap();
        // A read goes ahead; a change says what it waits for.
        assert!(
            activities
                .begin("test", "Testing the connection", None, "", 1)
                .is_some()
        );
        assert_eq!(
            activities.begin("repo:o/r", "Connecting r", Some("o/r"), "Connecting", 1),
            None
        );
        let refused = activities
            .current(1)
            .into_iter()
            .find(|a| a.key == "repo:o/r")
            .unwrap();
        assert!(!refused.running() && !refused.ok);
        assert_eq!(
            refused.result,
            "Couldn't start connecting r: Installing Runberth on the server is still running"
        );
        assert_eq!(
            activities.change_running().as_deref(),
            Some("Installing Runberth on the server")
        );
        activities.finish(install, true, "Installed", 2);
        assert_eq!(activities.change_running(), None);
        assert!(
            activities
                .begin("cleanup", "Removing Runberth from the server", None, "", 3)
                .is_some()
        );
    }

    #[test]
    fn a_flood_of_output_stays_bounded_and_quick() {
        let mut activities = Activities::default();
        let id = activities.begin("cleanup", "Cleaning up", None, "", 0).unwrap();
        let huge = "x".repeat(1_000_000);
        activities.step(id, &huge);
        let started = std::time::Instant::now();
        for n in 0..100_000 {
            activities.step(id, &format!("line {n} of a long package install"));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let output = &activities.current(1)[0].output;
        assert_eq!(output.len(), KEEP_OUTPUT);
        assert!(output.iter().all(|line| line.chars().count() < KEEP_LINE + 60));
        assert_eq!(
            bounded(&huge[..KEEP_LINE + 5]),
            format!("{} … [5 more characters not kept]", &huge[..KEEP_LINE])
        );
    }

    #[test]
    fn a_counter_redrawn_in_place_keeps_one_line() {
        let mut activities = Activities::default();
        let id = activities.begin("cleanup", "Cleaning up", None, "", 0).unwrap();
        for line in [
            "Removing gcc",
            "(Reading database ... 5%",
            "(Reading database ... 45%",
            "(Reading database ... 100%",
            "Progress: 10%",
            "Progress: 20%",
            "Done",
        ] {
            activities.step(id, line);
        }
        assert_eq!(
            activities.current(1)[0].output,
            [
                "Removing gcc",
                "(Reading database ... 100%",
                "Progress: 20%",
                "Done"
            ]
        );
        assert_eq!(counter_prefix("100%"), None, "a number alone is no counter");
        assert_eq!(counter_prefix("[3/7] Installing"), None);
    }

    #[test]
    fn the_output_keeps_every_line_as_it_came() {
        let mut activities = Activities::default();
        let id = activities
            .begin("cleanup", "Removing Runberth from the server", None, "", 0)
            .unwrap();
        assert!(!activities.current(0)[0].has_output());
        activities.step(id, "Stopping the runners");
        activities.step(id, "Removing gcc-15 (15.2.0) ...");
        let running = &activities.current(5)[0];
        assert_eq!(
            running.output,
            ["Stopping the runners", "Removing gcc-15 (15.2.0) ..."]
        );
        assert_eq!(running.step, "Removing gcc-15 (15.2.0)");
        assert!(running.report(5, "17:10").ends_with("Still running after 0:05\n"));
        activities.finish(id, true, "Removed Runberth from the server", 9);
        let report = activities.current(9)[0].report(9, "17:10");
        assert_eq!(
            report,
            "Removing Runberth from the server\nStarted 17:10\n\nStopping the runners\n\
             Removing gcc-15 (15.2.0) ...\n\n✓ Removed Runberth from the server · took 0:09\n"
        );
        for n in 0..KEEP_OUTPUT + 10 {
            activities.step(id, &n.to_string());
        }
        let output = &activities.current(9)[0].output;
        assert_eq!(output.len(), KEEP_OUTPUT);
        assert_eq!(
            output.back().map(String::as_str),
            Some((KEEP_OUTPUT + 9).to_string().as_str())
        );
    }

    #[test]
    fn work_done_at_once_says_no_time() {
        let mut activities = Activities::default();
        let id = activities
            .begin("command-line", "Installing the runberth command", None, "", 50)
            .unwrap();
        activities.finish(id, true, "Installed the runberth command", 50);
        assert_eq!(
            activities.current(50)[0].line(50),
            "✓ Installed the runberth command"
        );
    }

    #[test]
    fn results_fade_after_a_few_minutes_and_dismissed_ones_go() {
        let mut activities = Activities::default();
        let test = activities
            .begin("test", "Testing the connection", None, "", 0)
            .unwrap();
        activities.finish(test, true, "Connected", 2);
        assert_eq!(activities.current(2 + KEEP_RESULT - 1).len(), 1);
        assert!(activities.current(2 + KEEP_RESULT).is_empty());
        let plan = activities
            .begin("cleanup", "Reading the cleanup plan", None, "", 10)
            .unwrap();
        activities.dismiss(plan);
        assert!(activities.current(11).is_empty());
    }
}
