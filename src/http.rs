//! The requests forge makes itself: to the GitHub API, and to crates.io for
//! what's published there. One pool of connections serves a whole run, where
//! a `gh` per request spent most of its time starting and shaking hands.

use std::fmt::{self, Write as _};
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use ureq::config::RedirectAuthHeaders;
use ureq::http;

use crate::days;

/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The largest response read: GitHub's own limit for a blob.
const MAX_BODY: u64 = 100 * 1024 * 1024;

/// GitHub and crates.io both refuse requests that don't say who's asking.
const USER_AGENT: &str = "forge (github.com/lkurcak/forge)";

const API: &str = "https://api.github.com/";

pub struct Request<'a> {
    pub method: &'a str,
    /// A path of the GitHub API, like `repos/me/app`, or a whole URL.
    pub path: &'a str,
    pub accept: &'a str,
    /// The `ETag` of the answer already at hand: GitHub says 304 if it still
    /// holds, which doesn't count against the rate limit.
    pub etag: Option<&'a str>,
    pub body: Option<&'a Value>,
}

pub struct Response {
    pub status: u16,
    pub etag: Option<String>,
    /// The permissions GitHub says the request takes of a token, like
    /// `administration=read`, where it says.
    pub permissions: Option<String>,
    pub limits: Limits,
    pub body: Vec<u8>,
}

/// What an answer's headers say of how many requests GitHub takes.
#[derive(Default, Clone, Copy)]
pub struct Limits {
    /// `retry-after`: the seconds to wait before the next one.
    pub retry_after: Option<i64>,
    /// `x-ratelimit-remaining`: how many more it takes before `reset`.
    pub remaining: Option<i64>,
    /// `x-ratelimit-reset`, in seconds since 1970-01-01.
    pub reset: Option<i64>,
}

/// GitHub: the network, or canned answers in tests.
pub trait Http: Send + Sync {
    /// Sends `request`. Any status is an answer, not an error.
    fn send(&self, request: &Request) -> Result<Response>;

    /// Sets an Actions secret.
    fn set_secret(&self, repo: &str, name: &str, value: &[u8]) -> Result<()>;
}

/// GitHub refusing to take more requests for now, as there were too many. By
/// its docs, one that goes on asking may get banned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limit {
    /// When it takes them again, in seconds since 1970-01-01.
    pub until: i64,
    /// What it said.
    pub message: String,
}

/// The seconds to wait after a [`Limit`] that doesn't say, by GitHub's docs.
pub const UNSAID: i64 = 60;

impl Limit {
    /// The limit that `response`, which came at `now`, refused a request for,
    /// if it's one.
    pub fn of_answer(response: &Response, now: i64) -> Option<Self> {
        if !matches!(response.status, 403 | 429) {
            return None;
        }
        let message = message(&response.body);
        let Limits {
            retry_after,
            remaining,
            reset,
        } = response.limits;
        let until = if let Some(seconds) = retry_after {
            now + seconds
        } else if remaining == Some(0) {
            reset.unwrap_or(now + UNSAID)
        } else if response.status == 429 || told_of_limit(&message) {
            now + UNSAID
        } else {
            return None;
        };
        Some(Self::new(until, &message))
    }

    /// The first sentence of `message`: the rest is about GitHub Support and
    /// its terms.
    fn new(until: i64, message: &str) -> Self {
        let first = message.split(". ").next().unwrap_or(message);
        Self {
            until,
            message: first.trim_end_matches('.').to_owned(),
        }
    }

    /// The limit behind `err`, if that's what it is.
    pub fn of(err: &anyhow::Error) -> Option<&Self> {
        err.downcast_ref()
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { until, message } = self;
        let until = days::clock(*until);
        write!(f, "GitHub takes no more requests until {until}: {message}")
    }
}

impl std::error::Error for Limit {}

/// Whether GitHub's words for a refusal name a limit on requests: "API rate
/// limit exceeded", "You have exceeded a secondary rate limit".
fn told_of_limit(text: &str) -> bool {
    text.to_ascii_lowercase().contains("rate limit")
}

/// Why git or gh failed, from what it printed: a [`Limit`] if GitHub refused
/// it for one, which neither says the end of.
pub fn failure(stderr: &[u8]) -> anyhow::Error {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let limit = |line: &&str| {
        told_of_limit(line) || line.contains("HTTP 429") || line.contains("returned error: 429")
    };
    text.lines().find(limit).map_or_else(
        || anyhow::anyhow!("{text}"),
        |line| Limit::new(days::now() + UNSAID, line).into(),
    )
}

/// What GitHub says in the body of a refusal.
fn message(body: &[u8]) -> String {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    // "Validation Failed" alone doesn't say what of: `errors` does.
    let message = body["message"]
        .as_str()
        .into_iter()
        .chain(
            body["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e.as_str().or_else(|| e["message"].as_str())),
        )
        .collect::<Vec<_>>()
        .join(": ");
    if message.is_empty() {
        "refused".to_owned()
    } else {
        message
    }
}

/// An answer that refused a request, but for a [`Limit`].
#[derive(Debug, Clone)]
pub struct Refusal {
    /// The method and path.
    pub request: String,
    pub status: u16,
    /// What GitHub said of it.
    pub message: String,
    /// The permissions GitHub says the request takes of a token, where it
    /// says.
    pub permissions: Option<String>,
}

/// How GitHub starts its refusal of what a token isn't allowed, whatever its
/// account may do: "… by personal access token", "… by integration".
const BEYOND_TOKEN: &str = "Resource not accessible by";

impl Refusal {
    pub fn new(request: &Request, response: &Response) -> Self {
        Self {
            request: format!("{} {}", request.method, request.path),
            status: response.status,
            message: message(&response.body),
            permissions: response.permissions.clone(),
        }
    }

    /// The same refusal, of a read of `path` that wasn't sent.
    pub fn of_read(&self, path: &str) -> Self {
        Self {
            request: format!("GET {path}"),
            ..self.clone()
        }
    }

    /// Whether GitHub refused for what the token is allowed, which is the
    /// same in every repo the token is for.
    pub fn beyond_token(&self) -> bool {
        self.status == 403 && self.message.starts_with(BEYOND_TOKEN)
    }

    /// The refusal behind `err`, if that's what it is.
    pub fn of(err: &anyhow::Error) -> Option<&Self> {
        err.downcast_ref()
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            request,
            status,
            message,
            permissions: _,
        } = self;
        write!(f, "{request}: {message} (HTTP {status})")
    }
}

impl std::error::Error for Refusal {}

/// Whether `err` is GitHub answering that there's no such thing.
pub fn not_found(err: &anyhow::Error) -> bool {
    Refusal::of(err).is_some_and(|r| r.status == 404)
}

/// Whether `err` is GitHub refusing with a message that has `text` in it.
pub fn says(err: &anyhow::Error, text: &str) -> bool {
    Refusal::of(err).is_some_and(|r| r.message.contains(text))
}

/// The network, signed in to GitHub with a token.
pub struct Network {
    agent: ureq::Agent,
    /// Where paths are, [`API`] but for tests.
    api: String,
    token: String,
}

impl Network {
    pub fn new(token: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            // A renamed repo answers with a redirect, to follow signed in.
            .redirect_auth_headers(RedirectAuthHeaders::SameHost)
            .user_agent(USER_AGENT)
            .build()
            .into();
        Self {
            agent,
            api: API.to_owned(),
            token,
        }
    }
}

impl Http for Network {
    fn send(&self, request: &Request) -> Result<Response> {
        let what = || format!("{} {}", request.method, request.path);
        let mut builder = http::Request::builder()
            .method(request.method)
            .header("Accept", request.accept);
        if request.path.contains("://") {
            builder = builder.uri(request.path);
        } else {
            builder = builder
                .uri(format!("{}{}", self.api, escape(request.path)))
                .header("Authorization", format!("Bearer {}", self.token))
                .header("X-GitHub-Api-Version", "2022-11-28");
        }
        if let Some(etag) = request.etag {
            builder = builder.header("If-None-Match", etag);
        }
        let response = match (request.body, request.method) {
            (Some(body), _) => {
                let builder = builder.header("Content-Type", "application/json");
                self.agent.run(builder.body(serde_json::to_vec(body)?)?)
            }
            (None, "GET" | "DELETE") => self.agent.run(builder.body(())?),
            // Without a length, GitHub refuses a PUT.
            (None, _) => self.agent.run(builder.body(Vec::new())?),
        };
        let mut response = response.with_context(what)?;
        let header = |name: &str| {
            let value = response.headers().get(name)?;
            value.to_str().ok().map(str::to_owned)
        };
        let number = |name: &str| header(name)?.parse().ok();
        Ok(Response {
            status: response.status().as_u16(),
            etag: header("etag"),
            permissions: header("x-accepted-github-permissions"),
            limits: Limits {
                retry_after: number("retry-after"),
                remaining: number("x-ratelimit-remaining"),
                reset: number("x-ratelimit-reset"),
            },
            body: response
                .body_mut()
                .with_config()
                .limit(MAX_BODY)
                .read_to_vec()
                .with_context(what)?,
        })
    }

    /// Through gh, which encrypts it for the repo.
    fn set_secret(&self, repo: &str, name: &str, value: &[u8]) -> Result<()> {
        let mut child = Command::new("gh")
            .args(["secret", "set", name, "--repo", repo])
            .env("GH_TOKEN", &self.token)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("running gh")?;
        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(value)?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(failure(&out.stderr).context(format!("setting secret {name}")));
        }
        Ok(())
    }
}

/// `path` with what a URL can't hold percent-encoded, like the space in an
/// environment's name. What's encoded already stays as it is.
fn escape(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_graphic() && !b"\"<>\\^`{|}#".contains(&byte) {
            escaped.push(char::from(byte));
        } else {
            write!(escaped, "%{byte:02X}").expect("writing to a String");
        }
    }
    escaped
}

/// A GitHub for tests: canned answers, and a record of what was asked.
#[cfg(test)]
pub mod fake {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use anyhow::Result;
    use serde_json::{Value, json};

    use super::{Http, Limits, Request, Response};
    use crate::gh::Gh;

    #[derive(Default)]
    pub struct Fake {
        /// Status and body by method and path.
        answers: Mutex<BTreeMap<String, (u16, Vec<u8>)>>,
        /// The permissions a request takes, by method and path.
        permissions: Mutex<BTreeMap<String, String>>,
        /// What an answer says of the limits, by method and path.
        limits: Mutex<BTreeMap<String, Limits>>,
        /// Every request, writes with their body.
        asked: Mutex<Vec<String>>,
    }

    impl Fake {
        /// A GitHub answering GETs of these paths with these bodies. Any
        /// other GET is a 404, and every write works.
        pub fn new(gets: &[(&str, Value)]) -> Arc<Self> {
            let fake = Arc::new(Self::default());
            for (path, body) in gets {
                fake.answer("GET", path, 200, body);
            }
            fake
        }

        pub fn answer(&self, method: &str, path: &str, status: u16, body: &Value) {
            self.put(method, path, status, body.to_string().into_bytes());
        }

        /// Refuses a request, saying `message`.
        pub fn refuse(&self, method: &str, path: &str, status: u16, message: &str) {
            self.answer(method, path, status, &json!({ "message": message }));
        }

        /// Refuses a request as one too many, with what its headers say.
        pub fn limit(&self, method: &str, path: &str, limits: Limits) {
            let message = "You have exceeded a secondary rate limit. Please wait a few minutes.";
            self.refuse(method, path, 403, message);
            let key = format!("{method} {path}");
            self.limits.lock().unwrap().insert(key, limits);
        }

        /// Gives `other` this one's answers, in place of its own.
        pub fn answers_to(&self, other: &Self) {
            let answers = self.answers.lock().unwrap().clone();
            *other.answers.lock().unwrap() = answers;
            other.limits.lock().unwrap().clear();
        }

        /// Refuses a read as beyond the token, for want of `permissions`.
        pub fn beyond_token(&self, path: &str, permissions: &str) {
            let message = "Resource not accessible by personal access token";
            self.refuse("GET", path, 403, message);
            let key = format!("GET {path}");
            let mut takes = self.permissions.lock().unwrap();
            takes.insert(key, permissions.to_owned());
        }

        /// Gives `repo`'s default branch these files.
        pub fn files(&self, repo: &str, files: &[(&str, &str)]) {
            let mut tree = Vec::new();
            for (path, text) in files {
                for (i, _) in path.match_indices('/') {
                    tree.push(json!({ "path": path[..i], "mode": "040000", "sha": "d" }));
                }
                let sha = format!("{}-{}", path.replace('/', "-"), text.len());
                tree.push(json!({ "path": path, "mode": "100644", "sha": sha }));
                let blob = format!("repos/{repo}/git/blobs/{sha}");
                self.put("GET", &blob, 200, (*text).into());
            }
            self.answer(
                "GET",
                &format!("repos/{repo}/git/trees/HEAD?recursive=1"),
                200,
                &json!({ "tree": tree, "truncated": false }),
            );
        }

        fn put(&self, method: &str, path: &str, status: u16, body: Vec<u8>) {
            let key = format!("{method} {path}");
            self.answers.lock().unwrap().insert(key, (status, body));
        }

        /// Takes the requests made since the last time.
        pub fn asked(&self) -> Vec<String> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }

        /// Takes the requests made since the last time, and gives the writes.
        pub fn written(&self) -> Vec<String> {
            let mut asked = self.asked();
            asked.retain(|a| !a.starts_with("GET "));
            asked
        }

        pub fn gh(self: &Arc<Self>) -> Gh {
            Gh::with(Box::new(Arc::clone(self)), None)
        }
    }

    impl Http for Arc<Fake> {
        fn send(&self, request: &Request) -> Result<Response> {
            let key = format!("{} {}", request.method, request.path);
            let body = request.body.map(|body| format!(" {body}"));
            let asked = format!("{key}{}", body.unwrap_or_default());
            self.asked.lock().unwrap().push(asked);
            let answers = self.answers.lock().unwrap();
            let (status, body) = match answers.get(&key) {
                Some(answer) => answer.clone(),
                None if request.method == "GET" => (404, br#"{"message": "Not Found"}"#.to_vec()),
                None => (204, Vec::new()),
            };
            drop(answers);
            let permissions = self.permissions.lock().unwrap().get(&key).cloned();
            let limits = self.limits.lock().unwrap().get(&key).copied();
            let limits = limits.unwrap_or_default();
            let etag = (status == 200).then(|| format!("\"{}\"", String::from_utf8_lossy(&body)));
            if etag.is_some() && etag.as_deref() == request.etag {
                return Ok(Response {
                    status: 304,
                    etag,
                    permissions,
                    limits,
                    body: Vec::new(),
                });
            }
            Ok(Response {
                status,
                etag,
                permissions,
                limits,
                body,
            })
        }

        fn set_secret(&self, repo: &str, name: &str, value: &[u8]) -> Result<()> {
            let value = String::from_utf8_lossy(value);
            let secret = format!("SECRET {repo} {name}={value:?}");
            self.asked.lock().unwrap().push(secret);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers one request with `response`, and gives what was asked.
    fn exchange(response: &'static str, ask: impl FnOnce(&str)) -> String {
        use std::io::Read as _;
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let asked = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let (mut text, mut buffer) = (Vec::new(), [0; 4096]);
            while let Ok(n @ 1..) = stream.read(&mut buffer) {
                text.extend_from_slice(&buffer[..n]);
            }
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8(text).unwrap().to_ascii_lowercase()
        });
        ask(&url);
        asked.join().unwrap()
    }

    fn send(api: &str, method: &str, path: &str, etag: Option<&str>) -> Response {
        let mut network = Network::new("s3cret".to_owned());
        api.clone_into(&mut network.api);
        network
            .send(&Request {
                method,
                path,
                accept: "application/json",
                etag,
                body: None,
            })
            .unwrap()
    }

    #[test]
    fn asks_github_signed_in_and_whether_an_answer_holds() {
        let asked = exchange("HTTP/1.1 304 Not Modified\r\nETag: \"1\"\r\n\r\n", |api| {
            let response = send(api, "GET", "repos/me/app", Some("\"1\""));
            assert_eq!((response.status, response.body.len()), (304, 0));
            assert_eq!(response.etag.as_deref(), Some("\"1\""));
        });
        assert!(
            asked.starts_with("get /repos/me/app http/1.1\r\n"),
            "{asked}"
        );
        assert!(
            asked.contains("authorization: bearer s3cret\r\n"),
            "{asked}"
        );
        assert!(asked.contains("if-none-match: \"1\"\r\n"), "{asked}");
    }

    #[test]
    fn a_put_of_nothing_says_so() {
        // GitHub refuses one without a length.
        let asked = exchange("HTTP/1.1 204 No Content\r\n\r\n", |api| {
            assert_eq!(send(api, "PUT", "alerts", None).status, 204);
        });
        assert!(asked.contains("content-length: 0\r\n"), "{asked}");
    }

    #[test]
    fn the_token_goes_to_github_alone() {
        let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        let asked = exchange(response, |url| {
            let response = send("http://unused/", "GET", &format!("{url}crates/a"), None);
            assert_eq!(response.body, b"{}");
        });
        assert!(asked.starts_with("get /crates/a "), "{asked}");
        assert!(!asked.contains("authorization"), "{asked}");
        assert!(!asked.contains("s3cret"), "{asked}");
    }

    fn refusal(status: u16, body: &str) -> anyhow::Error {
        let request = Request {
            method: "POST",
            path: "repos/me/app/pulls",
            accept: "",
            etag: None,
            body: None,
        };
        let response = Response {
            status,
            etag: None,
            permissions: None,
            limits: Limits::default(),
            body: body.into(),
        };
        Refusal::new(&request, &response).into()
    }

    const SECONDARY: &str = r#"{"message": "You have exceeded a secondary rate limit. Please wait a few minutes before you try again."}"#;

    #[test]
    fn knows_a_limit_and_when_it_ends() {
        let until = |status, retry_after, remaining, reset, body: &str| {
            let response = Response {
                status,
                etag: None,
                permissions: None,
                limits: Limits {
                    retry_after,
                    remaining,
                    reset,
                },
                body: body.into(),
            };
            Limit::of_answer(&response, 1000).map(|limit| limit.until)
        };
        let forbidden = r#"{"message": "Forbidden"}"#;
        // In the order GitHub's docs give: the seconds it names, the time it
        // names once none are left, or else a minute.
        let reset = Some(5000);
        assert_eq!(until(403, Some(30), Some(0), reset, SECONDARY), Some(1030));
        assert_eq!(until(429, None, Some(0), reset, forbidden), Some(5000));
        assert_eq!(until(403, None, Some(0), reset, forbidden), Some(5000));
        assert_eq!(until(403, None, Some(9), reset, SECONDARY), Some(1060));
        assert_eq!(until(429, None, Some(9), reset, "<html>"), Some(1060));
        // Any other refusal is one request's alone, and a yes is no limit,
        // though it was the last.
        assert_eq!(until(403, None, Some(9), reset, forbidden), None);
        assert_eq!(until(404, None, Some(0), reset, forbidden), None);
        assert_eq!(until(200, None, Some(0), reset, "{}"), None);
    }

    #[test]
    fn a_limit_says_until_when_and_why() {
        let limit = Limit::new(
            10 * 3600 + 31 * 60 + 5,
            "API rate limit exceeded for user ID 1. If you reach out to GitHub Support for help, please include the request ID.",
        );
        assert_eq!(
            limit.to_string(),
            "GitHub takes no more requests until 10:32 UTC: API rate limit exceeded for user ID 1"
        );
    }

    #[test]
    fn knows_a_limit_from_what_git_and_gh_print() {
        for text in [
            "remote: x\nfatal: unable to access 'https://github.com/me/app.git/': The requested URL returned error: 429",
            "HTTP 403: API rate limit exceeded for user ID 1. (https://api.github.com/graphql)",
            "GraphQL: API rate limit already exceeded for user ID 1.",
            "HTTP 429: Too Many Requests (https://api.github.com/graphql)",
        ] {
            let err = failure(text.as_bytes()).context("listing repos");
            let limit = Limit::of(&err).expect(text);
            assert!(!limit.message.contains('\n'), "{limit}");
        }
        let err = failure(b"fatal: couldn't find remote ref fix\n");
        assert!(Limit::of(&err).is_none());
        assert_eq!(err.to_string(), "fatal: couldn't find remote ref fix");
    }

    #[test]
    fn reads_what_the_headers_say_of_the_limits() {
        let response = "HTTP/1.1 403 Forbidden\r\nRetry-After: 60\r\nX-RateLimit-Remaining: 0\r\n\
                        X-RateLimit-Reset: 1798000000\r\nContent-Length: 2\r\n\r\n{}";
        exchange(response, |api| {
            let limits = send(api, "GET", "repos/me/app", None).limits;
            assert_eq!(limits.retry_after, Some(60));
            assert_eq!(limits.remaining, Some(0));
            assert_eq!(limits.reset, Some(1_798_000_000));
        });
    }

    #[test]
    fn refusals_say_what_github_said() {
        let err = refusal(
            422,
            r#"{"message": "Validation Failed", "errors": [{"message": "No commits between main and x"}]}"#,
        );
        assert_eq!(
            err.to_string(),
            "POST repos/me/app/pulls: Validation Failed: No commits between main and x (HTTP 422)"
        );
        assert!(says(&err, "No commits between"));
        assert!(!not_found(&err));

        let html = refusal(502, "<html>").context("opening the PR");
        assert_eq!(
            format!("{html:#}"),
            "opening the PR: POST repos/me/app/pulls: refused (HTTP 502)"
        );
    }

    #[test]
    fn knows_what_is_beyond_a_token() {
        let token = r#"{"message": "Resource not accessible by personal access token"}"#;
        let app = r#"{"message": "Resource not accessible by integration"}"#;
        let limit = r#"{"message": "API rate limit exceeded"}"#;
        let beyond = |status, body| {
            let err = refusal(status, body);
            Refusal::of(&err).unwrap().beyond_token()
        };
        assert!(beyond(403, token));
        assert!(beyond(403, app));
        assert!(!beyond(403, limit));
        assert!(!beyond(404, token));

        let err = refusal(403, token);
        let other = Refusal::of(&err).unwrap().of_read("repos/me/lib/pulls");
        assert_eq!(other.request, "GET repos/me/lib/pulls");
        assert!(other.beyond_token());
    }

    #[test]
    fn knows_a_refusal_through_its_context() {
        let err = refusal(404, r#"{"message": "Not Found"}"#).context("reading the release");
        assert!(not_found(&err));
        assert!(!not_found(&anyhow::anyhow!("Not Found (HTTP 404)")));
    }

    #[test]
    fn escapes_what_a_url_cant_hold() {
        assert_eq!(
            escape("repos/me/app/environments/my env"),
            "repos/me/app/environments/my%20env"
        );
        let query = "search/issues?q=user:me+-label:%22a+b%22&page=1";
        assert_eq!(escape(query), query);
    }
}
