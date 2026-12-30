//! Workflow runs and jobs from the GitHub REST API. The token needs read
//! access to Actions on the connected repositories.

use std::time::Duration;

use serde::Deserialize;

const API: &str = "https://api.github.com";
/// The error for a token GitHub no longer accepts, such as an expired one.
pub const REJECTED: &str = "GitHub rejected the token";
/// The opt-in file each connected repository commits.
const MANIFEST: &str = ".github/runberth.json";

/// A repository without the opt-in file, which the server would refuse.
/// The repository was listed with the same token, so a 404 for the file
/// means the file is missing.
pub struct MissingManifest {
    pub message: String,
    /// GitHub's page for creating the file on the default branch, with its
    /// name filled in.
    pub page: String,
}

/// RUNBERTH_APP_GITHUB_API replaces the API in tests/tray_linux.py.
fn api() -> String {
    std::env::var("RUNBERTH_APP_GITHUB_API").unwrap_or_else(|_| API.to_owned())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Run {
    pub id: u64,
    /// The workflow's name.
    pub name: Option<String>,
    pub display_title: String,
    pub head_branch: Option<String>,
    pub event: String,
    /// queued, in_progress, completed, waiting, requested, or pending.
    pub status: String,
    /// success, failure, cancelled, skipped, timed_out, ... once completed.
    pub conclusion: Option<String>,
    pub html_url: String,
    pub run_started_at: Option<String>,
    pub updated_at: String,
    /// A job failed in this run, though the run itself was cancelled, as when
    /// a newer push cancels it while another of its jobs still runs. Not
    /// GitHub's: the app sets it from the run's jobs.
    #[serde(skip)]
    pub failed_job: bool,
}

impl Run {
    pub fn cancelled(&self) -> bool {
        self.status == "completed" && self.conclusion.as_deref() == Some("cancelled")
    }
    pub fn active(&self) -> bool {
        self.status != "completed"
    }
    pub fn workflow(&self) -> &str {
        self.name.as_deref().unwrap_or("Workflow")
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Job {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub runner_name: Option<String>,
}

impl Job {
    pub fn failed(&self) -> bool {
        matches!(
            self.conclusion.as_deref(),
            Some("failure" | "timed_out" | "startup_failure")
        )
    }
}

#[derive(Deserialize)]
struct Runs {
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Jobs {
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
    archived: bool,
}

pub struct GitHub {
    agent: ureq::Agent,
    token: String,
    api: String,
    /// When the token expires, as GitHub said on its last answer: seconds
    /// since the Unix epoch. None for a token without an expiry date.
    expires: std::sync::Mutex<Option<i64>>,
}

/// Seconds since the Unix epoch for a GitHub timestamp such as
/// "2026-11-16T13:30:42Z".
pub fn epoch(timestamp: &str) -> Option<i64> {
    let (date, time) = timestamp.strip_suffix('Z')?.split_once('T')?;
    let mut date = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let mut time = time.split(':').map(str::parse::<i64>);
    let (hour, minute, second) = (time.next()?.ok()?, time.next()?.ok()?, time.next()?.ok()?);
    // Days from civil, Howard Hinnant's algorithm.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// The time in GitHub's `github-authentication-token-expiration` header,
/// such as "2027-01-14 10:00:00 UTC", as seconds since the Unix epoch.
pub fn expiration(header: &str) -> Option<i64> {
    let mut parts = header.split_whitespace();
    let (date, time) = (parts.next()?, parts.next()?);
    if !matches!(parts.next(), None | Some("UTC" | "+0000" | "Z")) {
        return None;
    }
    epoch(&format!("{date}T{time}Z"))
}

impl GitHub {
    pub fn new(token: String) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(20))
            .user_agent(concat!("runberth-app/", env!("CARGO_PKG_VERSION")))
            // A renamed repository's old name redirects to /repositories/ID
            // on the same host; without the token there, GitHub answers a
            // private repository with 404. Another host never sees it.
            .redirect_auth_headers(ureq::RedirectAuthHeaders::SameHost)
            .build();
        Self {
            agent,
            token,
            api: api(),
            expires: std::sync::Mutex::new(None),
        }
    }

    fn request(&self, path: &str) -> ureq::Request {
        self.agent
            .get(&format!("{}{path}", self.api))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("Accept", "application/vnd.github+json")
            .set("X-GitHub-Api-Version", "2022-11-28")
    }

    /// When the token expires, from GitHub's latest answer, or None.
    pub fn token_expires(&self) -> Option<i64> {
        self.expires.lock().ok().and_then(|expires| *expires)
    }

    fn get(&self, path: &str) -> Result<ureq::Response, String> {
        let response = self.request(path).call();
        if let Ok(response) = &response {
            let expires = response
                .header("github-authentication-token-expiration")
                .and_then(expiration);
            if let Ok(mut current) = self.expires.lock() {
                *current = expires;
            }
        }
        response.map_err(|error| match error {
            ureq::Error::Status(401, _) => REJECTED.to_owned(),
            ureq::Error::Status(403 | 404, _) => {
                "The GitHub token cannot read this repository's Actions".to_owned()
            }
            ureq::Error::Status(code, _) => format!("GitHub answered {code}"),
            ureq::Error::Transport(_) => "Cannot reach GitHub".to_owned(),
        })
    }

    /// The repository's most recent workflow runs, newest first.
    pub fn runs(&self, repo: &str) -> Result<Vec<Run>, String> {
        let runs: Runs = self
            .get(&format!("/repos/{repo}/actions/runs?per_page=8"))?
            .into_json()
            .map_err(|_| "Unexpected answer from GitHub".to_owned())?;
        Ok(runs.workflow_runs)
    }

    /// The token's account name.
    pub fn login(&self) -> Result<String, String> {
        let user: serde_json::Value = self
            .get("/user")?
            .into_json()
            .map_err(|_| "Unexpected answer from GitHub".to_owned())?;
        user["login"]
            .as_str()
            .map(str::to_owned)
            .ok_or("Unexpected answer from GitHub".into())
    }

    /// The token owner's private repositories, most recently pushed first:
    /// those Runberth can connect.
    pub fn private_repositories(&self) -> Result<Vec<String>, String> {
        private_repository_pages(|page| {
            self.get(&format!(
                "/user/repos?visibility=private&affiliation=owner&sort=pushed&per_page=100&page={page}"
            ))?
            .into_json()
            .map_err(|_| "Unexpected answer from GitHub".to_owned())
        })
    }

    /// Fails with what to do when the repository's default branch has no
    /// `.github/runberth.json`, before the server is asked to connect it.
    /// Other failures are left for the server to report.
    pub fn check_manifest(&self, repo: &str) -> Result<(), MissingManifest> {
        let path = format!("/repos/{repo}/contents/{MANIFEST}");
        if !matches!(self.request(&path).call(), Err(ureq::Error::Status(404, _))) {
            return Ok(());
        }
        let branch = self
            .get(&format!("/repos/{repo}"))
            .ok()
            .and_then(|response| response.into_json::<serde_json::Value>().ok())
            .and_then(|remote| remote["default_branch"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "main".into());
        Err(MissingManifest {
            message: format!(
                "{repo} has no {MANIFEST} on its default branch; write it with runberth init in its checkout, commit it there, then connect again"
            ),
            page: format!("https://github.com/{repo}/new/{branch}?filename={MANIFEST}"),
        })
    }

    /// GitHub's blob SHA of the repository's .github/runberth.json on its
    /// default branch, which changes with its content; None without one.
    pub fn manifest_sha(&self, repo: &str) -> Result<Option<String>, String> {
        let path = format!("/repos/{repo}/contents/{MANIFEST}");
        match self.request(&path).call() {
            Ok(response) => {
                let file: serde_json::Value = response
                    .into_json()
                    .map_err(|_| "Unexpected answer from GitHub".to_owned())?;
                Ok(file["sha"].as_str().map(str::to_owned))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(401, _)) => Err(REJECTED.to_owned()),
            Err(ureq::Error::Status(code, _)) => Err(format!("GitHub answered {code}")),
            Err(ureq::Error::Transport(_)) => Err("Cannot reach GitHub".to_owned()),
        }
    }

    /// Whether GitHub still has Runberth's runner for this repository.
    pub fn runner_exists(&self, repo: &str) -> Result<bool, String> {
        let name = format!("runberth-{}", repo.split_once('/').map_or(repo, |(_, name)| name));
        let listing: serde_json::Value = self
            .get(&format!("/repos/{repo}/actions/runners?name={name}&per_page=100"))?
            .into_json()
            .map_err(|_| "Unexpected answer from GitHub".to_owned())?;
        let runners = listing["runners"]
            .as_array()
            .ok_or("Unexpected runner list from GitHub".to_owned())?;
        let matches = runners
            .iter()
            .filter(|runner| runner["name"].as_str() == Some(name.as_str()))
            .count();
        if matches > 1 {
            return Err(format!(
                "Several GitHub runners named {name}; review them manually"
            ));
        }
        Ok(matches == 1)
    }

    pub fn jobs(&self, repo: &str, run: u64) -> Result<Vec<Job>, String> {
        let jobs: Jobs = self
            .get(&format!("/repos/{repo}/actions/runs/{run}/jobs?per_page=30"))?
            .into_json()
            .map_err(|_| "Unexpected answer from GitHub".to_owned())?;
        Ok(jobs.jobs)
    }
}

fn private_repository_pages(
    mut fetch: impl FnMut(usize) -> Result<Vec<Repository>, String>,
) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    for page in 1.. {
        let repositories = fetch(page)?;
        let last = repositories.len() < 100;
        result.extend(
            repositories
                .into_iter()
                .filter(|repository| !repository.archived)
                .map(|repository| repository.full_name),
        );
        if last {
            break;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_expiry_headers_are_read_in_utc() {
        use super::expiration;
        let expires = epoch("2027-01-14T10:00:00Z");
        assert_eq!(expiration("2027-01-14 10:00:00 UTC"), expires);
        assert_eq!(expiration("2027-01-14 10:00:00 +0000"), expires);
        assert_eq!(expiration("2027-01-14 10:00:00"), expires);
        assert_eq!(expiration("2027-01-14 10:00:00 -0500"), None);
        assert_eq!(expiration("never"), None);
    }

    #[test]
    fn a_renamed_repository_is_read_with_the_token_after_its_redirect() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let replies = [
            "HTTP/1.1 301 Moved Permanently\r\nLocation: /repositories/9/actions/runs?per_page=8\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ngithub-authentication-token-expiration: 2027-01-14 10:00:00 UTC\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{\"workflow_runs\":[]}",
        ];
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut token = false;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    token |= header.eq_ignore_ascii_case("authorization: bearer secret\r\n");
                }
                seen.push((line.split_whitespace().nth(1).unwrap().to_owned(), token));
                stream.write_all(reply.as_bytes()).unwrap();
            }
            seen
        });
        let github = super::GitHub {
            api: base,
            ..super::GitHub::new("secret".into())
        };
        assert_eq!(github.token_expires(), None);
        assert_eq!(github.runs("o/old"), Ok(vec![]));
        assert_eq!(
            github.token_expires(),
            super::expiration("2027-01-14 10:00:00 UTC")
        );
        assert_eq!(
            server.join().unwrap(),
            [
                ("/repos/o/old/actions/runs?per_page=8".to_owned(), true),
                ("/repositories/9/actions/runs?per_page=8".to_owned(), true),
            ]
        );
    }

    use super::*;

    #[test]
    fn repository_pages_continue_past_archived_entries_and_propagate_errors() {
        let mut pages = Vec::new();
        let repos = private_repository_pages(|page| {
            pages.push(page);
            Ok(match page {
                1 => (0..100)
                    .map(|i| Repository {
                        full_name: format!("owner/old-{i}"),
                        archived: true,
                    })
                    .collect(),
                2 => vec![Repository {
                    full_name: "owner/available".into(),
                    archived: false,
                }],
                _ => panic!("unexpected page"),
            })
        })
        .unwrap();
        assert_eq!(pages, vec![1, 2]);
        assert_eq!(repos, vec!["owner/available"]);
        assert!(private_repository_pages(|_| Err("offline".into())).is_err());
    }

    #[test]
    fn runs_parse_from_the_api_shape() {
        let body = r#"{"total_count":1,"workflow_runs":[{"id":43876447584,"name":"Check portfolio","display_title":"ci: run checks on the Runberth runner","head_branch":"ci/run-on-runberth","event":"pull_request","status":"in_progress","conclusion":null,"html_url":"https://github.com/vantalter/portfolio/actions/runs/43876447584","run_started_at":"2026-11-16T13:30:42Z","updated_at":"2026-11-16T13:31:00Z","extra":true}]}"#;
        let runs: Runs = serde_json::from_str(body).unwrap();
        let run = &runs.workflow_runs[0];
        assert!(run.active());
        assert_eq!(run.workflow(), "Check portfolio");
        assert_eq!(run.head_branch.as_deref(), Some("ci/run-on-runberth"));
        let jobs: Jobs = serde_json::from_str(
            r#"{"jobs":[{"name":"check","status":"in_progress","conclusion":null,"runner_name":"runberth-portfolio"}]}"#,
        )
        .unwrap();
        assert_eq!(jobs.jobs[0].runner_name.as_deref(), Some("runberth-portfolio"));
        assert!(!run.failed_job && !run.cancelled());
        let jobs: Jobs = serde_json::from_str(
            r#"{"jobs":[{"name":"lint","status":"completed","conclusion":"failure","runner_name":"runberth-app"},
                        {"name":"emulator","status":"completed","conclusion":"cancelled","runner_name":null}]}"#,
        )
        .unwrap();
        assert!(jobs.jobs[0].failed() && !jobs.jobs[1].failed());
    }

    /// Reads real runs: RUNBERTH_TEST_GITHUB_TOKEN=... RUNBERTH_TEST_REPO=owner/name
    /// cargo test -p runberth-app live -- --ignored
    #[test]
    #[ignore = "needs a GitHub token and network access"]
    fn live_runs_and_jobs() {
        let token = std::env::var("RUNBERTH_TEST_GITHUB_TOKEN").unwrap();
        let repo = std::env::var("RUNBERTH_TEST_REPO").unwrap();
        let github = GitHub::new(token);
        let runs = github.runs(&repo).unwrap();
        assert!(!runs.is_empty());
        let jobs = github.jobs(&repo, runs[0].id).unwrap();
        assert!(!jobs.is_empty());
        println!(
            "{} {} {:?}: {jobs:?}",
            runs[0].workflow(),
            runs[0].status,
            runs[0].conclusion
        );
    }
}
