//! The menu bar and tray app. A background thread reads the server's state
//! over SSH and the connected repositories' runs from GitHub, rebuilds the
//! tray menu, and announces finished runs. The native side (native/) owns
//! the UI loop, the tray icon, its menu, and notifications.

use crate::{
    activity, cli, config, github, install, login, menu, native, plan, report, runs, server, settings, token,
    updates,
};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_char, c_int};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use menu::{Action, RepoView, View};
use serde_json::json;

enum Wake {
    Refresh,
    SyncFinished {
        server: Box<config::Server>,
        repo: String,
        sha: String,
        /// Whether to try this manifest again on a later refresh: not after
        /// a clean failure, which would only fail and notify again.
        retry: bool,
    },
    /// The menu is opening: refresh unless the last refresh is recent.
    MenuOpened,
    CheckUpdates,
    /// Something only the menu shows changed, such as the cleanup's step:
    /// show it without asking the server or GitHub again.
    Redraw,
    Stop,
}

/// The server's Runberth version and mode, for a bug report.
static SERVER_SUMMARY: Mutex<Option<String>> = Mutex::new(None);

/// Opens GitHub's bug report form, prefilled with versions and the system.
fn report_problem() {
    let place = if cfg!(target_os = "macos") {
        report::Place::MacApp
    } else {
        report::Place::LinuxApp
    };
    let server = SERVER_SUMMARY.lock().ok().and_then(|summary| summary.clone());
    in_background(move || {
        report::open(&report::url(place, server.as_deref()));
    });
}

/// The action behind each item of the menu on screen.
static ACTIONS: Mutex<Option<MenuActions>> = Mutex::new(None);
struct MenuActions {
    server: Option<config::Server>,
    actions: HashMap<u32, Action>,
}

fn menu_config(expected: Option<&config::Server>, current: config::Config) -> Result<config::Config, String> {
    if expected.is_none() || expected != current.server() {
        return Err("Server settings changed; refresh the menu before trying again".into());
    }
    Ok(current)
}

fn perform_menu(action: Action, server: Option<config::Server>) {
    let remote = matches!(
        action,
        Action::Connect(_) | Action::Disconnect(_) | Action::Logs(_) | Action::UpdateServer
    );
    let config = if remote {
        match config::load(&config::settings_path()).and_then(|current| menu_config(server.as_ref(), current))
        {
            Ok(config) => Some(config),
            Err(error) => {
                activity::record("menu", "Server action cancelled", false, &error);
                wake(Wake::Refresh);
                return;
            }
        }
    } else {
        None
    };
    perform_on(action, config);
}

static WAKE: OnceLock<Mutex<Sender<Wake>>> = OnceLock::new();
static LOGIN: AtomicI32 = AtomicI32::new(-1);
static SPARKLE: AtomicBool = AtomicBool::new(false);
/// Whether the server in the settings has Runberth: 1 yes, 0 no, -1 not
/// known, as while it does not answer. Settings enables Install with it.
static INSTALLED: AtomicI32 = AtomicI32::new(-1);
/// The server's state as Settings' Server tab last heard it, sent again
/// only when it changes.
static SERVER_REQUEST: AtomicU64 = AtomicU64::new(0);
static SERVER_STATE: Mutex<Option<serde_json::Value>> = Mutex::new(None);
/// The exact server tested by the latest connection test.
static TESTED_SERVER: Mutex<Option<(u64, config::Server)>> = Mutex::new(None);
/// The form as last loaded or saved while Settings is open.
static SETTINGS_BASE: Mutex<Option<serde_json::Value>> = Mutex::new(None);

/// What `runberth install` or `update` does to the server, in the words its
/// activity and notification use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Install,
    Update,
}

impl Change {
    fn of(args: &[String]) -> Self {
        if args.first().map(String::as_str) == Some("update") {
            Self::Update
        } else {
            Self::Install
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Install => "Installing Runberth on the server",
            Self::Update => "Updating Runberth on the server",
        }
    }

    fn done(self) -> &'static str {
        match self {
            Self::Install => "Installed Runberth on the server",
            Self::Update => "Updated Runberth on the server",
        }
    }

    fn failed(self) -> &'static str {
        match self {
            Self::Install => "Couldn't install Runberth",
            Self::Update => "Couldn't update Runberth",
        }
    }
}
/// The server a cleanup removed Runberth from, until it answers again: its
/// failing status then means "removed", not "unreachable".
static REMOVED: Mutex<Option<config::Server>> = Mutex::new(None);
/// The cleanup plan last shown for confirmation, and the server it came
/// from: confirming removes only that plan from that server, and only if
/// the server still reports it when asked again.
static PREVIEWED: Mutex<Option<(config::Server, Vec<String>)>> = Mutex::new(None);
/// Set when the repositories to connect should be listed again.
static LIST_AGAIN: AtomicBool = AtomicBool::new(false);

/// Refreshes while runs are active are at least this frequent.
const ACTIVE_INTERVAL: Duration = Duration::from_secs(10);
const RECENT: Duration = Duration::from_secs(10);
const UPDATE_INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// How long the list of repositories to connect is kept.
const CANDIDATES_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// How often each connected repository's .github/runberth.json is compared
/// with the one the server applied.
const MANIFEST_INTERVAL: Duration = Duration::from_secs(5 * 60);

fn wake(signal: Wake) {
    if let Some(sender) = WAKE.get() {
        let _ = sender.lock().map(|sender| sender.send(signal));
    }
}

fn open(target: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(error) = Command::new(opener).arg(target).spawn() {
        eprintln!("runberth-app: cannot open {target}: {error}");
    }
}

fn open_settings_file() {
    let path = config::settings_path();
    if let Err(error) = config::load(&path) {
        eprintln!("runberth-app: {error}");
    }
    if cfg!(target_os = "macos") {
        // -t opens the default text editor rather than the app for .json.
        let _ = Command::new("open").arg("-t").arg(&path).spawn();
    } else {
        open(&path.display().to_string());
    }
}

fn perform(action: Action) {
    perform_on(action, None);
}

fn perform_on(action: Action, config: Option<config::Config>) {
    match action {
        Action::Open(url) => open(&url),
        Action::Refresh => wake(Wake::Refresh),
        Action::Settings => show_settings(),
        Action::Login => {
            LOGIN.store(login::toggle(), Ordering::Relaxed);
            wake(Wake::Refresh);
        }
        Action::CheckUpdates if SPARKLE.load(Ordering::Relaxed) => unsafe { native::native_check_updates() },
        Action::CheckUpdates => wake(Wake::CheckUpdates),
        Action::Connect(repo) => start_operation("connect", repo, config),
        Action::Logs(repo) => show_logs(repo, config),
        Action::UpdateServer => in_background(move || {
            install_in_app(&["update".to_owned()], config.and_then(|c| c.server().cloned()))
        }),
        Action::Report => report_problem(),
        Action::ShowOutput(id) => show_output(id),
        Action::ShowActivity => native::show_activity(0),
        Action::Disconnect(repo) => start_operation("disconnect", repo, config),
        // Quitting mid-install or mid-cleanup could leave the server half
        // done, so macOS asks first; Linux has no dialog to ask with.
        Action::Quit if cfg!(target_os = "macos") && activity::any_running() => {
            let running: Vec<String> = activity::current()
                .iter()
                .filter(|activity| activity.running())
                .map(|activity| activity.title.clone())
                .collect();
            native::confirm_quit(&running.join("\n"));
        }
        Action::Quit => quit(),
    }
}

fn quit() {
    wake(Wake::Stop);
    unsafe { native::native_stop() }
}

/// # Safety
/// Strings are non-null, NUL-terminated, and valid for this call, which the
/// native side makes on its UI thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn runberth_app_event(kind: *const c_char, value: *const c_char) {
    let string = |pointer| unsafe { CStr::from_ptr(pointer).to_string_lossy().into_owned() };
    let (kind, value) = (string(kind), string(value));
    match kind.as_str() {
        "ready" => {
            activity::on_change(activities_changed);
            report_unfinished();
            LOGIN.store(login::state(), Ordering::Relaxed);
            SPARKLE.store(unsafe { native::native_has_updater() } != 0, Ordering::Relaxed);
            if let Ok(config) = config::load(&config::settings_path()) {
                set_update_checks(config.check_updates);
            }
            let (sender, receiver) = mpsc::channel();
            if WAKE.set(Mutex::new(sender)).is_ok() {
                std::thread::spawn(move || poll(receiver));
            }
            // `runberth-app --settings` starts with the Settings window open.
            if std::env::args().any(|argument| argument == "--settings") {
                show_settings();
            }
        }
        "click" => {
            let action = value.parse().ok().and_then(|id: u32| {
                let actions = ACTIONS.lock().ok()?;
                let actions = actions.as_ref()?;
                Some((actions.actions.get(&id)?.clone(), actions.server.clone()))
            });
            if let Some((action, server)) = action {
                perform_menu(action, server);
            }
        }
        "menu-opened" => wake(Wake::MenuOpened),
        "quit" => perform(Action::Quit),
        // Confirmed despite running work, or asked by the system, as at
        // logout, which nothing should hold up.
        "quit-now" => quit(),
        "open-settings" => show_settings(),
        "settings-change" => change_settings(&value),
        "settings-closed" => {
            if let Ok(mut base) = SETTINGS_BASE.lock() {
                *base = None;
            }
        }
        "settings-test" => test_connection(),
        "token-save" => in_background(move || {
            let result = token::store(&value);
            token_status(result.map(|()| "Token stored"))
        }),
        "token-remove" => in_background(|| token_status(token::remove().map(|()| "Token removed"))),
        "token-check" => in_background(|| native::settings_status(&token_check().to_string())),
        "report" => report_problem(),
        // Work the native side did itself, such as installing the command
        // line tool: {"key", "title", "ok", "result"}.
        "activity-record" => {
            if let Ok(done) = serde_json::from_str::<serde_json::Value>(&value) {
                activity::record(
                    done["key"].as_str().unwrap_or("native"),
                    done["title"].as_str().unwrap_or_default(),
                    done["ok"].as_bool().unwrap_or(false),
                    done["result"].as_str().unwrap_or_default(),
                );
            }
        }
        // Settings' Update Server…, as the menu's.
        "update-server" => {
            let target = settings_target(&value);
            in_background(move || match target {
                Ok(target) => install_in_app(&["update".to_owned()], Some(target)),
                Err(error) => activity::record("install-cancelled", "Server update cancelled", false, &error),
            });
        }
        "install-server" => match install_arguments(&value) {
            Ok(args) => {
                let target = serde_json::from_str::<serde_json::Value>(&value)
                    .map_err(|_| "Unexpected install options".to_owned())
                    .and_then(|choice| settings_target(choice["connection"].as_str().unwrap_or_default()));
                in_background(move || match target {
                    Ok(target) => install_in_app(&args, Some(target)),
                    Err(error) => {
                        activity::record("install-cancelled", "Server install cancelled", false, &error)
                    }
                });
            }
            Err(error) => native::settings_status(
                &json!({"install": error, "install_ok": false, "install_done": true}).to_string(),
            ),
        },
        "cleanup-preview" => {
            // Only reads, so not a change to the server; its own key.
            let Some(activity) = activity::begin("cleanup-plan", "Reading the cleanup plan") else {
                return;
            };
            in_background(move || match read_plan() {
                // The plan leads to a question, not a result.
                Ok((config, plan)) => {
                    activity.dismiss();
                    let server = config.server().expect("validated server");
                    show_plan(server, &plan, false);
                    activity::clear_uncertain("cleanup", &server.identity());
                }
                Err(error) => {
                    // Said where the button was clicked, not only in the
                    // menu: an older server needs updating first.
                    native::settings_status(&json!({"cleanup_error": error}).to_string());
                    activity.finish(false, &format!("Couldn't read the cleanup plan: {error}"));
                }
            });
        }
        "cleanup-execute" => {
            let Some(activity) = activity::begin("cleanup", "Removing Runberth from the server") else {
                return;
            };
            in_background(move || {
                // Asked again just before: what was confirmed must still be
                // what the server would remove, from the same server.
                let confirmed = PREVIEWED.lock().ok().and_then(|mut previewed| previewed.take());
                match (read_plan(), confirmed) {
                    (Ok((config, plan)), Some((was, resources)))
                        if cleanup_matches(&config, &plan, &was, &resources) =>
                    {
                        match activity.set_target(config.server().expect("validated server")) {
                            Ok(()) => cleanup_server(activity, &config, &plan),
                            Err(error) => activity.finish(false, &error),
                        }
                    }
                    (Ok((config, plan)), _) => {
                        activity.dismiss();
                        show_plan(config.server().expect("validated server"), &plan, true);
                    }
                    (Err(error), _) => {
                        activity.finish(false, &format!("Couldn't check the cleanup plan again: {error}"));
                    }
                }
            });
        }
        "settings-file" => open_settings_file(),
        "login-toggle" => {
            LOGIN.store(login::toggle(), Ordering::Relaxed);
            native::settings_status(&json!({"login": LOGIN.load(Ordering::Relaxed)}).to_string());
            wake(Wake::Refresh);
        }
        "check-updates" => perform(Action::CheckUpdates),
        _ => {}
    }
}

/// What a notification about the app's own work says, which the settings'
/// `notifications` choice decides on, as it does for runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum News {
    /// Work you started has begun.
    Started,
    /// Work ended well.
    Done,
    /// Something went wrong.
    Problem,
}

impl News {
    fn ended(ok: bool) -> Self {
        if ok { Self::Done } else { Self::Problem }
    }

    /// All announces everything; Failures and fixes only what went wrong;
    /// Off nothing, as the menu and the Activity window say it all.
    fn wanted(self, choice: config::Notifications) -> bool {
        match choice {
            config::Notifications::All => true,
            config::Notifications::Failures => self == Self::Problem,
            config::Notifications::Off => false,
        }
    }
}

/// Notifies about the app's own work, as the settings allow.
fn announce(news: News, title: &str, body: &str, url: &str) {
    let choice = config::load(&config::settings_path())
        .map(|config| config.notifications)
        .unwrap_or_default();
    if news.wanted(choice) {
        native::notify(title, body, url);
    }
}

/// Shows the activities' change: the menu redraws, and the native side
/// gets them for the Activity window and Settings' buttons.
fn activities_changed() {
    wake(Wake::Redraw);
    activities_to_settings();
}

/// The activities for the Activity window, worded and timed here as in
/// the menu, the newest last.
fn activities_to_settings() {
    native::settings_status(&json!({"activities": activity_lines()}).to_string());
}

/// The output lines an Activity window card shows; Show Output in the
/// text editor has them all.
const TAIL: usize = 300;

fn activity_lines() -> Vec<serde_json::Value> {
    let now = runs::now();
    let current = config::load(&config::settings_path())
        .ok()
        .and_then(|c| c.server().cloned());
    let tested = TESTED_SERVER.lock().ok().and_then(|tested| tested.clone());
    activity::current()
        .iter()
        .map(|activity| {
            json!({
                "id": activity.id,
                "test_current": test_matches(activity.id, tested.as_ref(), current.as_ref()),
                "key": activity.key,
                "running": activity.running(),
                "ok": activity.ok,
                "notice": activity.notice,
                "line": activity.line(now),
                "output": activity.has_output(),
                "progress": activity.progress.map(|(number, total)| [number, total]),
                // For the Activity window's cards.
                "title": activity.title,
                "step": activity.step,
                "result": activity.result,
                // Seconds since the epoch: the window ticks its own clock.
                "started": activity.started,
                "finished": activity.finished,
                "target": activity.target,
                "heard": activity.heard,
                // Its latest output, which the card's details show.
                "tail": activity
                    .output
                    .range(activity.output.len().saturating_sub(TAIL)..)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
            })
        })
        .collect()
}

/// Connects or disconnects a repository in the background, as `runberth
/// connect` and `disconnect` do, as an activity with the server's steps.
fn start_operation(command: &'static str, repo: String, config: Option<config::Config>) {
    let name = runs::short(&repo).to_owned();
    let (verb, title) = if command == "connect" {
        ("Connecting", format!("Connecting {name}"))
    } else {
        ("Disconnecting", format!("Disconnecting {name}"))
    };
    let config = match config.map_or_else(|| config::load(&config::settings_path()), Ok) {
        Ok(config) => config,
        Err(error) => {
            activity::record("config", &title, false, &error);
            return;
        }
    };
    let Some(activity) = activity::begin_for(&format!("repo:{repo}"), &title, Some(&repo), verb) else {
        return;
    };
    if let Some(server) = config.server() {
        if let Err(error) = activity.set_target(server) {
            return activity.finish(false, &error);
        }
    }
    // You started it, and it takes a minute or more: say so.
    let body = if command == "connect" {
        "This takes a minute or so; the menu shows each step"
    } else {
        "Removing its runner from the server and GitHub; the menu shows each step"
    };
    announce(News::Started, &title, body, &format!("https://github.com/{repo}"));
    in_background(move || {
        let result = run_operation(&config, command, &repo, &activity);
        let uncertain = result.as_ref().err().is_some_and(|(_, _, uncertain)| *uncertain);
        let (ok, result_line, body) = match (&result, command) {
            (Ok(()), "connect") => (
                true,
                format!("Connected {name}"),
                "Its runner waits for jobs on the server".to_owned(),
            ),
            (Ok(()), _) => (
                true,
                format!("Disconnected {name}"),
                "Its runner is removed from the server and GitHub".to_owned(),
            ),
            (Err((error, _, _)), "connect") => (false, format!("Couldn't connect {name}"), error.clone()),
            (Err((error, _, _)), _) => (false, format!("Couldn't disconnect {name}"), error.clone()),
        };
        // A missing opt-in file opens GitHub's page to create it.
        let page = match &result {
            Err((_, Some(page), _)) => page.clone(),
            _ => format!("https://github.com/{repo}/settings/actions/runners"),
        };
        announce(News::ended(ok), &result_line, &body, &page);
        let shown = if ok {
            result_line
        } else {
            format!("{result_line}: {body}")
        };
        if uncertain {
            if let Some(server) = config.server() {
                activity::mark_uncertain(
                    &format!("repo:{command}:{repo}"),
                    &server.identity(),
                    &server.label(),
                );
            }
            activity.finish_unverified(&shown);
        } else {
            activity.finish(ok, &shown);
        }
        LIST_AGAIN.store(true, Ordering::Relaxed);
        wake(Wake::Refresh);
    });
}

/// Whether a repository's manifest changed since the server applied it, and
/// no sync is already in flight for this version.
fn needs_sync(applied: &str, current: &str, tried: Option<&String>) -> bool {
    applied != current && tried.is_none_or(|tried| tried != current)
}

/// Applies a repository's changed manifest on the server, then says what
/// changed: the server's "Installed for…", "Removed…", and "Kept…" lines.
fn start_sync(repo: String, sha: String, config: config::Config) -> bool {
    let name = runs::short(&repo).to_owned();
    let Some(activity) = activity::begin_for(
        &format!("repo:{repo}"),
        &format!("Syncing {name}"),
        Some(&repo),
        "Syncing",
    ) else {
        return false;
    };
    if let Some(server) = config.server() {
        if let Err(error) = activity.set_target(server) {
            activity.finish(false, &error);
            return false;
        }
    }
    in_background(move || {
        let mut output = String::new();
        let result = stream_with_config(&config, &["sync", &repo], true, |line| {
            activity.step(line);
            output.push_str(line);
            output.push('\n');
        });
        // A sync can run again: it applies the manifest as it is. Only a
        // lost connection leaves its outcome unknown; a clean failure, as a
        // package that does not exist, is a result to fix in the manifest.
        let uncertain = result.as_ref().err().is_some_and(|error| error.uncertain);
        // A busy job lock is a reason to try later; other failures wait
        // for the manifest to change.
        let retry = match &result {
            Ok(()) => false,
            Err(error) => error.uncertain || error.message.contains("job lock is still held"),
        };
        let (ok, title, body) = match result {
            Ok(()) => (true, format!("Synced {name}"), sync_summary(&output)),
            Err(error) => (false, format!("Couldn't sync {name}"), error.message),
        };
        announce(
            News::ended(ok),
            &title,
            &body,
            &format!("https://github.com/{repo}/blob/HEAD/.github/runberth.json"),
        );
        let first = body.lines().next().unwrap_or_default();
        if uncertain {
            if let Some(server) = config.server() {
                activity::mark_uncertain(&format!("repo:sync:{repo}"), &server.identity(), &server.label());
            }
            activity.finish_unverified(&format!("{title}: {first}"));
        } else {
            activity.finish(ok, &format!("{title}: {first}"));
        }
        if let Some(server) = config.server() {
            wake(Wake::SyncFinished {
                server: Box::new(server.clone()),
                repo,
                sha,
                retry,
            });
        }
    });
    true
}

fn finish_sync_attempt(synced: &mut HashMap<String, String>, repo: &str, sha: &str) {
    if synced.get(repo).is_some_and(|recorded| recorded == sha) {
        synced.remove(repo);
    }
}

/// The lines of `runberth sync` that say what changed.
fn sync_summary(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| {
            ["Installed for ", "Removed, ", "Kept ", "Packages for "]
                .iter()
                .any(|start| line.starts_with(start))
        })
        .collect();
    if lines.is_empty() {
        "Its packages are up to date".to_owned()
    } else {
        lines.join("\n")
    }
}

/// Runs the operation; on failure, the reason and the page that helps.
fn run_operation(
    config: &config::Config,
    command: &str,
    repo: &str,
    activity: &activity::Handle,
) -> Result<(), (String, Option<String>, bool)> {
    if command == "connect" {
        let token = token::read(config).map_err(|error| (error, None, false))?;
        github::GitHub::new(token)
            .check_manifest(repo)
            .map_err(|missing| (missing.message, Some(missing.page), false))?;
    }
    // Each line the server prints is the operation's latest step.
    let mut mutating = false;
    stream_with_config(config, &[command, repo], true, |line| {
        let threshold = if command == "connect" { 2 } else { 1 };
        mutating |= activity::numbered(line).is_some_and(|(number, _, _)| number >= threshold);
        activity.step(line);
    })
    .map_err(|error| (error.message, None, error.uncertain || mutating))
}

/// Passes each non-empty line of `output` to `line`, as it arrives. A
/// carriage return ends a line too: apt and dpkg redraw their progress,
/// "(Reading database ... 45%", with one, and as one line those updates
/// would fill a status line many lines tall.
fn each_line(output: impl std::io::Read, mut line: impl FnMut(&str)) {
    use std::io::Read;
    let mut current = Vec::new();
    let mut emit = |current: &mut Vec<u8>| {
        let text = String::from_utf8_lossy(current);
        let text = text.trim();
        if !text.is_empty() {
            line(text);
        }
        current.clear();
    };
    for byte in std::io::BufReader::new(output).bytes().map_while(Result::ok) {
        if byte == b'\n' || byte == b'\r' {
            emit(&mut current);
        } else {
            current.push(byte);
        }
    }
    emit(&mut current);
}

struct StreamFailure {
    message: String,
    /// SSH or the local stream ended without proving the remote command ended.
    uncertain: bool,
}

fn stream_with_config(
    config: &config::Config,
    remote: &[&str],
    token: bool,
    mut line: impl FnMut(&str),
) -> Result<(), StreamFailure> {
    let before = |message| StreamFailure {
        message,
        uncertain: false,
    };
    let server = config.server().ok_or_else(|| before("No server set".into()))?;
    let token = if token {
        Some(token::read(config).map_err(before)?)
    } else {
        None
    };
    let mut child = server::command(server, remote, false)
        .map_err(before)?
        .stdin(if token.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| before(format!("Cannot run ssh: {error}")))?;
    if let (Some(token), Some(mut input)) = (token, child.stdin.take()) {
        input
            .write_all(format!("{token}\n").as_bytes())
            .map_err(|error| StreamFailure {
                message: format!("Cannot pass the token: {error}"),
                uncertain: true,
            })?;
    }
    // Read stderr alongside, so a chatty one cannot fill its pipe and stall
    // the server while stdout is read.
    let mut stderr = child.stderr.take().expect("piped stderr");
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stderr, &mut text);
        text
    });
    let stdout = child.stdout.take().expect("piped stdout");
    each_line(stdout, |text| line(text));
    let status = child.wait().map_err(|error| StreamFailure {
        message: error.to_string(),
        uncertain: true,
    })?;
    let errors = errors.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        Err(StreamFailure {
            message: server::failure(server.host.trim(), remote[0], status.code(), &errors),
            uncertain: status.code().is_none_or(|code| code == 255),
        })
    }
}

/// Runs `runberth REMOTE...` on the server in the settings and returns its
/// output. With `token`, the app's GitHub token is passed on stdin.
fn run_with_config(config: &config::Config, remote: &[&str], token: bool) -> Result<Vec<u8>, String> {
    let server = config.server().ok_or("No server set")?;
    let token = if token { Some(token::read(config)?) } else { None };
    let mut child = server::command(server, remote, false)?
        .stdin(if token.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Cannot run ssh: {error}"))?;
    if let (Some(token), Some(mut input)) = (token, child.stdin.take()) {
        input
            .write_all(format!("{token}\n").as_bytes())
            .map_err(|error| format!("Cannot pass the token: {error}"))?;
    }
    let output = child.wait_with_output().map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(server::failure(
            server.host.trim(),
            remote[0],
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        ))
    }
}

/// The lines Show Logs fetches; `runberth logs OWNER/REPO --follow` streams.
const LOG_LINES: &str = "300";

/// Saves a repository's latest lock notes and runner journal to a file in the
/// cache folder and opens it in the text editor.
fn show_logs(repo: String, config: Option<config::Config>) {
    in_background(move || {
        let path = config::cache_dir()
            .join("logs")
            .join(format!("{}.log", repo.replace('/', "-")));
        let saved = config
            .map_or_else(|| config::load(&config::settings_path()), Ok)
            .and_then(|config| run_with_config(&config, &["logs", &repo, "--lines", LOG_LINES], false))
            .and_then(|output| {
                std::fs::create_dir_all(path.parent().expect("a logs folder"))
                    .and_then(|()| std::fs::write(&path, output))
                    .map_err(|error| format!("Cannot save the logs: {error}"))
            });
        match saved {
            Ok(()) if cfg!(target_os = "macos") => {
                // -t opens the text editor rather than the app for .log files.
                let _ = Command::new("open").arg("-t").arg(&path).spawn();
            }
            Ok(()) => open(&path.display().to_string()),
            Err(error) => announce(
                News::Problem,
                &format!("Cannot read logs for {}", runs::short(&repo)),
                &error,
                "",
            ),
        }
    });
}

/// Opens an activity's whole output in the text editor, as Show Logs does a
/// runner's: everything the work printed, not only the line shown.
fn show_output(id: u64) {
    let Some(activity) = activity::find(id) else {
        return;
    };
    let now = runs::now();
    let started = format!("{} ago", runs::span(now - activity.started));
    let path = config::cache_dir()
        .join("output")
        .join(format!("{}.log", activity.key.replace([':', '/'], "-")));
    let saved = std::fs::create_dir_all(path.parent().expect("an output folder"))
        .and_then(|()| std::fs::write(&path, activity.report(now, &started)));
    match saved {
        Ok(()) if cfg!(target_os = "macos") => {
            // -t opens the text editor rather than the app for .log files.
            let _ = Command::new("open").arg("-t").arg(&path).spawn();
        }
        Ok(()) => open(&path.display().to_string()),
        Err(error) => announce(News::Problem, "Cannot show the output", &error.to_string(), ""),
    }
}

/// Opens the Settings window with the settings file's current values.
fn show_settings() {
    // Linux keeps to the settings file, so the app needs no GUI toolkit.
    if cfg!(target_os = "linux") {
        open_settings_file();
        return;
    }
    let path = config::settings_path();
    let (config, error) = match config::load(&path) {
        Ok(config) => (config, String::new()),
        Err(error) => (config::Config::parse("{}").expect("empty settings parse"), error),
    };
    let fields = settings::fields(&config);
    if let Ok(mut base) = SETTINGS_BASE.lock() {
        if base.is_none() {
            *base = Some(fields.clone());
        }
    }
    let window = json!({
        "fields": fields,
        "login": LOGIN.load(Ordering::Relaxed),
        "sparkle": SPARKLE.load(Ordering::Relaxed),
        "version": env!("CARGO_PKG_VERSION"),
        "path": path.display().to_string(),
        "error": error,
        "installed": INSTALLED.load(Ordering::Relaxed),
        "server_state": SERVER_STATE.lock().ok().and_then(|state| state.clone()),
        "activities": activity_lines(),
    });
    // Native Settings requests token-check asynchronously after showing the window.
    native::show_settings(&window.to_string());
}

/// Removes Runberth from the server, as an activity with its steps: each line
/// the server prints names one, or apt's package.
/// A change to the server the app did not see end, as when it quit or
/// crashed partway: reported until verified, and never started again on its own.
fn report_unfinished() {
    let unfinished = match activity::take_unfinished() {
        Ok(Some(unfinished)) => unfinished,
        Ok(None) => return,
        Err(error) => {
            activity::mark_uncertain("unknown", "", "the server");
            activity::forget_unfinished_once_held();
            activity::record("interrupted", "Interrupted server change", false, &error);
            return;
        }
    };
    let target = if unfinished.target.is_empty() {
        "the server".to_owned()
    } else {
        unfinished.target.clone()
    };
    let kind = unfinished_kind(&unfinished);
    let identity = if unfinished.target_identity.is_empty() {
        config::load(&config::settings_path())
            .ok()
            .and_then(|config| {
                config
                    .server()
                    .filter(|server| server.label() == target)
                    .map(config::Server::identity)
            })
            .unwrap_or_default()
    } else {
        unfinished.target_identity.clone()
    };
    activity::mark_uncertain(&kind, &identity, &target);
    // Reported once: from now on the saved hold says it, not the journal,
    // which would announce the same interruption at every launch.
    activity::forget_unfinished_once_held();
    let result = format!(
        "{} was interrupted: Runberth quit before it ended. Check {target}'s state before trying again",
        unfinished.title
    );
    announce(
        News::Problem,
        &format!("{} was interrupted", unfinished.title),
        "Check the server's state before trying again",
        "",
    );
    activity::record("interrupted", &unfinished.title, false, &result);
}

fn unfinished_kind(unfinished: &activity::Unfinished) -> String {
    if unfinished.key == "cleanup" || unfinished.title.starts_with("Removing Runberth") {
        "cleanup".to_owned()
    } else if let Some(repo) = unfinished.key.strip_prefix("repo:") {
        let verb = match unfinished.verb.as_str() {
            "Connecting" => "connect",
            "Disconnecting" => "disconnect",
            "Syncing" => "sync",
            _ if unfinished.title.starts_with("Connecting ") => "connect",
            _ if unfinished.title.starts_with("Disconnecting ") => "disconnect",
            _ if unfinished.title.starts_with("Syncing ") => "sync",
            _ => "unknown",
        };
        format!("repo:{verb}:{repo}")
    } else {
        "install".to_owned()
    }
}

/// What Settings' Server tab says about the server: {"state": "installed",
/// "version"}, "absent", "unavailable" or "unreachable" with a "detail",
/// or "none" without a server set.
fn server_state(result: Option<&Result<server::Status, server::Fault>>) -> serde_json::Value {
    match result {
        None => json!({"state": "none"}),
        // "outdated" when older than this app: only then is there anything
        // for Update Server… to do.
        Some(Ok(status)) => json!({
            "state": "installed",
            "version": status.version,
            "outdated": updates::server_is_older(&status.version),
        }),
        Some(Err(server::Fault::NotInstalled)) => json!({"state": "absent"}),
        Some(Err(server::Fault::Unavailable(detail))) => json!({"state": "unavailable", "detail": detail}),
        Some(Err(server::Fault::Unreachable(detail))) => json!({"state": "unreachable", "detail": detail}),
    }
}

/// Every displayed result carries the exact connection it checked.
fn bound_server_state(
    server: Option<&config::Server>,
    result: Option<&Result<server::Status, server::Fault>>,
) -> serde_json::Value {
    let mut state = server_state(result);
    state["connection"] = serde_json::to_value(server).expect("Server serializes");
    state
}

fn request_is_current(request: u64, latest: u64) -> bool {
    request == latest
}

fn begin_server_request() -> u64 {
    SERVER_REQUEST.fetch_add(1, Ordering::SeqCst) + 1
}

fn publish_server_state(
    request: u64,
    server: Option<&config::Server>,
    result: Option<&Result<server::Status, server::Fault>>,
) {
    let state = bound_server_state(server, result);
    if let Ok(mut last) = SERVER_STATE.lock() {
        if !request_is_current(request, SERVER_REQUEST.load(Ordering::SeqCst)) {
            return;
        }
        *last = Some(state.clone());
        // Queue under the same lock so concurrent publishers cannot reorder
        // the native updates after checking their sequence.
        native::settings_status(&json!({"server_state": state}).to_string());
    }
}

/// The server's cleanup plan, read without changing anything, and the
/// server it came from.
fn read_plan() -> Result<(config::Config, String), String> {
    let config = config::load(&config::settings_path())?;
    config.server().ok_or("Enter the server's host first")?;
    let plan = run_with_config(&config, &["cleanup"], false)?;
    let plan = String::from_utf8_lossy(&plan).trim_end().to_owned();
    cleanup_fingerprint(&plan)?;
    Ok((config, plan))
}

/// The plan's fingerprint, which the server checks again as it removes:
/// None from servers released before it, where the app's own check, reading
/// the plan again just before removing, binds the cleanup to what was
/// reviewed instead.
fn cleanup_fingerprint(plan: &str) -> Result<Option<&str>, String> {
    let Some(fingerprint) = plan
        .lines()
        .find_map(|line| line.strip_prefix("Plan fingerprint: "))
    else {
        return Ok(None);
    };
    if fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("The server returned an invalid cleanup plan fingerprint".into());
    }
    Ok(Some(fingerprint))
}

fn cleanup_matches(
    config: &config::Config,
    plan: &str,
    server: &config::Server,
    resources: &[String],
) -> bool {
    config.server() == Some(server) && plan::resources(plan) == resources
}

/// Asks to confirm a cleanup plan, grouped, with the server's own text;
/// `changed` when it differs from the one confirmed before.
fn show_plan(server: &config::Server, plan: &str, changed: bool) {
    if let Ok(mut previewed) = PREVIEWED.lock() {
        *previewed = Some((
            server.clone(),
            plan::resources(plan).into_iter().map(str::to_owned).collect(),
        ));
    }
    native::settings_status(
        &json!({
            "cleanup_plan": plan,
            "cleanup_groups": plan::groups(plan),
            "cleanup_target": server.label(),
            "cleanup_changed": changed,
        })
        .to_string(),
    );
}

fn cleanup_server(activity: activity::Handle, config: &config::Config, plan: &str) {
    let fingerprint = match cleanup_fingerprint(plan) {
        Ok(fingerprint) => fingerprint,
        Err(error) => return activity.finish(false, &error),
    };
    let mut started = false;
    let mut command = vec!["cleanup", "--execute", "--github-token-stdin"];
    if let Some(fingerprint) = fingerprint {
        command.extend(["--expected-plan", fingerprint]);
    }
    let result = stream_with_config(config, &command, true, |line| {
        started |= activity::numbered(line).is_some();
        activity.step(line);
    });
    // Refused before its first step, as for a changed plan or a held job
    // lock, it removed nothing: a plain failure. A lost connection, or a
    // failure partway, needs checking.
    let uncertain = result
        .as_ref()
        .err()
        .is_some_and(|error| error.uncertain || started);
    let result = result.map_err(|error| error.message);
    if result.is_ok() {
        let server = config.server().cloned();
        if let Ok(mut removed) = REMOVED.lock() {
            *removed = server;
        }
    } else if uncertain {
        if let Some(server) = config.server() {
            activity::mark_uncertain("cleanup", &server.identity(), &server.label());
        }
    }
    let (ok, title, body) = match result {
        Ok(()) => (true, "Removed Runberth from the server".to_owned(), String::new()),
        Err(error) if uncertain => (
            false,
            "Cleanup outcome needs checking".to_owned(),
            format!("{error}. Test Connection and review a fresh cleanup plan before trying again"),
        ),
        Err(error) => (false, "Couldn't remove Runberth".to_owned(), error),
    };
    announce(News::ended(ok), &title, &body, "");
    activity.finish(ok, &if ok { title } else { format!("{title}: {body}") });
    wake(Wake::Refresh);
}

/// Runs `runberth install` without a terminal, as an activity with its
/// steps. When sudo on the server asks for a password, which needs a
/// terminal, it hands the install to Terminal and observes its exit status.
fn install_in_app(args: &[String], target: Option<config::Server>) {
    let change = Change::of(args);
    // One key for both: an install and an update never run at once.
    let Some(activity) = activity::begin("install", change.title()) else {
        return;
    };
    let target = target.map_or_else(
        || {
            config::load(&config::settings_path())
                .and_then(|config| config.server().cloned().ok_or("No server set".to_owned()))
        },
        Ok,
    );
    let target = match target {
        Ok(target) => target,
        Err(error) => return finish_install(activity, change, Err(error), None, false),
    };
    if let Err(error) = activity.set_target(&target) {
        return activity.finish(false, &error);
    }
    let pinned = match serde_json::to_string(&target) {
        Ok(pinned) => pinned,
        Err(error) => return finish_install(activity, change, Err(error.to_string()), None, false),
    };
    let result = run_self_streaming(args, &pinned, |line| activity.step(line));
    match result {
        Err(output)
            if needs_password(&output)
                && output.contains("[5/7] Installing Runberth")
                && !output.contains("[6/7]") =>
        {
            activity.step("sudo asks for the server's password: continue in Terminal");
            let result = crate::terminal::run(args, &pinned);
            // Out of sight in Terminal: it may have changed the server.
            finish_install(activity, change, result, Some(&target), true);
        }
        result => {
            // Steps 1 to 4 check the server and copy files to a staging
            // folder; step 5, install-host, is the first to change it.
            let touched = result
                .as_ref()
                .err()
                .is_none_or(|output| output.contains("[5/7]"));
            finish_install(
                activity,
                change,
                result.map_err(|output| last_line(&output)),
                Some(&target),
                touched,
            );
        }
    }
    wake(Wake::Refresh);
}

fn finish_install(
    activity: activity::Handle,
    change: Change,
    result: Result<(), String>,
    target: Option<&config::Server>,
    touched: bool,
) {
    // Failed before changing the server: a plain failure, nothing to verify.
    if let (Err(error), false) = (&result, touched) {
        let (title, body) = (change.failed().to_owned(), error.clone());
        announce(News::Problem, &title, &body, "");
        return activity.finish(false, &format!("{title}: {body}"));
    }
    let result = result.and_then(|()| {
        let target = target.ok_or("The server target was not captured".to_owned())?;
        match server::check(target) {
            Ok(status) if status.version == env!("CARGO_PKG_VERSION") => Ok(()),
            Ok(status) => Err(format!(
                "The command ended, but {} reports Runberth {}; expected {}. Check the server before trying again",
                target.label(), status.version, env!("CARGO_PKG_VERSION")
            )),
            Err(error) => Err(format!(
                "The command ended, but its result on {} could not be verified: {error:?}. Check the server before trying again",
                target.label()
            )),
        }
    });
    if let Some(target) = target {
        if result.is_ok() {
            activity::clear_uncertain("install", &target.identity());
        } else {
            activity::mark_uncertain("install", &target.identity(), &target.label());
        }
    }
    let (ok, title, body) = match result {
        Ok(()) => (true, change.done().to_owned(), String::new()),
        Err(error) if target.is_some() => (
            false,
            "Server change needs verification".to_owned(),
            format!("{error}. Test Connection before trying again"),
        ),
        Err(error) => (false, change.failed().to_owned(), error),
    };
    announce(News::ended(ok), &title, &body, "");
    activity.finish(ok, &if ok { title } else { format!("{title}: {body}") });
}

/// Whether sudo on the server refused because it needs a password, which
/// it can only ask for in a terminal.
fn needs_password(output: &str) -> bool {
    output.contains("a terminal is required") || output.contains("a password is required")
}

/// The last line that says something, for a short failure message.
fn last_line(output: &str) -> String {
    output
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map_or_else(
            || "The install failed".to_owned(),
            |line| line.trim_start_matches("runberth: ").to_owned(),
        )
}

/// Runs this app's own `runberth ARGS...` with no terminal, passing each
/// line of its output and errors to `line`; the whole output on failure.
fn run_self_streaming(args: &[String], target: &str, mut line: impl FnMut(&str)) -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    // One stream, in order: errors are steps' last words.
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"exec "$0" "$@" 2>&1"#)
        .arg(&executable)
        .args(args)
        .env(install::TARGET_ENV, target)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Cannot run the install: {error}"))?;
    let mut output = String::new();
    let stdout = child.stdout.take().expect("piped stdout");
    each_line(stdout, |text| {
        line(text);
        output.push_str(text);
        output.push('\n');
    });
    let status = child.wait().map_err(|error| error.to_string())?;
    if status.success() { Ok(()) } else { Err(output) }
}

/// The `runberth install` arguments for the Settings sheet's choices:
/// {"swap": 0|2|3|4, "on_demand": bool, "packages": "gcc git"}, checked as
/// the command checks its own options.
fn install_arguments(choice: &str) -> Result<Vec<String>, String> {
    let choice: serde_json::Value =
        serde_json::from_str(choice).map_err(|_| "Unexpected install options".to_owned())?;
    let mut args = vec!["install".to_owned()];
    match choice["swap"].as_u64() {
        Some(0) | None => {}
        Some(size) => args.extend(["--swap".to_owned(), size.to_string()]),
    }
    let packages = choice["packages"].as_str().unwrap_or("").trim();
    if !packages.is_empty() {
        args.extend(["--packages".to_owned(), packages.to_owned()]);
    }
    if choice["on_demand"].as_bool() == Some(true) {
        args.push("--on-demand".to_owned());
    }
    let check: Vec<&str> = args.iter().map(String::as_str).collect();
    install::parse(&check)?;
    Ok(args)
}

/// The Settings action must use the connection actually shown when clicked.
fn settings_target(shown: &str) -> Result<config::Server, String> {
    settings_target_at(&config::settings_path(), shown)
}

fn settings_target_at(path: &std::path::Path, shown: &str) -> Result<config::Server, String> {
    let shown: serde_json::Value =
        serde_json::from_str(shown).map_err(|_| "Settings did not provide a server connection".to_owned())?;
    let current = config::load(path)?;
    let fields = settings::fields(&current);
    // As saved: trimmed, and the port as a number however it was typed.
    let normal = |value: &serde_json::Value| match value {
        serde_json::Value::String(text) => text.trim().to_owned(),
        other => other.to_string(),
    };
    if ["host", "user", "port", "key"]
        .iter()
        .any(|field| normal(&shown[*field]) != normal(&fields[*field]))
    {
        return Err("Server settings changed; reopen Settings before installing or updating".into());
    }
    current.server().cloned().ok_or("No server set".into())
}

fn change_settings(form: &str) {
    let path = config::settings_path();
    let base = SETTINGS_BASE.lock().ok().and_then(|base| base.clone());
    let result = serde_json::from_str(form)
        .map_err(|_| "Unexpected settings form".to_owned())
        .and_then(|form| {
            let base = base.ok_or("Settings must be reopened before saving".to_owned())?;
            settings::apply_with_base(&path, &form, &base)
        });
    let error = result.as_ref().err().cloned().unwrap_or_default();
    native::settings_status(&json!({"error": error}).to_string());
    if let Ok(merged) = result {
        if let Ok(mut base) = SETTINGS_BASE.lock() {
            *base = Some(merged);
        }
        if let Ok(config) = config::load(&path) {
            set_update_checks(config.check_updates);
        }
        activities_to_settings();
        wake(Wake::Refresh);
    }
}

/// Runs slow work, such as ssh or the keychain tools, off the UI thread.
fn in_background(work: impl FnOnce() + Send + 'static) {
    std::thread::spawn(work);
}

/// After saving or removing the token: the failure, or the token's new state.
fn token_status(result: Result<&str, String>) {
    let status = match result {
        Ok(_) => token_check(),
        Err(error) => json!({"token_stored": token::is_stored(), "token_state": error, "token_ok": false}),
    };
    native::settings_status(&status.to_string());
    wake(Wake::Refresh);
}

/// Whether a token is stored, and whether GitHub takes the one the app
/// reads, with its account: the GitHub tab's status line.
fn token_check() -> serde_json::Value {
    let config = config::load(&config::settings_path())
        .unwrap_or_else(|_| config::Config::parse("{}").expect("empty settings parse"));
    let stored = token::is_stored();
    let source = if config.github_token_command.is_some() {
        "From the token command"
    } else if stored {
        "Stored in your keychain"
    } else {
        return json!({"token_stored": false, "token_state": "No token stored", "token_ok": true});
    };
    let mut warning = false;
    let checked = token::read(&config).map(github::GitHub::new);
    let (state, ok) = match checked
        .as_ref()
        .map_err(Clone::clone)
        .and_then(github::GitHub::login)
    {
        Ok(login) => {
            let expires = checked.as_ref().ok().and_then(github::GitHub::token_expires);
            let expiry = match (menu::token_expiry(expires, runs::now()), expires) {
                (Some(soon), _) => {
                    warning = true;
                    format!(" · {soon}")
                }
                (None, Some(expires)) => format!(" · expires {}", runs::date(expires)),
                (None, None) => String::new(),
            };
            (format!("{source} · GitHub account {login}{expiry}"), true)
        }
        Err(error) if error == github::REJECTED => {
            let which = if config.github_token_command.is_some() {
                "the command's"
            } else {
                "the stored"
            };
            (
                format!("GitHub rejects {which} token — it may have expired"),
                false,
            )
        }
        Err(error) => (format!("{source} · {error}"), false),
    };
    json!({"token_stored": stored, "token_state": state, "token_ok": ok, "token_warning": warning})
}

/// Asks the server for its status with the saved settings.
fn test_connection() {
    let Some(activity) = activity::begin("test", "Testing the connection") else {
        return;
    };
    in_background(move || {
        let config = config::load(&config::settings_path());
        let config = match config {
            Err(error) => return activity.finish(false, &format!("Couldn't test the connection: {error}")),
            Ok(config) => config,
        };
        let server = match config.server().cloned() {
            None => {
                return activity.finish(
                    false,
                    "Couldn't test the connection: enter the server's host first",
                );
            }
            Some(server) => server,
        };
        if let Ok(mut tested) = TESTED_SERVER.lock() {
            *tested = Some((activity.id(), server.clone()));
        }
        let request = begin_server_request();
        let result = server::check(&server);
        publish_server_state(request, Some(&server), Some(&result));
        match result {
            Ok(status) => {
                clear_answered(&server);
                if let Some(kind) = activity::uncertain_kind(&server.identity()) {
                    if kind.starts_with("repo:") {
                        match check_repository_recovery(&config, &status, &kind) {
                            Ok(state) => {
                                activity::clear_uncertain(&kind, &server.identity());
                                return activity.finish(true, &format!("Connected; {state}"));
                            }
                            Err(error) => {
                                return activity.finish(false, &format!(
                                    "Connected, but the interrupted repository change still needs review: {error}"
                                ));
                            }
                        }
                    }
                }
                let repos = status.runners.as_ref().map_or(0, Vec::len);
                let noun = if repos == 1 { "repository" } else { "repositories" };
                activity.finish(
                    true,
                    &format!("Connected: Runberth {}, {repos} {noun}", status.version),
                );
            }
            // SSH worked: the connection is fine, and the next step is to
            // install Runberth, not to fix anything. A cleanup that lost its
            // connection plainly finished: nothing is left to review.
            Err(server::Fault::NotInstalled) => {
                clear_answered(&server);
                activity::clear_uncertain("cleanup", &server.identity());
                activity.notice("Connected: Runberth is not installed; choose Install Runberth…");
            }
            Err(server::Fault::Unreachable(reason)) => {
                activity.finish(false, &format!("Couldn't reach the server: {reason}"));
            }
            // It answered: an interrupted install or update is what left
            // it so, and Update Server… is the fix, so it may run.
            Err(server::Fault::Unavailable(reason)) => {
                clear_answered(&server);
                activity.finish(false, &format!("Couldn't read Runberth's status: {reason}"));
            }
        }
    });
}

/// What an answer from the server verifies: it is reachable and its
/// install is in a known state, so an interrupted install or update, an
/// unknown change, or a failed sync, which runs again safely, no longer
/// holds changes back. Connects, disconnects, and cleanups need their own
/// checks against the server and GitHub.
fn clear_answered(server: &config::Server) {
    let identity = server.identity();
    let Some(kind) = activity::uncertain_kind(&identity) else {
        return;
    };
    if kind == "install"
        || kind == "unknown"
        || kind.starts_with("repo:sync:")
        || kind.starts_with("repo:unknown:")
    {
        activity::clear_uncertain(&kind, &identity);
    }
}

fn check_repository_recovery(
    config: &config::Config,
    status: &server::Status,
    kind: &str,
) -> Result<String, String> {
    let (verb, repo) = kind
        .strip_prefix("repo:")
        .and_then(|rest| rest.split_once(':'))
        .ok_or("Unknown interrupted repository operation")?;
    let runners = status
        .runners
        .as_ref()
        .ok_or("The server cannot list its runners")?;
    let local = runners.iter().find(|runner| runner.repo == repo);
    let github = github::GitHub::new(token::read(config)?);
    match verb {
        "connect" | "disconnect" => {
            let remote = github.runner_exists(repo)?;
            if let Some(retry) = partial_repository_recovery(status, local, verb, repo, remote)? {
                return Ok(retry);
            }
            if local.is_some() != remote {
                return Err(format!(
                    "{repo}: local runner {}, GitHub registration {}; inspect both before retrying",
                    if local.is_some() { "present" } else { "absent" },
                    if remote { "present" } else { "absent" }
                ));
            }
            if verb == "connect" {
                if let Some(local) = local {
                    runner_recovery_ready(status, local)?;
                }
            } else if !remote {
                let packages = status
                    .packages
                    .as_ref()
                    .ok_or("The server cannot report package requests")?;
                if packages
                    .values()
                    .any(|requesters| requesters.iter().any(|requester| requester == repo))
                {
                    return Err(format!(
                        "{repo}: runner is absent, but package requests remain; inspect cleanup before retrying"
                    ));
                }
            }
            Ok(format!(
                "{repo}: local runner {}, GitHub registration {}. State agrees; review before retrying",
                if local.is_some() { "present" } else { "absent" },
                if remote { "present" } else { "absent" }
            ))
        }
        _ => Err("Unknown interrupted repository operation".into()),
    }
}

/// A failed change may have committed its registry entry but not its final
/// runner state. Clear the interruption guard only when the old service is
/// inactive and no job holds the host lock, so the matching menu action can
/// finish the change.
fn partial_repository_recovery(
    status: &server::Status,
    local: Option<&server::Runner>,
    verb: &str,
    repo: &str,
    remote: bool,
) -> Result<Option<String>, String> {
    let Some(local) = local else { return Ok(None) };
    let retry = if verb == "connect" && !local.ready {
        Some("runner setup is incomplete; choose Finish Connection to retry")
    } else if verb == "disconnect" && !remote {
        Some("runner removal is incomplete; choose Disconnect to retry")
    } else {
        None
    };
    let Some(retry) = retry else { return Ok(None) };
    let holders = status
        .lock
        .as_ref()
        .ok_or("The server cannot report the job lock")?;
    if !matches!(local.service.as_str(), "inactive" | "failed" | "unknown")
        || holders.iter().any(|holder| holder.repo.as_deref() == Some(repo))
    {
        return Err(format!(
            "{repo}: runner change is incomplete, but its service or job is active; inspect it before retrying"
        ));
    }
    Ok(Some(format!("{repo}: {retry}")))
}

fn runner_recovery_ready(status: &server::Status, runner: &server::Runner) -> Result<(), String> {
    if !runner.ready {
        return Err(format!(
            "{}: registration exists, but the runner service or job hooks are incomplete; run connect again after inspection",
            runner.repo
        ));
    }
    if status.mode == "on-demand" {
        if status.dock.as_deref() != Some("active") {
            return Err("The on-demand dock is not running".into());
        }
    } else if runner.service != "active" {
        return Err(format!(
            "{}: runner service is {}; inspect it before retrying",
            runner.repo, runner.service
        ));
    }
    Ok(())
}

/// Sparkle keeps its own schedule in the macOS app; the release check
/// elsewhere follows the setting on each refresh.
fn set_update_checks(enabled: bool) {
    if SPARKLE.load(Ordering::Relaxed) {
        unsafe { native::native_set_update_checks(c_int::from(enabled)) };
    }
}

fn test_matches(id: u64, tested: Option<&(u64, config::Server)>, current: Option<&config::Server>) -> bool {
    tested.is_some_and(|(test_id, server)| *test_id == id && current == Some(server))
}

fn publish(view: &View) {
    // Also expires native results when idle and invalidates tests after external settings edits.
    activities_to_settings();
    let (menu, actions) = menu::build(view);
    if let Ok(mut current) = ACTIONS.lock() {
        *current = Some(MenuActions {
            server: view.server_target.clone(),
            actions,
        });
    }
    let menu = menu.to_string();
    // RUNBERTH_APP_TRACE=1 prints each menu, for troubleshooting.
    if std::env::var_os("RUNBERTH_APP_TRACE").is_some() {
        eprintln!("{menu}");
    }
    native::set_menu(&menu);
}

/// Everything shown for one refresh.
struct Poller {
    tracker: runs::Tracker,
    /// Whether a job failed in each cancelled run looked at, by run ID: a
    /// finished run's jobs never change, so each is fetched once.
    cancelled_failures: HashMap<u64, bool>,
    /// The last answer from the server, and the server it came from, so
    /// repositories stay listed while it is unreachable, but never under
    /// another server's name.
    last_status: Option<(config::Server, server::Status)>,
    update: updates::Status,
    update_checked: Option<Instant>,
    check_updates: bool,
    /// Private repositories to connect, and when they were listed.
    candidates: Option<(Instant, Vec<String>)>,
    /// Whether the rejected token was already announced, so it is announced
    /// once until a token works again.
    rejection_announced: bool,
    /// The token expiry last announced, and whether that was its last day,
    /// so each of the two warnings is sent once for each expiry date.
    expiry_announced: Option<(i64, bool)>,
    /// When the repositories' manifests were last compared with the server's.
    manifests_checked: Option<Instant>,
    sync_server: Option<config::Server>,
    /// In-flight manifests for sync_server; completed work is confirmed by
    /// the server's next reported manifest SHA, never a permanent local cache.
    synced: HashMap<String, String>,
}

/// What to do about a token that expires soon.
const TOKEN_RENEWAL: &str = if cfg!(target_os = "macos") {
    "Regenerate it on GitHub and save the new value in Settings > GitHub, or job results stop."
} else {
    "Regenerate it on GitHub and store the new value with secret-tool, or job results stop."
};

/// The notification for a token that expires soon: once as its last week
/// starts, and once more on its last day. `announced` remembers what was
/// sent for which expiry date; a renewed token has another.
fn expiry_notice(expires: Option<i64>, now: i64, announced: &mut Option<(i64, bool)>) -> Option<String> {
    let expires = expires?;
    let expiry = menu::token_expiry(Some(expires), now)?;
    let last_day = expires - now <= 86_400;
    let sent = match *announced {
        Some((date, was_last_day)) if date == expires => last_day && !was_last_day,
        _ => true,
    };
    *announced = Some((expires, last_day));
    sent.then(|| format!("Runberth's GitHub token {expiry}"))
}

/// How to replace a token GitHub rejects, where this platform keeps it.
fn rejected_line() -> String {
    let fix = if cfg!(target_os = "macos") {
        "replace it in Settings…"
    } else {
        "store a new one with secret-tool"
    };
    format!("{} — {fix}", github::REJECTED)
}

impl Poller {
    /// Marks each cancelled run in which a job had failed, so the icon, the
    /// menu, and notifications show it as failed. GitHub reports such a run
    /// only as cancelled, as when a newer push cancels it while another of
    /// its jobs still runs. A lookup that fails is tried again next refresh.
    fn mark_cancelled_failures(&mut self, github: &github::GitHub, repo: &str, runs: &mut [github::Run]) {
        for run in runs.iter_mut().filter(|run| run.cancelled()) {
            let failed = match self.cancelled_failures.get(&run.id) {
                Some(failed) => *failed,
                None => match github.jobs(repo, run.id) {
                    Ok(jobs) => {
                        let failed = jobs.iter().any(github::Job::failed);
                        self.cancelled_failures.insert(run.id, failed);
                        failed
                    }
                    Err(_) => false,
                },
            };
            run.failed_job = failed;
        }
    }
    fn select_sync_server(&mut self, server: Option<&config::Server>) {
        if self.sync_server.as_ref() != server {
            self.sync_server = server.cloned();
            self.synced.clear();
            self.manifests_checked = None;
        }
    }

    fn sync_finished(&mut self, server: &config::Server, repo: &str, sha: &str) {
        if self.sync_server.as_ref() == Some(server) {
            finish_sync_attempt(&mut self.synced, repo, sha);
        }
    }

    /// Syncs each connected repository whose .github/runberth.json changed
    /// since the server applied it, as when packages were added to it.
    fn sync_changed_manifests(
        &mut self,
        github: &github::GitHub,
        status: &server::Status,
        config: &config::Config,
    ) {
        if self
            .manifests_checked
            .is_some_and(|checked| checked.elapsed() < MANIFEST_INTERVAL)
        {
            return;
        }
        self.manifests_checked = Some(Instant::now());
        let runners = status.runners.as_ref();
        for runner in runners.into_iter().flatten() {
            // Older servers do not record it.
            let Some(applied) = &runner.manifest_sha else {
                continue;
            };
            let Ok(Some(current)) = github.manifest_sha(&runner.repo) else {
                continue;
            };
            // While another change runs, the sync waits for a later
            // refresh rather than being refused and not tried again.
            if needs_sync(applied, &current, self.synced.get(&runner.repo))
                && activity::change_running().is_none()
                && start_sync(runner.repo.clone(), current.clone(), config.clone())
            {
                self.synced.insert(runner.repo.clone(), current);
            }
        }
    }

    /// Keeps the server's latest answer, and forgets it when the settings
    /// name another server; returns the answer to list repositories from.
    fn remember(
        &mut self,
        server: Option<&config::Server>,
        result: Option<&Result<server::Status, server::Fault>>,
    ) -> Option<&server::Status> {
        if self.last_status.as_ref().map(|(from, _)| from) != server {
            self.last_status = None;
        }
        if let (Some(from), Some(Ok(status))) = (server, result) {
            self.last_status = Some((from.clone(), status.clone()));
        }
        self.last_status.as_ref().map(|(_, status)| status)
    }

    fn refresh(&mut self) -> View {
        let mut errors = Vec::new();
        let config = config::load(&config::settings_path()).unwrap_or_else(|error| {
            errors.push(error);
            config::Config::parse("{}").expect("empty settings parse")
        });
        let server = config.server().cloned();
        self.select_sync_server(server.as_ref());
        let request = begin_server_request();
        let result = server.as_ref().map(server::check);
        let installed = match &result {
            Some(Ok(_)) => 1,
            Some(Err(server::Fault::NotInstalled)) => 0,
            _ => -1,
        };
        if INSTALLED.swap(installed, Ordering::Relaxed) != installed {
            native::settings_status(&json!({"installed": installed}).to_string());
        }
        publish_server_state(request, server.as_ref(), result.as_ref());
        let removed = REMOVED.lock().is_ok_and(|mut removed| {
            // Answering again, as after a new install, or another server.
            if removed.as_ref() != server.as_ref() || matches!(result, Some(Ok(_))) {
                *removed = None;
            }
            removed.is_some()
        });
        // Owned, as the refresh goes on to change the poller.
        let last_status = self.remember(server.as_ref(), result.as_ref()).cloned();
        if let Ok(mut summary) = SERVER_SUMMARY.lock() {
            *summary = last_status.as_ref().map(report::server_summary);
        }
        let runners = last_status.as_ref().and_then(|status| status.runners.clone());
        if last_status
            .as_ref()
            .is_some_and(|status| status.runners.is_none())
        {
            errors.push("The server account cannot list repositories; reinstall with --sudoers".into());
        }
        let runners = runners.unwrap_or_default();
        let mut token_error = None;
        let github = match token::read(&config) {
            Ok(token) => Some(github::GitHub::new(token)),
            Err(error) => {
                // Without repositories there are no results to miss.
                if !runners.is_empty() {
                    token_error = Some(error);
                }
                None
            }
        };
        let stale = self
            .candidates
            .as_ref()
            .is_none_or(|(listed, _)| listed.elapsed() >= CANDIDATES_INTERVAL);
        if LIST_AGAIN.swap(false, Ordering::Relaxed) || stale {
            self.candidates = github
                .as_ref()
                .and_then(|github| github.private_repositories().ok())
                .map(|list| (Instant::now(), list));
        }
        let mut repos = Vec::new();
        let mut listed = HashSet::new();
        for runner in runners {
            let mut runs = match &github {
                Some(github) => github.runs(&runner.repo),
                None => Err("Job results need a GitHub token".into()),
            };
            if let (Some(github), Ok(runs)) = (&github, &mut runs) {
                self.mark_cancelled_failures(github, &runner.repo, runs);
                listed.extend(runs.iter().map(|run| run.id));
            }
            let mut jobs = HashMap::new();
            if let (Some(github), Ok(runs)) = (&github, &runs) {
                for run in runs.iter().filter(|run| run.active()) {
                    if let Ok(list) = github.jobs(&runner.repo, run.id) {
                        jobs.insert(run.id, list);
                    }
                }
                for notice in self.tracker.update(&runner.repo, runs) {
                    if notice.wanted(config.notifications) {
                        native::notify(&notice.title, &notice.body, &notice.url);
                    }
                }
            }
            repos.push(RepoView {
                repo: runner.repo.clone(),
                runner: Some(runner),
                runs,
                jobs,
            });
        }
        let names: Vec<String> = repos.iter().map(|repo| repo.repo.clone()).collect();
        self.tracker.retain(&names);
        self.cancelled_failures.retain(|id, _| listed.contains(id));
        if let (Some(github), Some(Ok(status))) = (&github, &result) {
            self.sync_changed_manifests(github, status, &config);
        }
        let rejected = repos
            .iter()
            .any(|repo| repo.runs.as_ref().is_err_and(|error| error == github::REJECTED));
        if rejected {
            token_error = Some(rejected_line());
            if !self.rejection_announced {
                announce(
                    News::Problem,
                    "GitHub rejected Runberth's token",
                    "It may have expired. Replace it to see job results again.",
                    "https://github.com/settings/tokens",
                );
            }
        }
        // Announced again only after a token has worked in between.
        if github.is_some() {
            self.rejection_announced = rejected;
        }
        let expires = github.as_ref().and_then(github::GitHub::token_expires);
        if let Some(notice) = expiry_notice(expires, runs::now(), &mut self.expiry_announced) {
            announce(
                News::Problem,
                &notice,
                TOKEN_RENEWAL,
                "https://github.com/settings/personal-access-tokens",
            );
        }

        let sparkle = SPARKLE.load(Ordering::Relaxed);
        let due = self
            .update_checked
            .is_none_or(|checked| checked.elapsed() >= UPDATE_INTERVAL);
        if !sparkle && ((due && config.check_updates) || self.check_updates) {
            self.update = updates::fetch();
            self.update_checked = Some(Instant::now());
            self.check_updates = false;
        }
        View {
            server_target: server.clone(),
            server_name: server.as_ref().map(config::Server::label),
            server: result,
            repos,
            errors,
            token_error,
            token_expires: github.as_ref().and_then(github::GitHub::token_expires),
            login: LOGIN.load(Ordering::Relaxed),
            sparkle,
            update: self.update.clone(),
            activities: activity::current(),
            removed,
            candidates: github
                .is_some()
                .then(|| self.candidates.as_ref().map(|(_, list)| list.clone()))
                .flatten(),
            now: runs::now(),
        }
    }
}

fn poll(receiver: Receiver<Wake>) {
    let mut poller = Poller {
        tracker: runs::Tracker::default(),
        cancelled_failures: HashMap::new(),
        last_status: None,
        update: updates::Status::Idle,
        update_checked: None,
        check_updates: false,
        candidates: None,
        rejection_announced: false,
        expiry_announced: None,
        manifests_checked: None,
        sync_server: None,
        synced: HashMap::new(),
    };
    loop {
        let view = poller.refresh();
        publish(&view);
        let active = view
            .repos
            .iter()
            .filter_map(|repo| repo.runs.as_ref().ok())
            .flatten()
            .any(github::Run::active);
        let configured = config::load(&config::settings_path())
            .map(|config| config.interval())
            .unwrap_or(Duration::from_secs(20));
        let interval = if active {
            configured.min(ACTIVE_INTERVAL)
        } else {
            configured
        };
        let refreshed = Instant::now();
        loop {
            let left = interval.saturating_sub(refreshed.elapsed());
            // While work runs, the menu's clock ticks each second.
            let ticking = activity::any_running();
            let wait = if ticking {
                left.min(Duration::from_secs(1))
            } else {
                left
            };
            match receiver.recv_timeout(wait) {
                Err(RecvTimeoutError::Timeout) if ticking && !left.is_zero() && wait < left => {
                    publish(&View {
                        activities: activity::current(),
                        now: runs::now(),
                        ..view.clone()
                    });
                    activities_to_settings();
                }
                Ok(Wake::Refresh) | Err(RecvTimeoutError::Timeout) => break,
                Ok(Wake::SyncFinished {
                    server,
                    repo,
                    sha,
                    retry,
                }) => {
                    if retry {
                        poller.sync_finished(&server, &repo, &sha);
                    }
                    break;
                }
                Ok(Wake::MenuOpened) if refreshed.elapsed() >= RECENT => break,
                Ok(Wake::MenuOpened) => continue,
                Ok(Wake::CheckUpdates) => {
                    poller.check_updates = true;
                    publish(&View {
                        update: updates::Status::Checking,
                        now: runs::now(),
                        ..view.clone()
                    });
                    break;
                }
                Ok(Wake::Redraw) => publish(&View {
                    activities: activity::current(),
                    now: runs::now(),
                    ..view.clone()
                }),
                Ok(Wake::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// The tray's symbolic icons, as a small icon theme for the tray host, from
/// scripts/generate-tray-icons.swift. GNOME recolours them for the panel, and
/// KDE through ColorScheme-Text.
#[cfg(target_os = "linux")]
macro_rules! tray_icons {
    ($($name:literal),* $(,)?) => {
        [$((
            concat!("runberth-tray", $name, "-symbolic.svg"),
            include_str!(concat!("../assets/tray/linux/runberth-tray", $name, "-symbolic.svg")),
        )),*]
    };
}

#[cfg(target_os = "linux")]
const TRAY_ICONS: [(&str, &str); 13] = tray_icons![
    "",
    "-success",
    "-failed",
    "-offline",
    "-attention",
    "-running-0",
    "-running-1",
    "-running-2",
    "-running-3",
    "-running-4",
    "-running-5",
    "-running-6",
    "-running-7",
];

#[cfg(target_os = "linux")]
fn install_tray_icons() {
    let theme = config::cache_dir().join("icons");
    let apps = theme.join("hicolor/scalable/apps");
    let written = std::fs::create_dir_all(&apps).and_then(|()| {
        TRAY_ICONS
            .iter()
            .try_for_each(|(name, svg)| std::fs::write(apps.join(name), svg))
    });
    match written {
        Ok(()) => native::set_icon_theme(&theme),
        Err(error) => eprintln!("runberth-app: cannot write the tray icons: {error}"),
    }
}

/// Runs the app until it quits; the macOS app's Swift entry point calls this.
#[unsafe(no_mangle)]
pub extern "C" fn runberth_app_main() -> c_int {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = cli::run(&args) {
        return code;
    }
    #[cfg(target_os = "linux")]
    install_tray_icons();
    let status = unsafe { native::native_run() };
    wake(Wake::Stop);
    status
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_expiring_token_is_announced_once_a_week_before_and_once_on_its_last_day() {
        let day = 86_400;
        let expires = 100 * day;
        let mut announced = None;
        let mut notice = |now| expiry_notice(Some(expires), now, &mut announced);
        assert_eq!(notice(expires - 9 * day), None);
        assert_eq!(
            notice(expires - 6 * day).as_deref(),
            Some("Runberth's GitHub token expires in 6 days")
        );
        assert_eq!(notice(expires - 5 * day), None);
        assert_eq!(
            notice(expires - 20 * 3600).as_deref(),
            Some("Runberth's GitHub token expires in 20 hours")
        );
        assert_eq!(notice(expires - 3600), None);
        // A renewed token has a new date, announced afresh in its own last week.
        let renewed = expires + 30 * day;
        assert_eq!(expiry_notice(Some(renewed), expires - 3600, &mut announced), None);
        assert!(expiry_notice(Some(renewed), renewed - 2 * day, &mut announced).is_some());
        assert_eq!(expiry_notice(None, renewed - day, &mut announced), None);
    }

    use super::*;

    #[test]
    fn interrupted_connect_needs_a_ready_runner() {
        let mut status = server::Status::parse(
            r#"{"format":1,"version":"0.2.5","mode":"always-on","runners":[{"repo":"o/r","service":"active","ready":false}]}"#,
        ).unwrap();
        let runner = &status.runners.as_ref().unwrap()[0];
        assert!(
            runner_recovery_ready(&status, runner)
                .unwrap_err()
                .contains("incomplete")
        );
        status.runners.as_mut().unwrap()[0].ready = true;
        let runner = &status.runners.as_ref().unwrap()[0];
        assert!(runner_recovery_ready(&status, runner).is_ok());
        status.runners.as_mut().unwrap()[0].service = "inactive".into();
        let runner = &status.runners.as_ref().unwrap()[0];
        assert!(runner_recovery_ready(&status, runner).is_err());
    }

    #[test]
    fn interrupted_partial_runner_change_can_be_retried_when_idle() {
        let mut status = server::Status::parse(
            r#"{"format":1,"version":"0.2.5","mode":"always-on","lock":[],"runners":[{"repo":"o/r","service":"inactive","ready":false}]}"#,
        ).unwrap();
        let runner = &status.runners.as_ref().unwrap()[0];
        assert!(
            partial_repository_recovery(&status, Some(runner), "connect", "o/r", false)
                .unwrap()
                .unwrap()
                .contains("Finish Connection")
        );
        assert!(
            partial_repository_recovery(&status, Some(runner), "disconnect", "o/r", false)
                .unwrap()
                .unwrap()
                .contains("Disconnect")
        );
        status.runners.as_mut().unwrap()[0].service = "active".into();
        let runner = &status.runners.as_ref().unwrap()[0];
        assert!(partial_repository_recovery(&status, Some(runner), "connect", "o/r", false).is_err());
        status.runners.as_mut().unwrap()[0].service = "inactive".into();
        status.lock = None;
        let runner = &status.runners.as_ref().unwrap()[0];
        assert!(partial_repository_recovery(&status, Some(runner), "connect", "o/r", false).is_err());
    }

    #[test]
    fn interrupted_repository_work_keeps_its_own_recovery_kind() {
        let mut unfinished = activity::Unfinished {
            key: "repo:owner/example".into(),
            title: "Connecting example".into(),
            verb: "Connecting".into(),
            target: "ubuntu@host".into(),
            target_identity: "target".into(),
            started: 0,
        };
        assert_eq!(unfinished_kind(&unfinished), "repo:connect:owner/example");
        unfinished.verb = "Disconnecting".into();
        assert_eq!(unfinished_kind(&unfinished), "repo:disconnect:owner/example");
        unfinished.verb = "Syncing".into();
        assert_eq!(unfinished_kind(&unfinished), "repo:sync:owner/example");
        unfinished.key = "cleanup".into();
        assert_eq!(unfinished_kind(&unfinished), "cleanup");
    }

    fn poller() -> Poller {
        Poller {
            tracker: runs::Tracker::default(),
            cancelled_failures: HashMap::new(),
            last_status: None,
            update: updates::Status::Idle,
            update_checked: None,
            check_updates: false,
            candidates: None,
            rejection_announced: false,
            expiry_announced: None,
            manifests_checked: None,
            sync_server: None,
            synced: HashMap::new(),
        }
    }

    fn server(host: &str) -> config::Server {
        let settings = format!(r#"{{"server": {{"host": "{host}"}}}}"#);
        config::Config::parse(&settings)
            .unwrap()
            .server()
            .unwrap()
            .clone()
    }

    #[test]
    fn menu_actions_require_the_displayed_connection() {
        let original = server("first");
        let mut config = config::Config::parse("{}").unwrap();
        config.server = Some(original.clone());
        assert!(menu_config(Some(&original), config.clone()).is_ok());
        assert!(menu_config(None, config.clone()).is_err());
        for change in 0..4 {
            let mut other = config.clone();
            let target = other.server.as_mut().unwrap();
            match change {
                0 => target.host = "second".into(),
                1 => target.port = 2222,
                2 => target.user = "different".into(),
                _ => target.key = Some("/another/key".into()),
            }
            assert!(menu_config(Some(&original), other).is_err());
        }
        // The validated snapshot stays pinned even if settings change later.
        let captured = menu_config(Some(&original), config.clone()).unwrap();
        config.server = Some(server("second"));
        assert_eq!(captured.server(), Some(&original));
    }

    #[test]
    fn released_servers_clean_up_without_a_plan_fingerprint() {
        let old =
            "Runberth server cleanup plan:\n  swap: /swapfile\nDry run only. Use --execute after review.";
        assert_eq!(cleanup_fingerprint(old), Ok(None));
        let fingerprint = "a".repeat(64);
        let new = format!("{old}\nPlan fingerprint: {fingerprint}");
        assert_eq!(cleanup_fingerprint(&new), Ok(Some(fingerprint.as_str())));
        assert!(cleanup_fingerprint(&format!("{old}\nPlan fingerprint: xyz")).is_err());
    }

    #[test]
    fn settings_install_rejects_an_external_server_change() {
        let dir = std::env::temp_dir().join(format!("runberth-settings-target-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, r#"{"server":{"host":"first"}}"#).unwrap();
        let shown = settings::fields(&config::load(&path).unwrap()).to_string();
        assert_eq!(settings_target_at(&path, &shown).unwrap().host, "first");
        // Spaces and a port typed as text are what Settings sends, and
        // what it saves without: the same server.
        let mut typed = settings::fields(&config::load(&path).unwrap());
        typed["host"] = serde_json::json!(" first ");
        typed["port"] = serde_json::json!("22");
        assert_eq!(
            settings_target_at(&path, &typed.to_string()).unwrap().host,
            "first"
        );
        std::fs::write(&path, r#"{"server":{"host":"second"}}"#).unwrap();
        assert!(settings_target_at(&path, &shown).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn switching_servers_resets_sync_and_ignores_old_completions() {
        let mut poller = poller();
        let first = server("first");
        let second = server("second");
        poller.select_sync_server(Some(&first));
        poller.synced.insert("o/repo".into(), "new".into());
        poller.manifests_checked = Some(Instant::now());
        poller.select_sync_server(Some(&second));
        assert!(poller.manifests_checked.is_none());
        assert!(needs_sync("old", "new", poller.synced.get("o/repo")));
        poller.synced.insert("o/repo".into(), "new".into());
        poller.sync_finished(&first, "o/repo", "new");
        assert!(poller.synced.contains_key("o/repo"));
        poller.sync_finished(&second, "o/repo", "new");
        assert!(poller.synced.is_empty());
        assert!(needs_sync("old", "new", poller.synced.get("o/repo")));
        assert!(!needs_sync("new", "new", poller.synced.get("o/repo")));
    }

    #[test]
    fn cleanup_confirmation_requires_the_same_server_and_resources() {
        let mut config = config::Config::parse(r#"{"server":{"host":"first"}}"#).unwrap();
        let confirmed = config.server().unwrap().clone();
        let plan = "Runberth server cleanup plan:\n  swap: /swapfile\n";
        let resources = vec!["swap: /swapfile".to_owned()];
        assert!(cleanup_matches(&config, plan, &confirmed, &resources));
        assert!(!cleanup_matches(
            &config,
            "swap: /another",
            &confirmed,
            &resources
        ));
        config.server.as_mut().unwrap().host = "second".into();
        assert!(!cleanup_matches(&config, plan, &confirmed, &resources));
        config.server = Some(confirmed.clone());
        config.server.as_mut().unwrap().port = 2222;
        assert!(!cleanup_matches(&config, plan, &confirmed, &resources));
    }

    #[test]
    fn connection_results_only_describe_the_exact_server_tested() {
        let first = server("first");
        let test = (7, first.clone());
        assert!(test_matches(7, Some(&test), Some(&first)));
        assert!(!test_matches(8, Some(&test), Some(&first)));
        assert!(!test_matches(7, Some(&test), Some(&server("second"))));
        assert!(!test_matches(7, Some(&test), None));
        let mut changed = first.clone();
        changed.port = 2222;
        assert!(!test_matches(7, Some(&test), Some(&changed)));
        changed = first;
        changed.key = Some("another-key".into());
        assert!(!test_matches(7, Some(&test), Some(&changed)));
    }

    #[test]
    fn earlier_poll_cannot_replace_a_later_manual_test() {
        let poll = 1;
        let manual_test = 2;
        assert!(request_is_current(manual_test, manual_test));
        assert!(!request_is_current(poll, manual_test));
        assert!(!request_is_current(manual_test, 3));
    }

    #[test]
    fn connection_cards_keep_failure_kind_and_exact_connection() {
        let first = server("first");
        let unavailable = bound_server_state(
            Some(&first),
            Some(&Err(server::Fault::Unavailable("sudo denied".into()))),
        );
        assert_eq!(unavailable["state"], "unavailable");
        assert_eq!(unavailable["detail"], "sudo denied");
        assert_eq!(unavailable["connection"], serde_json::to_value(&first).unwrap());
        let unreachable = bound_server_state(
            Some(&first),
            Some(&Err(server::Fault::Unreachable("host key failed".into()))),
        );
        assert_eq!(unreachable["state"], "unreachable");
        for changed in [
            config::Server {
                host: "second".into(),
                ..first.clone()
            },
            config::Server {
                user: "other".into(),
                ..first.clone()
            },
            config::Server {
                port: 2222,
                ..first.clone()
            },
            config::Server {
                key: Some("other-key".into()),
                ..first.clone()
            },
        ] {
            assert_ne!(
                unavailable["connection"],
                bound_server_state(Some(&changed), None)["connection"]
            );
        }
        assert!(bound_server_state(None, None)["connection"].is_null());
    }

    #[test]
    fn settings_hear_each_server_state_with_its_details() {
        assert_eq!(server_state(None), json!({"state": "none"}));
        let current = server::Status::parse(&format!(
            r#"{{"format": 1, "version": "{}", "mode": "on-demand"}}"#,
            env!("CARGO_PKG_VERSION")
        ))
        .unwrap();
        assert_eq!(
            server_state(Some(&Ok(current))),
            json!({"state": "installed", "version": env!("CARGO_PKG_VERSION"), "outdated": false})
        );
        let old = server::Status::parse(r#"{"format": 1, "version": "0.0.1", "mode": "on-demand"}"#).unwrap();
        assert_eq!(server_state(Some(&Ok(old)))["outdated"], true);
        assert_eq!(
            server_state(Some(&Err(server::Fault::NotInstalled))),
            json!({"state": "absent"})
        );
        assert_eq!(
            server_state(Some(&Err(server::Fault::Unreachable("timed out".into())))),
            json!({"state": "unreachable", "detail": "timed out"})
        );
        assert_eq!(
            server_state(Some(&Err(server::Fault::Unavailable("too old".into())))),
            json!({"state": "unavailable", "detail": "too old"})
        );
    }

    #[test]
    fn the_last_answer_belongs_to_its_server() {
        let status =
            server::Status::parse(r#"{"format": 1, "version": "0.2.0", "mode": "on-demand"}"#).unwrap();
        let (first, second) = (server("192.0.2.1"), server("192.0.2.2"));
        let mut poller = poller();
        assert_eq!(
            poller.remember(Some(&first), Some(&Ok(status.clone()))),
            Some(&status)
        );
        // Unreachable: the repositories stay listed from the last answer.
        let timeout = Err(server::Fault::Unreachable("Connection timed out".to_owned()));
        assert_eq!(poller.remember(Some(&first), Some(&timeout)), Some(&status));
        // Another server: nothing is known about it yet.
        assert_eq!(poller.remember(Some(&second), Some(&timeout)), None);
        assert_eq!(poller.remember(Some(&first), Some(&timeout)), None);
        assert_eq!(poller.remember(None, None), None);
    }
}

#[cfg(test)]
mod install_tests {
    use super::*;

    #[test]
    fn the_install_sheet_becomes_checked_arguments() {
        assert_eq!(
            install_arguments(r#"{"swap": 3, "on_demand": true, "packages": " gcc git "}"#).unwrap(),
            ["install", "--swap", "3", "--packages", "gcc git", "--on-demand"]
        );
        assert_eq!(
            install_arguments(r#"{"swap": 0, "on_demand": false}"#).unwrap(),
            ["install"]
        );
        assert!(
            install_arguments(r#"{"swap": 7}"#)
                .unwrap_err()
                .contains("--swap")
        );
        assert!(install_arguments(r#"{"packages": "rm -rf; x"}"#).is_err());
        assert!(install_arguments("not json").is_err());
    }

    #[test]
    fn progress_redrawn_with_carriage_returns_comes_as_separate_lines() {
        let output = "Removing gcc ...\n(Reading database ... \r(Reading database ... 5%\r(Reading database ... 100%\rdone\n\nlast";
        let mut lines = Vec::new();
        each_line(output.as_bytes(), |line| lines.push(line.to_owned()));
        assert_eq!(
            lines,
            [
                "Removing gcc ...",
                "(Reading database ...",
                "(Reading database ... 5%",
                "(Reading database ... 100%",
                "done",
                "last"
            ]
        );
    }

    #[test]
    fn the_notifications_choice_covers_the_app_s_own_work() {
        use config::Notifications::{All, Failures, Off};
        for news in [News::Started, News::Done, News::Problem] {
            assert!(news.wanted(All), "{news:?}");
            assert!(!news.wanted(Off), "{news:?}");
        }
        assert!(News::Problem.wanted(Failures));
        assert!(!News::Started.wanted(Failures) && !News::Done.wanted(Failures));
        assert_eq!(News::ended(false), News::Problem);
    }

    #[test]
    fn an_update_reads_as_one() {
        let update = Change::of(&["update".to_owned()]);
        assert_eq!(update, Change::Update);
        assert_eq!(update.title(), "Updating Runberth on the server");
        assert_eq!(
            Change::of(&["install".to_owned(), "--swap".to_owned()]),
            Change::Install
        );
    }

    #[test]
    fn a_failed_sync_can_retry_the_same_manifest() {
        assert!(!needs_sync("a", "a", None));
        assert!(needs_sync("a", "b", None));
        let mut synced = HashMap::from([("o/repo".to_owned(), "b".to_owned())]);
        assert!(!needs_sync("a", "b", synced.get("o/repo")));
        finish_sync_attempt(&mut synced, "o/repo", "b");
        assert!(needs_sync("a", "b", synced.get("o/repo")));
        synced.insert("o/repo".into(), "c".into());
        finish_sync_attempt(&mut synced, "o/repo", "b");
        assert_eq!(synced.get("o/repo").map(String::as_str), Some("c"));
        finish_sync_attempt(&mut synced, "o/repo", "c");
        assert!(needs_sync("a", "c", synced.get("o/repo")));
    }

    #[test]
    fn a_sync_summary_says_what_changed() {
        let output = "Verified private opt-in: o/app -> o/runberth\nRecorded 9 newly installed packages.\n\
                      Installed for o/app: gcc libc6-dev\nRemoved, no longer needed: jq\n";
        assert_eq!(
            sync_summary(output),
            "Installed for o/app: gcc libc6-dev\nRemoved, no longer needed: jq"
        );
        assert_eq!(
            sync_summary("Packages for o/app are up to date\n"),
            "Packages for o/app are up to date"
        );
        assert_eq!(sync_summary(""), "Its packages are up to date");
    }

    #[test]
    fn a_password_prompt_moves_the_install_to_terminal() {
        assert!(needs_password(
            "sudo: a terminal is required to read the password; either use the -S option"
        ));
        assert!(needs_password("sudo: a password is required"));
        assert!(!needs_password("E: Unable to locate package gcc-99"));
        assert_eq!(
            last_line("Downloading Runberth v0.2.3\nrunberth: Preflight failed: 512 MiB of memory\n\n"),
            "Preflight failed: 512 MiB of memory"
        );
        assert_eq!(last_line(""), "The install failed");
    }
}
