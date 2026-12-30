//! The tray menu, built from one refresh as JSON for the native side, with
//! the action behind each item's id.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

use serde_json::{Value, json};

use crate::activity::Activity;
use crate::github::{Job, Run};
use crate::runs::{decisive, epoch, failed, mark, outcome, short, span};
use crate::server::{Fault, Runner, Status};
use crate::updates;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Open(String),
    Refresh,
    Settings,
    Login,
    CheckUpdates,
    /// Register and start the repository's runner.
    Connect(String),
    /// Remove the repository's runner.
    Disconnect(String),
    /// Open the repository's latest lock notes and runner journal.
    Logs(String),
    /// Run `runberth update` in a terminal, where sudo can ask for a password.
    UpdateServer,
    /// Open GitHub's bug report form, prefilled.
    Report,
    /// Open an activity's whole output in the text editor.
    ShowOutput(u64),
    /// macOS: the Activity window, with the work's steps and its output.
    ShowActivity,
    Quit,
}

#[derive(Clone)]
pub struct RepoView {
    pub repo: String,
    pub runner: Option<Runner>,
    pub runs: Result<Vec<Run>, String>,
    /// Jobs of the runs that have not finished.
    pub jobs: HashMap<u64, Vec<Job>>,
}

#[derive(Clone)]
pub struct View {
    pub server_target: Option<crate::config::Server>,
    /// "user@host", or None until the settings name a server.
    pub server_name: Option<String>,
    pub server: Option<Result<Status, Fault>>,
    pub repos: Vec<RepoView>,
    pub errors: Vec<String>,
    /// Why job results cannot be read: no token, or one GitHub rejects.
    pub token_error: Option<String>,
    /// When the token expires, as GitHub says: seconds since the Unix epoch.
    pub token_expires: Option<i64>,
    /// 1 on, 0 off, 2 awaiting approval, -1 unsupported.
    pub login: i32,
    /// Sparkle handles updates in the macOS app.
    pub sparkle: bool,
    pub update: updates::Status,
    /// Work in progress, and recent results: see activity.rs.
    pub activities: Vec<Activity>,
    /// Private repositories that could be connected, or None without a token.
    pub candidates: Option<Vec<String>>,
    /// A cleanup removed Runberth from this server, which has not answered
    /// since.
    pub removed: bool,
    pub now: i64,
}

#[derive(Default)]
struct Builder {
    actions: HashMap<u32, Action>,
}

impl Builder {
    fn id(&mut self) -> u32 {
        // Native menus update asynchronously. Never let an old click name a
        // different action; stale IDs are absent from the current action map.
        // A compare-and-swap loop, as fetch_update is deprecated on newer
        // Rust and its replacement, try_update, is missing from 1.87.
        let mut id = NEXT_ID.load(Ordering::Relaxed);
        loop {
            assert!(id < i32::MAX as u32, "menu IDs exhausted");
            match NEXT_ID.compare_exchange_weak(id, id + 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(previous) => return previous,
                Err(current) => id = current,
            }
        }
    }
    /// A line that says something rather than does something: drawn as
    /// readable text on macOS, not as a greyed-out command.
    fn info(&mut self, label: impl Into<String>) -> Value {
        json!({"id": self.id(), "label": label.into(), "enabled": false, "info": true})
    }
    fn item(&mut self, label: impl Into<String>, action: Action) -> Value {
        let id = self.id();
        self.actions.insert(id, action);
        json!({"id": id, "label": label.into(), "enabled": true})
    }
    /// Separators have ids too: the Linux tray's menu protocol needs one per item.
    fn separator(&mut self) -> Value {
        json!({"id": self.id(), "separator": true})
    }
    fn submenu(&mut self, label: impl Into<String>, children: Vec<Value>) -> Value {
        json!({"id": self.id(), "label": label.into(), "enabled": true, "children": children})
    }
}

fn when(run: &Run, now: i64) -> String {
    if run.active() {
        let started = run.run_started_at.as_deref().and_then(epoch);
        return match (run.status.as_str(), started) {
            ("in_progress", Some(start)) => format!("running {}", span(now - start)),
            _ => outcome(run),
        };
    }
    epoch(&run.updated_at).map_or_else(String::new, |at| format!("{} ago", span(now - at)))
}

fn run_label(run: &Run, now: i64) -> String {
    let mut parts = vec![format!("{} {}", mark(run), run.workflow())];
    if let Some(branch) = &run.head_branch {
        parts.push(branch.clone());
    }
    parts.push(when(run, now));
    parts.join(" · ")
}

fn job_label(job: &Job) -> String {
    let state = match (job.status.as_str(), job.conclusion.as_deref()) {
        ("completed", Some(conclusion)) => conclusion.replace('_', " "),
        (status, _) => status.replace('_', " "),
    };
    match job.runner_name.as_deref().filter(|name| !name.is_empty()) {
        Some(runner) => format!("    {} — {state} on {runner}", job.name),
        None => format!("    {} — {state}", job.name),
    }
}

/// A connected repository's submenu. `server` is None while the server does
/// not answer: the repository is listed from its last answer, without the
/// runner's state or the actions that need the server.
fn repo_item(
    builder: &mut Builder,
    view: &RepoView,
    server: Option<&Status>,
    operation: Option<&str>,
    now: i64,
) -> Value {
    let name = short(&view.repo);
    let holder = server.and_then(|status| status.holder(&view.repo));
    let mut children = Vec::new();
    let label = match &view.runs {
        Err(error) => {
            children.push(builder.info(error.clone()));
            format!("{name} — job results unavailable")
        }
        Ok(runs) if runs.is_empty() => {
            children.push(builder.info("No workflow runs yet"));
            format!("{name} — no runs yet")
        }
        Ok(runs) => {
            for run in runs {
                children.push(builder.item(run_label(run, now), Action::Open(run.html_url.clone())));
                for job in view.jobs.get(&run.id).into_iter().flatten() {
                    children.push(builder.info(job_label(job)));
                }
            }
            // An unfinished run is what the repository is doing; otherwise
            // its latest result.
            let latest = runs.iter().find(|run| run.active()).unwrap_or(&runs[0]);
            format!("{} {name} — {}", mark(latest), run_label_short(latest, now))
        }
    };
    let incomplete = server.is_some() && view.runner.as_ref().is_some_and(|runner| !runner.ready);
    let label = if incomplete {
        format!("{name} — connection incomplete")
    } else {
        label
    };
    let mut status = Vec::new();
    if server.is_none() {
        status.push("Server unreachable — runner state unknown".to_owned());
    } else if incomplete {
        status.push("Runner setup did not finish".to_owned());
    } else if let Some(holder) = holder {
        status.push(format!(
            "Running on the server for {}",
            span(holder.seconds as i64)
        ));
    } else if let Some(runner) = &view.runner {
        status.push(if runner.waiting {
            "Runner asleep until a job arrives".to_owned()
        } else {
            format!("Runner service {}", runner.service)
        });
    }
    let mut items: Vec<Value> = status.into_iter().map(|line| builder.info(line)).collect();
    if !items.is_empty() {
        items.push(builder.separator());
    }
    items.extend(children);
    items.push(builder.separator());
    items.push(builder.item(
        "Open Actions on GitHub",
        Action::Open(format!("https://github.com/{}/actions", view.repo)),
    ));
    if server.is_none() {
        items.push(builder.info("Show Logs"));
        items.push(builder.info("Disconnect"));
        return builder.submenu(label, items);
    }
    items.push(builder.item("Show Logs", Action::Logs(view.repo.clone())));
    if let Some(verb) = operation {
        items.push(builder.info(format!("{verb}…")));
        return builder.submenu(format!("{name} — {}…", verb.to_lowercase()), items);
    }
    if incomplete {
        items.push(builder.item("Finish Connection", Action::Connect(view.repo.clone())));
    }
    // A second item to choose confirms it: disconnecting cannot be undone.
    let confirm = vec![
        builder.item(
            format!("Disconnect {}", view.repo),
            Action::Disconnect(view.repo.clone()),
        ),
        builder.info("Removes its runner from the server and GitHub"),
    ];
    items.push(builder.submenu("Disconnect", confirm));
    builder.submenu(label, items)
}

/// The connect, disconnect, or sync running on a repository.
fn repo_activity<'a>(view: &'a View, repo: &str) -> Option<&'a Activity> {
    view.activities
        .iter()
        .find(|activity| activity.running() && activity.repo.as_deref() == Some(repo))
}

/// Private repositories to connect, which must have .github/runberth.json.
fn connect_item(builder: &mut Builder, view: &View) -> Value {
    let busy = |repo: &String| repo_activity(view, repo).is_some();
    let connected = |repo: &String| view.repos.iter().any(|connected| connected.repo == *repo);
    let mut items = Vec::new();
    match &view.candidates {
        None => items.push(builder.info("Listing repositories needs a GitHub token")),
        Some(candidates) => {
            let available: Vec<&String> = candidates
                .iter()
                .filter(|repo| !connected(repo) && !busy(repo))
                .collect();
            if available.is_empty() {
                items.push(builder.info("No other private repositories"));
            }
            for repo in available {
                items.push(builder.item(repo.clone(), Action::Connect(repo.clone())));
            }
            items.push(builder.separator());
            items.push(builder.info("Each needs .github/runberth.json on its default branch"));
        }
    }
    builder.submenu("Connect Repository", items)
}

/// How long before a token expires the app says so.
pub const TOKEN_WARNING: i64 = 7 * 86_400;

/// "expires in 3 days", "expires in 5 hours": only within the last week
/// before the token expires, as there is nothing to do before then. An
/// expired token is GitHub's to report, as a rejected one.
pub fn token_expiry(expires: Option<i64>, now: i64) -> Option<String> {
    let left = expires? - now;
    if left <= 0 || left > TOKEN_WARNING {
        return None;
    }
    Some(match left {
        0..3600 => "expires in less than an hour".to_owned(),
        3600..7200 => "expires in 1 hour".to_owned(),
        7200..86_400 => format!("expires in {} hours", left / 3600),
        86_400..172_800 => "expires in 1 day".to_owned(),
        _ => format!("expires in {} days", left / 86_400),
    })
}

/// "CI · running 9m" or "CI passed · 5m ago".
fn run_label_short(run: &Run, now: i64) -> String {
    if run.active() {
        format!("{} · {}", run.workflow(), when(run, now))
    } else {
        format!("{} {} · {}", run.workflow(), outcome(run), when(run, now))
    }
}

/// The tray's icon state: offline when the server does not answer, attention
/// when job results need a working GitHub token, running, failed when a
/// repository's latest run that passed or failed failed, success when every
/// such run passed, or idle when there is nothing to report. A cancelled or
/// skipped run says neither, so it never hides the failure before it.
fn icon(view: &View) -> (&'static str, usize) {
    let active = view
        .repos
        .iter()
        .filter_map(|repo| repo.runs.as_ref().ok())
        .flatten()
        .filter(|run| run.active())
        .count();
    // Work the app does turns the spinner, even on a server that is down
    // or has no Runberth yet, as while installing it.
    if view.activities.iter().any(Activity::running) {
        return ("running", active);
    }
    let server = match &view.server {
        Some(Ok(status)) => status,
        _ => return ("offline", active),
    };
    // Without a working token there are no results: a broken setup must not
    // look like a quiet server, nor like one that is down.
    if view.token_error.is_some() {
        return ("attention", 0);
    }
    let held = server.lock.as_ref().is_some_and(|lock| !lock.is_empty());
    if active > 0 || held {
        return ("running", active);
    }
    let latest: Vec<&Run> = view
        .repos
        .iter()
        .filter_map(|repo| repo.runs.as_ref().ok()?.iter().find(|run| decisive(run)))
        .collect();
    let state = if latest.iter().any(|run| failed(run)) {
        "failed"
    } else if !latest.is_empty()
        && latest
            .iter()
            .all(|run| run.conclusion.as_deref() == Some("success"))
    {
        "success"
    } else {
        "idle"
    };
    (state, 0)
}

pub fn build(view: &View) -> (Value, HashMap<u32, Action>) {
    let mut builder = Builder::default();
    let mut items = Vec::new();
    let status = view.server.as_ref().and_then(|server| server.as_ref().ok());
    // Work in progress and recent results, above everything, in the same
    // words as the Activity window.
    for activity in &view.activities {
        for line in activity.menu_lines(view.now) {
            items.push(builder.info(short_line(&line)));
        }
        // Linux, with no Activity window, opens each one's output.
        if !SETTINGS_WINDOW && activity.has_output() {
            items.push(builder.item("Show Output", Action::ShowOutput(activity.id)));
        }
    }
    if !view.activities.is_empty() {
        // On macOS, under the work: its steps and everything it printed.
        if SETTINGS_WINDOW {
            items.push(builder.item("Show Activity…", Action::ShowActivity));
        }
        items.push(builder.separator());
    }
    match (&view.server_name, &view.server) {
        (None, _) => items.push(builder.info("No server set — choose Settings…")),
        (Some(name), Some(Ok(status))) => {
            items.push(builder.info(format!("{name} · Runberth {}", status.version)));
            if updates::server_is_older(&status.version) {
                let label = format!("Update Server to {}…", env!("CARGO_PKG_VERSION"));
                items.push(builder.item(label, Action::UpdateServer));
            }
            if let Some(memory) = &status.memory {
                items.push(builder.info(format!(
                    "Memory {} of {} MiB · swap {} MiB",
                    memory.total_mib.saturating_sub(memory.available_mib),
                    memory.total_mib,
                    memory.swap_used_mib
                )));
            }
            let mode = if status.mode == "on-demand" {
                "On demand"
            } else {
                "Always on"
            };
            let lock = match status.lock.as_deref() {
                None => "lock unknown".to_owned(),
                Some([]) => "idle".to_owned(),
                Some(holders) => {
                    let names: Vec<&str> = holders
                        .iter()
                        .map(|holder| holder.repo.as_deref().map_or(holder.runner_id.as_str(), short))
                        .collect();
                    format!("busy with {}", names.join(", "))
                }
            };
            items.push(builder.info(format!("{mode} · {lock}")));
        }
        // Just cleaned up, or answering without Runberth: reachable, and
        // ready for an install.
        (Some(name), Some(Err(fault))) if view.removed || *fault == Fault::NotInstalled => {
            let state = if view.removed {
                "Runberth removed"
            } else {
                "connected · Runberth not installed"
            };
            items.push(builder.info(format!("{name} — {state}")));
            // Installing asks for options: Settings has them, and Linux,
            // without a Settings window, has the command.
            items.push(builder.info(INSTALL_HINT));
        }
        (Some(_), Some(Err(Fault::NotInstalled))) => unreachable!("handled with a removed server"),
        (Some(name), Some(Err(Fault::Unreachable(error)))) => {
            items.push(builder.info(format!("{name} — unreachable")));
            items.push(builder.info(error.clone()));
        }
        // It answered and has Runberth, but its status could not be read.
        (Some(name), Some(Err(Fault::Unavailable(error)))) => {
            items.push(builder.info(format!("{name} — Runberth status unavailable")));
            items.push(builder.info(error.clone()));
            // `runberth update` fixes both: it installs this version and the rule.
            if error.contains("too old") || error.contains("sudoers rule") {
                items.push(builder.item("Update Server…", Action::UpdateServer));
            }
        }
        (Some(name), None) => items.push(builder.info(format!("{name} — connecting…"))),
    }
    for error in view.token_error.iter().chain(&view.errors) {
        items.push(builder.info(error.clone()));
    }
    if view.token_error.is_none() {
        if let Some(expiry) = token_expiry(view.token_expires, view.now) {
            // macOS renews it in Settings > GitHub; Linux in the Secret Service.
            items.push(if SETTINGS_WINDOW {
                builder.item(
                    format!("GitHub token {expiry} — renew it in Settings…"),
                    Action::Settings,
                )
            } else {
                builder.info(format!(
                    "GitHub token {expiry} — store a new one with secret-tool"
                ))
            });
        }
    }
    // A server without Runberth has no repositories section, not even an
    // empty one.
    let missing = view.removed || matches!(&view.server, Some(Err(Fault::NotInstalled)));
    if !(missing && view.repos.is_empty()) {
        items.push(builder.separator());
    }
    if view.repos.is_empty() && !missing {
        let empty = if status.is_some() {
            "No repositories connected"
        } else {
            "Repositories appear once the server answers"
        };
        items.push(builder.info(empty));
    }
    if status.is_none() && !view.repos.is_empty() {
        items.push(builder.info("Repositories as of the server's last answer"));
    }
    for repo in &view.repos {
        let operation = repo_activity(view, &repo.repo).map(|activity| activity.verb.as_str());
        items.push(repo_item(&mut builder, repo, status, operation, view.now));
    }
    if status.is_some() {
        items.push(connect_item(&mut builder, view));
    }
    items.push(builder.separator());
    // Always there on macOS, with or without a server: above with recent
    // work, or here, opening the latest result or saying there is none.
    if SETTINGS_WINDOW && view.activities.is_empty() {
        items.push(builder.item("Show Activity…", Action::ShowActivity));
    }
    items.push(builder.item("Refresh Now", Action::Refresh));
    // Linux opens settings.json itself; macOS has a Settings window.
    let settings = if cfg!(target_os = "linux") {
        "Edit Settings…"
    } else {
        "Settings…"
    };
    items.push(builder.item(settings, Action::Settings));
    // On macOS, Launch at Login and update checks live in the Settings
    // window, as in insomemo; the menu only says when an update is available.
    if SETTINGS_WINDOW {
        if let updates::Status::Available(tag) = &view.update {
            items.push(builder.item(
                format!("Update {tag} available — Open Releases"),
                Action::Open(updates::RELEASES_PAGE.into()),
            ));
        }
    } else {
        menu_settings(&mut builder, view, &mut items);
    }
    items.push(builder.separator());
    items.push(builder.item("Quit", Action::Quit));
    finish(builder, view, items)
}

/// A line cut to fit a menu, as apt's long package lines.
fn short_line(text: &str) -> String {
    const MAX: usize = 60;
    if text.chars().count() <= MAX {
        return text.to_owned();
    }
    let cut: String = text.chars().take(MAX - 1).collect();
    format!("{cut}…")
}

/// Where to install Runberth on a server without it.
const INSTALL_HINT: &str = if SETTINGS_WINDOW {
    "Install it in Settings > Server"
} else {
    "Install it with runberth install"
};

/// Whether this platform has a Settings window for the app's options.
const SETTINGS_WINDOW: bool = cfg!(target_os = "macos");

/// Launch at Login and update checks, in the menu where there is no
/// Settings window.
fn menu_settings(builder: &mut Builder, view: &View, items: &mut Vec<Value>) {
    if view.login >= 0 {
        let label = if view.login == 2 {
            "Launch at Login (needs approval)"
        } else {
            "Launch at Login"
        };
        let mut login = builder.item(label, Action::Login);
        login["checked"] = json!(view.login == 1);
        items.push(login);
    }
    if view.sparkle {
        items.push(builder.item("Check for Updates…", Action::CheckUpdates));
    } else {
        match &view.update {
            updates::Status::Available(tag) => items.push(builder.item(
                format!("Update {tag} available — Open Releases"),
                Action::Open(updates::RELEASES_PAGE.into()),
            )),
            updates::Status::Checking => items.push(builder.info("Checking for updates…")),
            other => {
                items.push(builder.item("Check for Updates", Action::CheckUpdates));
                if !other.label().is_empty() {
                    items.push(builder.info(other.label()));
                }
            }
        }
    }
    // On macOS, Settings > Support has it.
    items.push(builder.item("Report a Problem…", Action::Report));
}

fn finish(builder: Builder, view: &View, items: Vec<Value>) -> (Value, HashMap<u32, Action>) {
    let (icon, active) = icon(view);
    let tooltip = match icon {
        "attention" => "Runberth — job results need a working GitHub token".to_owned(),
        "offline" if view.removed => "Runberth — removed from the server".to_owned(),
        "offline" if matches!(&view.server, Some(Err(Fault::NotInstalled))) => {
            "Runberth — not installed on the server".to_owned()
        }
        "offline" if matches!(&view.server, Some(Err(Fault::Unavailable(_)))) => {
            "Runberth — server status unavailable".to_owned()
        }
        "offline" => "Runberth — server unreachable".to_owned(),
        "running" if view.activities.iter().any(Activity::running) => {
            let doing: Vec<&str> = view
                .activities
                .iter()
                .filter(|activity| activity.running())
                .map(|activity| activity.title.as_str())
                .collect();
            format!("Runberth — {}", doing.join(", "))
        }
        "running" if active == 1 => "Runberth — 1 run in progress".to_owned(),
        "running" if active > 1 => format!("Runberth — {active} runs in progress"),
        "running" => "Runberth — a job is running".to_owned(),
        "failed" => "Runberth — a recent run failed".to_owned(),
        "success" => "Runberth — the latest runs passed".to_owned(),
        _ => "Runberth — idle".to_owned(),
    };
    let menu = json!({
        "icon": icon,
        "badge": if active > 0 { active.to_string() } else { String::new() },
        "tooltip": tooltip,
        "items": items,
    });
    (menu, builder.actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::tests::run;
    use crate::server::Holder;

    fn status(lock: Vec<Holder>) -> Status {
        Status {
            format: 1,
            // The app's own version, so a version bump keeps it current.
            version: env!("CARGO_PKG_VERSION").into(),
            memory: Some(crate::server::Memory {
                total_mib: 951,
                available_mib: 615,
                swap_total_mib: 3071,
                swap_used_mib: 100,
            }),
            mode: "on-demand".into(),
            dock: Some("active".into()),
            lock: Some(lock),
            runners: None,
            host: None,
            arch: None,
            packages: None,
        }
    }

    fn view(server: Option<Result<Status, Fault>>, runs: Vec<Run>) -> View {
        View {
            server_target: None,
            server_name: Some("ubuntu@192.0.2.1".into()),
            server,
            repos: vec![RepoView {
                repo: "o/r".into(),
                runner: Some(Runner {
                    repo: "o/r".into(),
                    service: "inactive".into(),
                    ready: true,
                    waiting: true,
                    manifest_sha: None,
                }),
                runs: Ok(runs),
                jobs: HashMap::new(),
            }],
            errors: vec![],
            token_error: None,
            token_expires: None,
            login: 0,
            sparkle: false,
            update: updates::Status::Idle,
            activities: vec![],
            candidates: Some(vec!["o/r".into(), "o/new".into()]),
            removed: false,
            now: epoch("2026-11-16T13:40:00Z").unwrap(),
        }
    }

    fn labels(items: &Value) -> Vec<String> {
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["label"].as_str().unwrap_or("---").to_owned())
            .collect()
    }

    #[test]
    fn stale_menu_ids_cannot_resolve_to_new_actions() {
        let mut old = Builder::default();
        let item = old.item("Disconnect first", Action::Disconnect("o/first".into()));
        let stale = item["id"].as_u64().unwrap() as u32;
        let mut new = Builder::default();
        new.item("Disconnect second", Action::Disconnect("o/second".into()));
        assert!(!new.actions.contains_key(&stale));
        assert_eq!(old.actions[&stale], Action::Disconnect("o/first".into()));
    }

    #[test]
    fn idle_server_with_a_finished_run() {
        let (menu, actions) = build(&view(
            Some(Ok(status(vec![]))),
            vec![run(1, "completed", Some("success"))],
        ));
        assert_eq!(menu["icon"], "success");
        assert_eq!(menu["tooltip"], "Runberth — the latest runs passed");
        assert_eq!(menu["badge"], "");
        let top = labels(&menu["items"]);
        assert_eq!(
            top[0],
            format!("ubuntu@192.0.2.1 · Runberth {}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(top[1], "Memory 336 of 951 MiB · swap 100 MiB");
        assert_eq!(top[2], "On demand · idle");
        assert_eq!(top[4], "✓ r — CI passed · 5m ago");
        let repo = &menu["items"][4]["children"];
        assert_eq!(labels(repo)[0], "Runner asleep until a job arrives");
        assert_eq!(labels(repo)[2], "✓ CI · main · 5m ago");
        let open = repo[2]["id"].as_u64().unwrap() as u32;
        assert_eq!(
            actions[&open],
            Action::Open("https://github.com/o/r/actions/runs/1".into())
        );
        assert!(top.contains(&"Quit".to_owned()));
        let login = menu["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == "Launch at Login");
        if SETTINGS_WINDOW {
            // In Settings > General instead.
            assert!(login.is_none());
        } else {
            assert_eq!(login.unwrap()["checked"], false);
        }
    }

    #[test]
    fn running_jobs_show_their_runner_and_the_lock() {
        let holder = Holder {
            runner_id: "o-r".into(),
            repo: Some("o/r".into()),
            seconds: 125,
        };
        let mut view = view(
            Some(Ok(status(vec![holder]))),
            vec![run(2, "in_progress", None), run(1, "completed", Some("failure"))],
        );
        view.repos[0].jobs.insert(
            2,
            vec![Job {
                name: "check".into(),
                status: "in_progress".into(),
                conclusion: None,
                runner_name: Some("runberth-r".into()),
            }],
        );
        let (menu, _) = build(&view);
        assert_eq!(menu["icon"], "running");
        assert_eq!(menu["badge"], "1");
        assert_eq!(menu["tooltip"], "Runberth — 1 run in progress");
        let top = labels(&menu["items"]);
        assert_eq!(top[2], "On demand · busy with r");
        assert_eq!(top[4], "▶ r — CI · running 9m");
        let repo = labels(&menu["items"][4]["children"]);
        assert_eq!(repo[0], "Running on the server for 2m");
        assert_eq!(repo[2], "▶ CI · main · running 9m");
        assert_eq!(repo[3], "    check — in progress on runberth-r");
    }

    #[test]
    fn a_connected_server_without_results_is_idle() {
        let (menu, _) = build(&view(Some(Ok(status(vec![]))), vec![]));
        assert_eq!(menu["icon"], "idle");
        let cancelled = build(&view(
            Some(Ok(status(vec![]))),
            vec![run(1, "completed", Some("cancelled"))],
        ))
        .0;
        assert_eq!(cancelled["icon"], "idle");
    }

    fn find<'a>(items: &'a Value, label: &str) -> &'a Value {
        items
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["label"] == label)
            .unwrap_or_else(|| panic!("{label}"))
    }

    #[test]
    fn repositories_connect_and_disconnect_from_the_menu() {
        let (menu, actions) = build(&view(Some(Ok(status(vec![]))), vec![]));
        // Connected repositories are not offered again.
        let connect = find(&menu["items"], "Connect Repository");
        let offered = labels(&connect["children"]);
        assert_eq!(offered[0], "o/new");
        assert!(!offered.contains(&"o/r".to_owned()));
        let id = connect["children"][0]["id"].as_u64().unwrap() as u32;
        assert_eq!(actions[&id], Action::Connect("o/new".into()));
        // Disconnecting takes a second, confirming choice.
        let repo = &menu["items"][4]["children"];
        let disconnect = find(repo, "Disconnect");
        assert_eq!(labels(&disconnect["children"])[0], "Disconnect o/r");
        let id = disconnect["children"][0]["id"].as_u64().unwrap() as u32;
        assert_eq!(actions[&id], Action::Disconnect("o/r".into()));
        let id = find(repo, "Show Logs")["id"].as_u64().unwrap() as u32;
        assert_eq!(actions[&id], Action::Logs("o/r".into()));
    }

    #[test]
    fn incomplete_connection_can_be_retried_from_its_repository() {
        let mut pending = view(Some(Ok(status(vec![]))), vec![]);
        pending.repos[0].runner.as_mut().unwrap().ready = false;
        let (menu, actions) = build(&pending);
        let repo = find(&menu["items"], "r — connection incomplete");
        let retry = find(&repo["children"], "Finish Connection");
        let id = retry["id"].as_u64().unwrap() as u32;
        assert_eq!(actions[&id], Action::Connect("o/r".into()));
        assert!(labels(&repo["children"]).contains(&"Runner setup did not finish".to_owned()));
    }

    #[test]
    fn activities_show_at_the_top_and_mark_their_repositories() {
        let mut busy = view(Some(Ok(status(vec![]))), vec![]);
        let activity = |id: u64, repo: &str, verb: &str, title: &str, step: &str| Activity {
            id,
            key: format!("repo:{repo}"),
            title: title.into(),
            step: step.into(),
            started: busy.now - 42,
            finished: None,
            ok: false,
            notice: false,
            result: String::new(),
            repo: Some(repo.into()),
            verb: verb.into(),
            output: Default::default(),
            progress: None,
            target: String::new(),
            heard: None,
        };
        busy.activities = vec![
            activity(1, "o/r", "Disconnecting", "Disconnecting r", ""),
            activity(
                2,
                "o/new",
                "Connecting",
                "Connecting new",
                "Installing runner dependencies: libicu74",
            ),
        ];
        let (menu, _) = build(&busy);
        let top = labels(&menu["items"]);
        // Above everything, with the server's latest step, and on macOS one
        // way into the Activity window.
        assert_eq!(
            top[0..3],
            [
                "Disconnecting r… 0:42",
                "Connecting new… 0:42",
                "Installing runner dependencies: libicu74",
            ]
        );
        let after = if SETTINGS_WINDOW { 4 } else { 3 };
        assert_eq!(top[after], "---");
        if SETTINGS_WINDOW {
            assert_eq!(top[3], "Show Activity…");
        }
        assert_eq!(
            top.iter().filter(|label| *label == "Show Activity…").count(),
            usize::from(SETTINGS_WINDOW)
        );
        // Information reads as information, not as a command turned off.
        assert_eq!(menu["items"][0]["info"], true);
        assert_eq!(menu["icon"], "running");
        assert_eq!(menu["tooltip"], "Runberth — Disconnecting r, Connecting new");
        let repo = find(&menu["items"], "r — disconnecting…");
        assert!(!labels(&repo["children"]).contains(&"Disconnect".to_owned()));
        assert!(
            labels(&find(&menu["items"], "Connect Repository")["children"])
                .contains(&"No other private repositories".to_owned())
        );
        busy.candidates = None;
        let (menu, _) = build(&busy);
        assert_eq!(
            labels(&find(&menu["items"], "Connect Repository")["children"])[0],
            "Listing repositories needs a GitHub token"
        );
    }

    #[test]
    fn an_old_server_offers_an_update() {
        let (menu, actions) = build(&view(
            Some(Err(Fault::Unavailable(
                "The server's Runberth is too old for this app; update it".into(),
            ))),
            vec![],
        ));
        let id = find(&menu["items"], "Update Server…")["id"].as_u64().unwrap() as u32;
        assert_eq!(actions[&id], Action::UpdateServer);
        let mut old = status(vec![]);
        old.version = "0.0.1".into();
        let (menu, _) = build(&view(Some(Ok(old)), vec![]));
        find(
            &menu["items"],
            &format!("Update Server to {}…", env!("CARGO_PKG_VERSION")),
        );
        let (current, _) = build(&view(Some(Ok(status(vec![]))), vec![]));
        assert!(
            !labels(&current["items"])
                .iter()
                .any(|label| label.starts_with("Update Server"))
        );
    }

    #[test]
    fn a_token_problem_is_shown_at_the_top_with_the_attention_badge() {
        let mut broken = view(Some(Ok(status(vec![]))), vec![]);
        broken.repos[0].runs = Err(crate::github::REJECTED.into());
        broken.token_error = Some("GitHub rejected the token — replace it in Settings…".into());
        let (menu, _) = build(&broken);
        assert_eq!(menu["icon"], "attention");
        assert_eq!(
            menu["tooltip"],
            "Runberth — job results need a working GitHub token"
        );
        assert_eq!(
            labels(&menu["items"])[3],
            "GitHub rejected the token — replace it in Settings…"
        );
    }

    #[test]
    fn a_cancelled_run_never_hides_a_failure() {
        let icon = |runs: Vec<Run>| build(&view(Some(Ok(status(vec![]))), runs)).0["icon"].clone();
        let cancelled = run(3, "completed", Some("cancelled"));
        let mut cancelled_after_a_failed_job = cancelled.clone();
        cancelled_after_a_failed_job.failed_job = true;
        // A newer push cancelled the run while another job ran, after its
        // own job had failed.
        assert_eq!(icon(vec![cancelled_after_a_failed_job.clone()]), "failed");
        // A plain cancellation says nothing: the run before it decides.
        assert_eq!(
            icon(vec![cancelled.clone(), run(2, "completed", Some("failure"))]),
            "failed"
        );
        assert_eq!(
            icon(vec![cancelled.clone(), run(2, "completed", Some("success"))]),
            "success"
        );
        // A pass after the failure fixes it.
        assert_eq!(
            icon(vec![
                run(4, "completed", Some("success")),
                cancelled_after_a_failed_job.clone()
            ]),
            "success"
        );
        let (menu, _) = build(&view(
            Some(Ok(status(vec![]))),
            vec![cancelled_after_a_failed_job],
        ));
        assert_eq!(labels(&menu["items"])[4], "✗ r — CI failed · 5m ago");
    }

    #[test]
    fn a_token_is_said_to_expire_only_in_its_last_week() {
        let now = 1_000_000;
        let soon = |left: i64| token_expiry(Some(now + left), now);
        assert_eq!(soon(8 * 86_400), None);
        assert_eq!(soon(7 * 86_400).as_deref(), Some("expires in 7 days"));
        assert_eq!(soon(36 * 3600).as_deref(), Some("expires in 1 day"));
        assert_eq!(soon(5 * 3600 + 59).as_deref(), Some("expires in 5 hours"));
        assert_eq!(soon(3600).as_deref(), Some("expires in 1 hour"));
        assert_eq!(soon(30 * 60).as_deref(), Some("expires in less than an hour"));
        // Expired is GitHub's to say, as a rejected token.
        assert_eq!(soon(0), None);
        assert_eq!(token_expiry(None, now), None);

        let mut expiring = view(
            Some(Ok(status(vec![]))),
            vec![run(1, "completed", Some("success"))],
        );
        expiring.token_expires = Some(expiring.now + 3 * 86_400);
        let (menu, actions) = build(&expiring);
        // macOS links to Settings > GitHub; Linux keeps the token in the
        // Secret Service, so the line says how to store a new one there.
        if SETTINGS_WINDOW {
            let line = find(
                &menu["items"],
                "GitHub token expires in 3 days — renew it in Settings…",
            );
            assert_eq!(actions[&(line["id"].as_u64().unwrap() as u32)], Action::Settings);
        } else {
            find(
                &menu["items"],
                "GitHub token expires in 3 days — store a new one with secret-tool",
            );
        }
        // It works until then: the icon still reports the runs.
        assert_eq!(menu["icon"], "success");
        // A rejected token says so instead.
        expiring.token_error = Some("GitHub rejected the token — replace it in Settings…".into());
        let labels = labels(&build(&expiring).0["items"]);
        assert!(!labels.iter().any(|label| label.contains("expires")));
    }

    #[test]
    fn a_failed_latest_run_marks_the_icon() {
        let (menu, _) = build(&view(
            Some(Ok(status(vec![]))),
            vec![run(1, "completed", Some("failure"))],
        ));
        assert_eq!(menu["icon"], "failed");
    }

    #[test]
    fn repositories_stay_listed_without_server_actions_while_it_is_unreachable() {
        let down = view(
            Some(Err(Fault::Unreachable("192.0.2.1: Connection timed out".into()))),
            vec![run(1, "completed", Some("success"))],
        );
        let (menu, actions) = build(&down);
        // The server being down outranks what GitHub says.
        assert_eq!(menu["icon"], "offline");
        let top = labels(&menu["items"]);
        assert_eq!(top[3], "Repositories as of the server's last answer");
        assert!(!top.contains(&"Connect Repository".to_owned()));
        let repo = &menu["items"][4];
        let inside = labels(&repo["children"]);
        assert_eq!(inside[0], "Server unreachable — runner state unknown");
        assert!(inside.contains(&"Open Actions on GitHub".to_owned()));
        for disabled in ["Show Logs", "Disconnect"] {
            let item = repo["children"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["label"] == disabled)
                .unwrap();
            assert_eq!(item["enabled"], false, "{disabled}");
            assert!(item.get("children").is_none(), "{disabled}");
        }
        assert!(
            !actions
                .values()
                .any(|action| matches!(action, Action::Logs(_) | Action::Disconnect(_)))
        );
    }

    #[test]
    fn long_steps_are_cut_and_results_stay_after_the_work() {
        let mut cleaning = view(Some(Err(Fault::NotInstalled)), vec![]);
        cleaning.activities = vec![Activity {
            id: 1,
            key: "cleanup".into(),
            title: "Removing Runberth from the server".into(),
            step: format!("Removing libgstreamer-plugins-bad1.0-0:amd64 {}", "x".repeat(40)),
            started: cleaning.now - 5,
            finished: None,
            ok: false,
            notice: false,
            result: String::new(),
            repo: None,
            verb: String::new(),
            output: Default::default(),
            progress: None,
            target: String::new(),
            heard: None,
        }];
        let (menu, _) = build(&cleaning);
        // A server without Runberth still spins while work runs on it.
        assert_eq!(menu["icon"], "running");
        let step = &labels(&menu["items"])[1];
        assert!(
            step.starts_with("Removing libgstreamer") && step.ends_with('…'),
            "{step}"
        );
        cleaning.activities[0].finished = Some(cleaning.now);
        cleaning.activities[0].ok = true;
        cleaning.activities[0].result = "Removed Runberth from the server".into();
        let (menu, _) = build(&cleaning);
        assert_eq!(
            labels(&menu["items"])[0],
            "✓ Removed Runberth from the server · took 0:05"
        );
        assert_eq!(menu["icon"], "offline");
        assert_eq!(step.chars().count(), 60);
    }

    #[test]
    fn a_cleaned_up_server_says_so_instead_of_unreachable() {
        let mut removed = view(
            Some(Err(Fault::Unavailable("sudo: a password is required".into()))),
            vec![],
        );
        removed.removed = true;
        removed.repos.clear();
        let (menu, actions) = build(&removed);
        assert_eq!(
            labels(&menu["items"])[0..2],
            ["ubuntu@192.0.2.1 — Runberth removed", INSTALL_HINT]
        );
        // A hint, not an action.
        assert_eq!(menu["items"][1]["enabled"], false);
        assert!(!actions.values().any(|action| *action == Action::UpdateServer));
        assert_eq!(menu["icon"], "offline");
        assert_eq!(menu["tooltip"], "Runberth — removed from the server");
        let next = if SETTINGS_WINDOW {
            "Show Activity…"
        } else {
            "Refresh Now"
        };
        assert_eq!(labels(&menu["items"])[2..4], ["---", next]);
    }

    #[test]
    fn a_server_without_runberth_offers_to_install_it() {
        let mut fresh = view(Some(Err(Fault::NotInstalled)), vec![]);
        fresh.repos.clear();
        let (menu, _) = build(&fresh);
        assert_eq!(
            labels(&menu["items"])[0..3],
            [
                "ubuntu@192.0.2.1 — connected · Runberth not installed",
                INSTALL_HINT,
                "---"
            ]
        );
        assert_eq!(menu["tooltip"], "Runberth — not installed on the server");
    }

    #[test]
    fn a_server_whose_status_cannot_be_read_is_not_called_unreachable() {
        let (menu, _) = build(&view(
            Some(Err(Fault::Unavailable("sudo: a password is required".into()))),
            vec![],
        ));
        assert_eq!(
            labels(&menu["items"])[0..2],
            [
                "ubuntu@192.0.2.1 — Runberth status unavailable",
                "sudo: a password is required"
            ]
        );
        assert_eq!(menu["tooltip"], "Runberth — server status unavailable");
    }

    #[test]
    fn unreachable_and_unset_servers_are_explained() {
        let (menu, _) = build(&view(
            Some(Err(Fault::Unreachable("192.0.2.1: Connection timed out".into()))),
            vec![],
        ));
        assert_eq!(menu["icon"], "offline");
        let top = labels(&menu["items"]);
        assert_eq!(
            top[0..2],
            [
                "ubuntu@192.0.2.1 — unreachable",
                "192.0.2.1: Connection timed out"
            ]
        );
        let mut unset = view(None, vec![]);
        unset.server_name = None;
        unset.repos.clear();
        let (menu, _) = build(&unset);
        let top = labels(&menu["items"]);
        assert_eq!(top[0], "No server set — choose Settings…");
        assert_eq!(top[2], "Repositories appear once the server answers");
    }

    #[test]
    fn updates_follow_sparkle_or_the_release_check() {
        let mut view = view(Some(Ok(status(vec![]))), vec![]);
        view.sparkle = true;
        let (menu, actions) = build(&view);
        // macOS checks from Settings > Updates; Linux has no Settings window.
        let checks = actions.values().any(|action| *action == Action::CheckUpdates);
        assert_eq!(checks, !SETTINGS_WINDOW);
        assert!(
            !labels(&menu["items"])
                .iter()
                .any(|label| label.starts_with("Check for Updates"))
                || !SETTINGS_WINDOW
        );
        view.sparkle = false;
        view.update = updates::Status::Available("v0.3.0".into());
        let (menu, actions) = build(&view);
        assert!(labels(&menu["items"]).contains(&"Update v0.3.0 available — Open Releases".to_owned()));
        assert!(
            actions
                .values()
                .any(|action| *action == Action::Open(updates::RELEASES_PAGE.into()))
        );
    }
}
