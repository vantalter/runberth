//! A minimal GitHub REST client. The `Api` trait lets tests substitute
//! canned responses for the network.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::bail;
use crate::error::{Context, Error, Result};
use crate::names::hex;
use crate::system::signals;

pub const API: &str = "https://api.github.com";
const API_VERSION: &str = "2026-03-10";

pub struct Reply {
    pub status: u16,
    pub body: Value,
}

pub trait Api {
    fn call(&self, method: &str, url: &str) -> Result<Reply>;

    /// A successful (2xx) response body, or an error naming the request.
    fn json(&self, method: &str, url: &str) -> Result<Value> {
        let reply = self.call(method, url)?;
        if !(200..300).contains(&reply.status) {
            bail!("GitHub returned {} for {method} {url}", reply.status);
        }
        Ok(reply.body)
    }
}

pub struct GitHub {
    token: String,
    agent: ureq::Agent,
}

impl GitHub {
    pub fn new(token: String) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("runberth/", env!("CARGO_PKG_VERSION")))
            // Redirects are followed in `call`, which keeps the method and
            // the token; ureq would drop the token, and not resend a POST
            // or DELETE.
            .redirects(0)
            .build();
        GitHub { token, agent }
    }
}

/// Where to repeat a request GitHub redirected: the same host, as for a
/// renamed or transferred repository, whose old name answers with a
/// redirect to /repositories/ID. Never another host, which must not see
/// the token.
fn redirected(from: &str, status: u16, location: Option<&str>) -> Option<String> {
    if !matches!(status, 301 | 302 | 307 | 308) {
        return None;
    }
    let location = location?;
    let origin = |url: &str| {
        let (scheme, rest) = url.split_once("://")?;
        Some((scheme.to_owned(), rest.split('/').next()?.to_owned()))
    };
    if location.starts_with('/') {
        let (scheme, host) = origin(from)?;
        return Some(format!("{scheme}://{host}{location}"));
    }
    (origin(location)? == origin(from)?).then(|| location.to_owned())
}

/// Redirects followed for one request before giving up.
const REDIRECTS: usize = 3;

impl Api for GitHub {
    fn call(&self, method: &str, url: &str) -> Result<Reply> {
        let mut target = url.to_owned();
        let mut hops = 0;
        let response = loop {
            let request = self
                .agent
                .request(method, &target)
                .set("Accept", "application/vnd.github+json")
                .set("Authorization", &format!("Bearer {}", self.token))
                .set("X-GitHub-Api-Version", API_VERSION);
            let result = if method == "POST" {
                request.send_string("")
            } else {
                request.call()
            };
            let response = match result {
                Ok(response) => response,
                Err(ureq::Error::Status(_, response)) => response,
                Err(error) => bail!("{method} {url}: {error}"),
            };
            match redirected(&target, response.status(), response.header("Location")) {
                Some(next) if hops < REDIRECTS => {
                    hops += 1;
                    target = next;
                }
                Some(_) => bail!("{method} {url}: too many redirects"),
                None => break response,
            }
        };
        let status = response.status();
        let text = response.into_string().context(url)?;
        let body = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).context(url)?
        };
        Ok(Reply { status, body })
    }
}

/// Download a public file, failing unless its SHA-256 matches.
pub fn download(url: &str, sha256: &str, destination: &Path) -> Result<()> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(60))
        .build();
    let response = agent
        .get(url)
        .call()
        .map_err(|error| Error(format!("GET {url}: {error}")))?;
    let mut reader = response.into_reader();
    let mut output = File::create(destination).context(destination.display())?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        if signals::requested() {
            bail!("Interrupted");
        }
        let read = reader.read(&mut buffer).context(url)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        output.write_all(&buffer[..read]).context(destination.display())?;
    }
    if hex(&digest.finalize()) != sha256 {
        let _ = std::fs::remove_file(destination);
        bail!("Downloaded file's checksum does not match the published SHA-256: {url}");
    }
    Ok(())
}

#[cfg(test)]
pub mod testing {
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};

    use super::*;

    /// Canned responses keyed by "METHOD URL", served in order.
    #[derive(Default)]
    pub struct Fake {
        replies: RefCell<HashMap<String, VecDeque<Reply>>>,
        pub calls: RefCell<Vec<String>>,
    }

    impl Fake {
        pub fn reply(self, method: &str, url: &str, status: u16, body: Value) -> Self {
            self.replies
                .borrow_mut()
                .entry(format!("{method} {url}"))
                .or_default()
                .push_back(Reply { status, body });
            self
        }
    }

    impl Api for Fake {
        fn call(&self, method: &str, url: &str) -> Result<Reply> {
            let key = format!("{method} {url}");
            self.calls.borrow_mut().push(key.clone());
            match self
                .replies
                .borrow_mut()
                .get_mut(&key)
                .and_then(VecDeque::pop_front)
            {
                Some(reply) => Ok(reply),
                None => bail!("unexpected request {key}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// Serves `replies` in order, one per connection, and returns each
    /// request's "METHOD PATH" and whether it carried the token.
    fn serve(replies: Vec<String>) -> (String, thread::JoinHandle<Vec<(String, bool)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: Vec<&str> = line.split_whitespace().take(2).collect();
                let mut token = false;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    token |= header.eq_ignore_ascii_case("authorization: bearer secret\r\n");
                }
                seen.push((request.join(" "), token));
                stream.write_all(reply.as_bytes()).unwrap();
            }
            seen
        });
        (base, handle)
    }

    fn reply(status: &str, location: Option<&str>) -> String {
        let location = location.map_or(String::new(), |to| format!("Location: {to}\r\n"));
        format!("HTTP/1.1 {status}\r\n{location}Content-Length: 0\r\nConnection: close\r\n\r\n")
    }

    #[test]
    fn a_renamed_repository_keeps_its_method_and_token_on_redirect() {
        // GitHub answers a renamed repository's old name with 307 to
        // /repositories/ID for writes, and 301 for reads.
        let (base, server) = serve(vec![
            reply(
                "307 Temporary Redirect",
                Some("/repositories/9/actions/runners/5"),
            ),
            reply("204 No Content", None),
        ]);
        let github = GitHub::new("secret".into());
        let url = format!("{base}/repos/o/old/actions/runners/5");
        assert_eq!(github.call("DELETE", &url).unwrap().status, 204);
        assert_eq!(
            server.join().unwrap(),
            [
                ("DELETE /repos/o/old/actions/runners/5".to_owned(), true),
                ("DELETE /repositories/9/actions/runners/5".to_owned(), true),
            ]
        );
    }

    #[test]
    fn a_redirect_to_another_host_is_not_followed() {
        let (base, server) = serve(vec![reply(
            "301 Moved Permanently",
            Some("https://example.com/x"),
        )]);
        let github = GitHub::new("secret".into());
        assert_eq!(
            github.call("GET", &format!("{base}/repos/o/r")).unwrap().status,
            301
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn redirects_stay_on_the_same_scheme_and_host() {
        let from = "https://api.github.com/repos/o/old/actions/runners";
        let same = "https://api.github.com/repositories/9/actions/runners";
        assert_eq!(redirected(from, 307, Some(same)).as_deref(), Some(same));
        assert_eq!(
            redirected(from, 301, Some("/repositories/9")).as_deref(),
            Some("https://api.github.com/repositories/9")
        );
        assert_eq!(
            redirected(from, 307, Some("http://api.github.com/repositories/9")),
            None
        );
        assert_eq!(
            redirected(from, 307, Some("https://api.github.com.evil.test/x")),
            None
        );
        assert_eq!(redirected(from, 200, Some(same)), None);
        assert_eq!(redirected(from, 307, None), None);
    }
}
