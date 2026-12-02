//! The server's cleanup plan, as `runberth cleanup` prints it, grouped for
//! the confirmation sheet: what will be removed, and what stays. The plan
//! is the server's own text, so every line it prints appears in a group;
//! one this app does not recognise goes under "Other", never away. Only the
//! heading and the dry-run advice for terminal users are left out, as the
//! sheet has its own heading and button.

use serde::Serialize;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Group {
    pub title: &'static str,
    pub items: Vec<String>,
}

const HEADING: &str = "Runberth server cleanup plan:";
const DRY_RUN: &str = "Dry run only.";

/// The plan's lines that describe resources: no heading, no advice.
pub fn resources(plan: &str) -> Vec<&str> {
    plan.lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && *line != HEADING
                && !line.starts_with(DRY_RUN)
                && !line.starts_with("Plan fingerprint: ")
        })
        .collect()
}

/// The groups the sheet shows, in a fixed order, each only when the plan
/// has something for it.
pub fn groups(plan: &str) -> Vec<Group> {
    let mut runners = Vec::new();
    let mut permissions = Vec::new();
    let mut files = Vec::new();
    let mut swap = Vec::new();
    let mut packages = Vec::new();
    let mut kept = Vec::new();
    let mut other = Vec::new();
    for line in resources(plan) {
        if let Some(rest) = line.strip_prefix("runner ") {
            runners.push(runner(rest));
        } else if let Some(unit) = line.strip_prefix("on-demand dock: ") {
            runners.push(format!("On-demand dock service {unit}"));
        } else if let Some(rule) = line.strip_prefix("passwordless sudo rule: ") {
            permissions.push(format!("Passwordless sudo rule {rule}"));
        } else if line.ends_with("is not Runberth's rule; it stays") {
            kept.push(line.to_owned());
        } else if let Some(paths) = line.strip_prefix("shared paths: ") {
            if paths == "no Runberth ownership marker" {
                kept.push("Shared paths: no Runberth ownership marker, so they stay".to_owned());
            } else {
                files.extend(paths.split(", ").map(str::to_owned));
            }
        } else if let Some(file) = line.strip_prefix("swap: ") {
            if file != "none recorded" {
                swap.push(file.to_owned());
            }
        } else if let Some(names) = line.strip_prefix("newly installed apt packages: ") {
            if names != "none recorded" {
                packages.extend(names.split(", ").map(str::to_owned));
            }
        } else if line == "source repository workflows are outside this cleanup" {
            kept.push("Your repositories' workflows and .github/runberth.json".to_owned());
        } else {
            other.push(line.to_owned());
        }
    }
    let packages = if packages.is_empty() {
        Vec::new()
    } else {
        let count = packages.len();
        let noun = if count == 1 { "package" } else { "packages" };
        vec![format!("{count} {noun}: {}", packages.join(", "))]
    };
    [
        ("Runners and registrations", runners),
        ("Permissions", permissions),
        ("Files and directories", files),
        ("Swap", swap),
        ("Packages", packages),
        ("Other", other),
        ("Not removed", kept),
    ]
    .into_iter()
    .filter(|(_, items)| !items.is_empty())
    .map(|(title, items)| Group { title, items })
    .collect()
}

/// "vantalter/app: GitHub ID 12, service runberth-app, user rb-app, home …"
/// as "vantalter/app and its GitHub registration (service …, user …)".
fn runner(line: &str) -> String {
    let Some((repo, details)) = line.split_once(": ") else {
        return line.to_owned();
    };
    let mut parts = details.split(", ");
    let id = parts.next().and_then(|part| part.strip_prefix("GitHub ID "));
    // The home folder is the account's, removed with it; the lookup is said
    // once, in the registration's words.
    let rest: Vec<&str> = parts
        .filter(|part| !part.starts_with("home ") && !part.starts_with("will look up "))
        .collect();
    let registration = match id {
        Some(id) if id.starts_with("unknown") => "its GitHub registration, looked up by name",
        Some(_) => "its GitHub registration",
        None => "",
    };
    match (registration.is_empty(), rest.is_empty()) {
        (true, _) => line.to_owned(),
        (false, true) => format!("{repo} and {registration}"),
        (false, false) => format!("{repo} and {registration} ({})", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = "Runberth server cleanup plan:
  runner vantalter/app: GitHub ID 12, service runberth-app.service, user rb-app, home /home/rb-app
  runner vantalter/site: GitHub ID unknown, will look up runberth-site, service none, user rb-site, home /home/rb-site
  on-demand dock: runberth-dock.service
  passwordless sudo rule: /etc/sudoers.d/runberth
  shared paths: /opt/runberth, /var/lib/runberth
  swap: /swapfile
  newly installed apt packages: gcc, libc6-dev
  source repository workflows are outside this cleanup
  something new from a later server
Dry run only. Use --execute with a GitHub removal mode after review.
";

    #[test]
    fn fingerprint_is_protocol_metadata_not_a_removable_resource() {
        let plan = "Runberth server cleanup plan:\n  swap: /swapfile\nPlan fingerprint: abcdef\n";
        assert_eq!(resources(plan), vec!["swap: /swapfile"]);
    }

    #[test]
    fn the_plan_is_grouped_without_its_terminal_advice() {
        let groups = groups(PLAN);
        let titles: Vec<&str> = groups.iter().map(|group| group.title).collect();
        assert_eq!(
            titles,
            [
                "Runners and registrations",
                "Permissions",
                "Files and directories",
                "Swap",
                "Packages",
                "Other",
                "Not removed"
            ]
        );
        assert_eq!(
            groups[0].items,
            [
                "vantalter/app and its GitHub registration (service runberth-app.service, user rb-app)",
                "vantalter/site and its GitHub registration, looked up by name (service none, user rb-site)",
                "On-demand dock service runberth-dock.service",
            ]
        );
        assert_eq!(groups[4].items, ["2 packages: gcc, libc6-dev"]);
        // A line this app does not know still shows.
        assert_eq!(groups[5].items, ["something new from a later server"]);
        let text = serde_json::to_string(&groups).unwrap();
        assert!(!text.contains("--execute") && !text.contains("Dry run"));
    }

    #[test]
    fn nothing_recorded_shows_no_group() {
        let plan = "Runberth server cleanup plan:\n  shared paths: no Runberth ownership marker\n  swap: none recorded\n  newly installed apt packages: none recorded\n";
        let groups = groups(plan);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].title, "Not removed");
    }

    #[test]
    fn the_server_prints_the_lines_read_here() {
        let server = include_str!("../../src/cleanup.rs");
        for printed in [
            "Runberth server cleanup plan:",
            "  runner {}: GitHub ID {github_id}, service {}, user {}, home {}",
            "  on-demand dock: {}",
            "  passwordless sudo rule: {SUDOERS}",
            "  shared paths: no Runberth ownership marker",
            "  swap: {}",
            "  newly installed apt packages: {packages}",
            "  source repository workflows are outside this cleanup",
        ] {
            assert!(server.contains(printed), "{printed}");
        }
        assert!(include_str!("../../src/main.rs").contains(DRY_RUN));
    }
}
