//! The Settings window's data. settings.json stays the single source of
//! truth: the window shows its values and writes edits back, keeping any
//! fields it does not show.

use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::config::{self, Config};

/// The form's fields, as the native window shows them.
pub fn fields(config: &Config) -> Value {
    let server = config.server.clone().unwrap_or(config::Server {
        host: String::new(),
        user: "ubuntu".into(),
        port: 22,
        key: None,
    });
    json!({
        "host": server.host,
        "user": server.user,
        "port": server.port.to_string(),
        "key": server.key.unwrap_or_default(),
        "token_command": config.github_token_command.clone().unwrap_or_default(),
        "interval": config.interval_seconds.to_string(),
        "notifications": config.notifications.id(),
        "check_updates": config.check_updates,
    })
}

fn text<'a>(form: &'a Value, name: &str) -> &'a str {
    form[name].as_str().unwrap_or_default().trim()
}

const FIELDS: [&str; 8] = [
    "host",
    "user",
    "port",
    "key",
    "token_command",
    "interval",
    "notifications",
    "check_updates",
];

fn with_lock<T>(path: &Path, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    config::load(path)?;
    let lock_path = path.with_extension("lock");
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|error| format!("Cannot lock settings: {error}"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!(
            "Cannot lock settings: {}",
            std::io::Error::last_os_error()
        ));
    }
    work()
}

/// Writes the form's values into the settings file. Other fields, and the
/// file's other settings, are kept.
#[cfg(test)]
pub fn apply(path: &Path, form: &Value) -> Result<(), String> {
    with_lock(path, || apply_unlocked(path, form))
}

/// Apply only fields edited since this window was opened. A concurrent edit
/// to the same field requires reopening Settings rather than overwriting it.
pub fn apply_with_base(path: &Path, form: &Value, base: &Value) -> Result<Value, String> {
    with_lock(path, || {
        let current = fields(&config::load(path)?);
        let mut merged = current.clone();
        for field in FIELDS {
            if form[field] != base[field] {
                if current[field] != base[field] && current[field] != form[field] {
                    return Err(format!(
                        "{field} changed outside Settings; reopen Settings to review it"
                    ));
                }
                merged[field] = form[field].clone();
            }
        }
        apply_unlocked(path, &merged)?;
        // The window still displays `form`; keep its baseline aligned with
        // those controls so a later save does not undo outside edits.
        Ok(form.clone())
    })
}

/// CLI changes are applied to a freshly read form while holding the same lock.
pub fn apply_patch(path: &Path, changes: &[(&str, &str)]) -> Result<(), String> {
    with_lock(path, || {
        let mut form = fields(&config::load(path)?);
        for (field, value) in changes {
            form[*field] = json!(value);
        }
        apply_unlocked(path, &form)
    })
}

fn apply_unlocked(path: &Path, form: &Value) -> Result<(), String> {
    let port: u16 = text(form, "port")
        .parse()
        .ok()
        .filter(|port| *port > 0)
        .ok_or("Port must be a number from 1 to 65535")?;
    let interval: u64 = text(form, "interval")
        .parse()
        .ok()
        .filter(|seconds| (5..=3600).contains(seconds))
        .ok_or("Refresh must be from 5 to 3600 seconds")?;
    let user = text(form, "user");
    if user.is_empty() {
        return Err("Enter the SSH user, such as ubuntu".into());
    }
    // Both reach ssh's command line, where a leading "-" would be an option.
    let plain = |value: &str, extra: &str| {
        !value.starts_with('-')
            && value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    if !plain(user, "._-") {
        return Err("The SSH user must be a plain account name, such as ubuntu".into());
    }
    if !plain(text(form, "host"), ".:-") {
        return Err("The host must be an IP address or a host name".into());
    }
    let notifications = match text(form, "notifications") {
        id @ ("all" | "failures" | "off") => id,
        _ => "all",
    };
    // A link, as into a dotfiles repository, is written at its target, so
    // the link stays a link and the atomic write replaces the real file.
    let resolved;
    let path = if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        resolved = fs::canonicalize(path)
            .map_err(|error| format!("Cannot follow the settings link {}: {error}", path.display()))?;
        resolved.as_path()
    } else {
        path
    };
    let current =
        fs::read_to_string(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    let mut settings: Value = serde_json::from_str(&current)
        .map_err(|_| "settings.json is not valid JSON; fix it with Open settings.json".to_owned())?;
    let Some(root) = settings.as_object_mut() else {
        return Err("settings.json must hold a JSON object".into());
    };
    let server = root.entry("server").or_insert_with(|| Value::Object(Map::new()));
    if !server.is_object() {
        *server = Value::Object(Map::new());
    }
    let optional = |value: &str| {
        if value.is_empty() {
            Value::Null
        } else {
            json!(value)
        }
    };
    server["host"] = json!(text(form, "host"));
    server["user"] = json!(user);
    server["port"] = json!(port);
    server["key"] = optional(text(form, "key"));
    root.insert(
        "github_token_command".into(),
        optional(text(form, "token_command")),
    );
    root.insert("interval_seconds".into(), json!(interval));
    root.insert("notifications".into(), json!(notifications));
    root.insert(
        "check_updates".into(),
        json!(form["check_updates"].as_bool().unwrap_or(true)),
    );
    let text = serde_json::to_string_pretty(&settings).expect("JSON serializes") + "\n";
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    let temporary = path.with_extension(format!("tmp.{}.{nonce}", std::process::id()));
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(|error| format!("Cannot write {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> Value {
        json!({
            "host": " 192.0.2.1 ", "user": "ubuntu", "port": "2222", "key": "",
            "token_command": "", "interval": "30", "notifications": "failures",
            "check_updates": false,
        })
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("runberth-app-settings-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    #[test]
    fn the_form_round_trips_through_the_file() {
        let path = temp("round-trip");
        fs::write(
            &path,
            r#"{"server": {"host": "old", "extra": 1}, "future_setting": true}"#,
        )
        .unwrap();
        apply(&path, &form()).unwrap();
        let config = config::load(&path).unwrap();
        let server = config.server().unwrap();
        assert_eq!(
            (server.host.as_str(), server.port, server.key.as_deref()),
            ("192.0.2.1", 2222, None)
        );
        assert_eq!(config.interval_seconds, 30);
        assert_eq!(config.notifications, config::Notifications::Failures);
        assert!(!config.check_updates);
        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        // Fields the window does not show are kept.
        assert_eq!(saved["future_setting"], true);
        assert_eq!(saved["server"]["extra"], 1);
        assert_eq!(fields(&config)["port"], "2222");
        assert_eq!(fields(&config)["notifications"], "failures");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_linked_settings_file_is_written_at_its_target() {
        let target = temp("link-target");
        fs::write(&target, r#"{"server": {"host": "old"}}"#).unwrap();
        let link = target.with_file_name(format!(
            "{}-link.json",
            target.file_stem().unwrap().to_string_lossy()
        ));
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        apply(&link, &form()).unwrap();
        // Still a link, and the file it points at has the change.
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(config::load(&target).unwrap().server().unwrap().host, "192.0.2.1");
        let _ = fs::remove_file(&link);
    }

    #[test]
    fn invalid_values_are_explained_and_change_nothing() {
        let path = temp("invalid");
        fs::write(&path, "{}").unwrap();
        let mut bad = form();
        bad["port"] = json!("70000");
        assert!(apply(&path, &bad).unwrap_err().starts_with("Port"));
        bad = form();
        bad["interval"] = json!("1");
        assert!(apply(&path, &bad).unwrap_err().starts_with("Refresh"));
        bad = form();
        bad["user"] = json!(" ");
        assert!(apply(&path, &bad).unwrap_err().contains("SSH user"));
        bad = form();
        bad["host"] = json!("-oProxyCommand=sh");
        assert!(apply(&path, &bad).unwrap_err().contains("host name"));
        bad = form();
        bad["user"] = json!("root;id");
        assert!(apply(&path, &bad).unwrap_err().contains("account name"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
        fs::write(&path, "{ broken").unwrap();
        assert!(apply(&path, &form()).unwrap_err().contains("not valid JSON"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "{ broken");
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn form_merges_independent_cli_changes_and_rejects_conflicts() {
        let path = temp("merge");
        fs::write(&path, r#"{"server":{"host":"old"},"interval_seconds":20}"#).unwrap();
        let base = fields(&config::load(&path).unwrap());
        let mut edited = base.clone();
        edited["host"] = json!("new");
        apply_patch(&path, &[("interval", "40")]).unwrap();
        apply_with_base(&path, &edited, &base).unwrap();
        let saved = fields(&config::load(&path).unwrap());
        assert_eq!(saved["host"], "new");
        assert_eq!(saved["interval"], "40");

        let before = saved;
        let mut edited = before.clone();
        edited["host"] = json!("local");
        apply_patch(&path, &[("host", "external")]).unwrap();
        assert!(
            apply_with_base(&path, &edited, &before)
                .unwrap_err()
                .contains("reopen Settings")
        );
        assert_eq!(fields(&config::load(&path).unwrap())["host"], "external");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
