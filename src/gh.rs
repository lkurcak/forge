use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::cache::Cache;
use crate::http::{Http, Network, Refusal, Request, Response, not_found, says};

/// The default branch's last commit.
const HEAD: &str = "HEAD";

/// A repository, as `forge init` sees it.
pub struct RepoSummary {
    pub name: String,
    pub public: bool,
    pub language: Option<String>,
}

/// A PR of one commit, for [`Gh::open_pr`].
pub struct NewPr<'a> {
    /// `owner/name`.
    pub repo: &'a str,
    /// The branch it merges into.
    pub base: &'a str,
    /// The commit it builds on.
    pub parent: &'a str,
    /// The branch it comes from, made for it.
    pub branch: &'a str,
    /// Each file's path and new contents, as text.
    pub files: &'a [(&'a str, &'a str)],
    /// Also the commit's message.
    pub title: &'a str,
    pub body: &'a str,
    /// A commit status to set on the commit before the PR opens, for checks
    /// that passed somewhere other than CI.
    pub status: Option<Status<'a>>,
}

/// A successful commit status: what passed, under what name.
pub struct Status<'a> {
    /// The name the PR's checks list it under, like `forge/deps`.
    pub context: &'a str,
    pub description: &'a str,
}

/// What a read asks for: JSON, or a file as it is.
const JSON: &str = "application/vnd.github+json";
const RAW: &str = "application/vnd.github.raw";

/// The GitHub API, as a specific account.
///
/// Reads go through a cache on disk: GitHub is asked whether the answer from
/// last time still holds, and only blobs aren't asked for again. What
/// the API doesn't do alone (encrypting secrets, auto-merge, git) goes
/// through the `gh` CLI, which also keeps the token.
pub struct Gh {
    token: String,
    http: Box<dyn Http>,
    cache: Option<Cache>,
    /// The files of each repo read so far, by repo and ref. A run sees a repo
    /// as it was when it first looked.
    trees: Mutex<HashMap<(String, String), Arc<Tree>>>,
}

/// Every file and directory of a repo at one commit.
#[derive(Default)]
struct Tree {
    /// Mode and SHA by path.
    entries: BTreeMap<String, (String, String)>,
    /// GitHub leaves some out past 100,000 of them.
    truncated: bool,
}

/// What a directory holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    /// A symlink or a submodule.
    Other,
}

impl Kind {
    /// From a git tree's mode.
    fn of(mode: &str) -> Self {
        match mode {
            "100644" | "100755" => Self::File,
            "040000" => Self::Dir,
            _ => Self::Other,
        }
    }
}

impl Tree {
    /// The names and kinds of what's right in directory `path`, or `None` if
    /// there's no such directory.
    fn children(&self, path: &str) -> Option<Vec<(String, Kind)>> {
        let (mode, _) = self.entries.get(path)?;
        if Kind::of(mode) != Kind::Dir {
            return None;
        }
        let prefix = format!("{path}/");
        Some(
            self.entries
                .range(prefix.clone()..)
                .map_while(|(p, (mode, _))| Some((p.strip_prefix(&prefix)?, mode)))
                .filter(|(name, _)| !name.contains('/'))
                .map(|(name, mode)| (name.to_owned(), Kind::of(mode)))
                .collect(),
        )
    }
}

impl Gh {
    /// Uses `GH_TOKEN` if set, otherwise the token gh holds for `owner`,
    /// otherwise (for an organization, say) the active gh account's.
    ///
    /// Asking for the owner's account first means forge works even when the
    /// active gh account is a different one.
    pub fn new(owner: &str) -> Result<Self> {
        let token = Self::find_token(owner)?;
        let cache = crate::forge_cache().ok();
        Ok(Self {
            http: Box::new(Network::new(token.clone())),
            token,
            cache: cache.map(|dir| Cache::open(dir.join("api"))),
            trees: Mutex::default(),
        })
    }

    #[cfg(test)]
    pub fn with(http: Box<dyn Http>, cache: Option<Cache>) -> Self {
        Self {
            token: String::new(),
            http,
            cache,
            trees: Mutex::default(),
        }
    }

    fn find_token(owner: &str) -> Result<String> {
        if let Ok(token) = std::env::var("GH_TOKEN") {
            return Ok(token);
        }
        let token = |user: Option<&str>| -> Result<Option<String>> {
            let mut cmd = Command::new("gh");
            cmd.args(["auth", "token", "--hostname", "github.com"]);
            if let Some(user) = user {
                cmd.args(["--user", user]);
            }
            let out = cmd.output().context("running gh")?;
            Ok(out
                .status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned()))
        };
        match token(Some(owner))?.or(token(None)?) {
            Some(token) => Ok(token),
            None => bail!("gh isn't signed in; run `gh auth login`"),
        }
    }

    /// GETs `path` of the API, or a whole URL elsewhere.
    pub fn get(&self, path: &str) -> Result<Value> {
        parse("GET", path, &self.read(path, JSON)?)
    }

    pub fn api(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let request = Request {
            method,
            path,
            accept: JSON,
            etag: None,
            body,
        };
        parse(method, path, &self.ask(&request)?.body)
    }

    /// Sends `request`, with any answer but a yes, or a 304 to its `etag`, as
    /// an error: a [`Refusal`].
    fn ask(&self, request: &Request) -> Result<Response> {
        let response = self.http.send(request)?;
        match response.status {
            200..300 => Ok(response),
            304 if request.etag.is_some() => Ok(response),
            _ => Err(Refusal::new(request, &response).into()),
        }
    }

    /// GETs `path`, from the cache if GitHub says that still holds.
    fn read(&self, path: &str, accept: &str) -> Result<Vec<u8>> {
        let key = format!("{path} {accept}");
        let cached = self.cache.as_ref().and_then(|c| c.get(&key));
        let request = Request {
            method: "GET",
            path,
            accept,
            etag: cached.as_ref().map(|c| c.etag.as_str()),
            body: None,
        };
        let response = self.ask(&request)?;
        if response.status == 304
            && let Some(cached) = cached
        {
            return Ok(cached.body);
        }
        if let (Some(cache), Some(etag)) = (&self.cache, &response.etag) {
            cache.put(&key, etag, &response.body);
        }
        Ok(response.body)
    }

    /// Reads the blob `sha` of `repo`: from the cache without asking, if it's
    /// there, since a blob never changes and is the same to everyone.
    fn blob(&self, repo: &str, sha: &str) -> Result<Vec<u8>> {
        let path = format!("repos/{repo}/git/blobs/{sha}");
        if let Some(cached) = self.cache.as_ref().and_then(|c| c.get(&path)) {
            return Ok(cached.body);
        }
        let request = Request {
            method: "GET",
            path: &path,
            accept: RAW,
            etag: None,
            body: None,
        };
        let response = self.ask(&request)?;
        if let Some(cache) = &self.cache {
            cache.put(&path, "", &response.body);
        }
        Ok(response.body)
    }

    /// `repo`'s files at `git_ref`, none if there's no such repo or ref.
    fn tree(&self, repo: &str, git_ref: &str) -> Result<Arc<Tree>> {
        let key = (repo.to_owned(), git_ref.to_owned());
        let trees = || self.trees.lock().expect("no panic while locked");
        if let Some(tree) = trees().get(&key) {
            return Ok(Arc::clone(tree));
        }
        let tree = match self.get(&format!("repos/{repo}/git/trees/{git_ref}?recursive=1")) {
            Ok(found) => Tree {
                entries: found["tree"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| {
                        let text = |key: &str| Some(e[key].as_str()?.to_owned());
                        Some((text("path")?, (text("mode")?, text("sha")?)))
                    })
                    .collect(),
                truncated: found["truncated"] == true,
            },
            // 409 is a repo without a commit.
            Err(err) if Refusal::of(&err).is_some_and(|r| matches!(r.status, 404 | 409)) => {
                Tree::default()
            }
            Err(err) => return Err(err),
        };
        let tree = Arc::new(tree);
        trees().insert(key, Arc::clone(&tree));
        Ok(tree)
    }

    /// A file's contents at `git_ref` (the default branch if `None`), or
    /// `None` if it doesn't exist there.
    pub fn file(&self, repo: &str, path: &str, git_ref: Option<&str>) -> Result<Option<String>> {
        let git_ref = git_ref.unwrap_or(HEAD);
        let tree = self.tree(repo, git_ref)?;
        let bytes = match tree.entries.get(path) {
            Some((mode, sha)) if Kind::of(mode) == Kind::File => self.blob(repo, sha)?,
            None if !tree.truncated => return Ok(None),
            Some((mode, _)) if Kind::of(mode) == Kind::Dir => return Ok(None),
            // Left out of the tree, or a symlink, which this one follows.
            _ => match self.read(&format!("repos/{repo}/contents/{path}?ref={git_ref}"), RAW) {
                Err(err) if not_found(&err) => return Ok(None),
                found => found?,
            },
        };
        Ok(Some(String::from_utf8(bytes)?))
    }

    /// The names of the files in a directory of `repo`'s default branch, or
    /// `None` if it doesn't exist.
    pub fn dir(&self, repo: &str, path: &str) -> Result<Option<Vec<String>>> {
        self.children(repo, path, Kind::File)
    }

    /// The names of the directories in a directory of `repo`'s default
    /// branch, or `None` if it doesn't exist.
    pub fn subdirs(&self, repo: &str, path: &str) -> Result<Option<Vec<String>>> {
        self.children(repo, path, Kind::Dir)
    }

    fn children(&self, repo: &str, path: &str, kind: Kind) -> Result<Option<Vec<String>>> {
        let tree = self.tree(repo, HEAD)?;
        let children = if tree.truncated {
            match self.get(&format!("repos/{repo}/contents/{path}")) {
                Ok(entries) => entries.as_array().map(|entries| {
                    entries
                        .iter()
                        .filter_map(|e| {
                            let kind = match e["type"].as_str()? {
                                "file" => Kind::File,
                                "dir" => Kind::Dir,
                                _ => Kind::Other,
                            };
                            Some((e["name"].as_str()?.to_owned(), kind))
                        })
                        .collect()
                }),
                Err(err) if not_found(&err) => None,
                Err(err) => return Err(err),
            }
        } else {
            tree.children(path)
        };
        Ok(children.map(|children| {
            children
                .into_iter()
                .filter(|(_, k)| *k == kind)
                .map(|(name, _)| name)
                .collect()
        }))
    }

    /// The URL of the open PR from `branch` of `repo` (`owner/name`), if
    /// there's one.
    pub fn open_pr_from(&self, repo: &str, branch: &str) -> Result<Option<String>> {
        let owner = repo.split('/').next().unwrap_or(repo);
        let open = self.get(&format!(
            "repos/{repo}/pulls?state=open&head={owner}:{branch}"
        ))?;
        Ok(open
            .as_array()
            .and_then(|prs| prs.first())
            .and_then(|pr| pr["html_url"].as_str())
            .map(str::to_owned))
    }

    /// Commits `pr.files` on top of `pr.parent` through the git data API,
    /// which takes files as text, sets `pr.status` on the commit, puts it on
    /// `pr.branch`, and opens the PR. A branch of that name left from a PR
    /// closed unmerged is moved. Gives the PR's URL.
    pub fn open_pr(&self, pr: &NewPr) -> Result<String> {
        let repo = pr.repo;
        let mut files = Vec::new();
        for (path, content) in pr.files {
            let blob = self.api(
                "POST",
                &format!("repos/{repo}/git/blobs"),
                Some(&json!({ "content": content, "encoding": "utf-8" })),
            )?;
            files.push(
                json!({ "path": path, "mode": "100644", "type": "blob", "sha": blob["sha"] }),
            );
        }
        let tree = &self.get(&format!("repos/{repo}/git/commits/{}", pr.parent))?["tree"]["sha"];
        let tree = self.api(
            "POST",
            &format!("repos/{repo}/git/trees"),
            Some(&json!({ "base_tree": tree, "tree": files })),
        )?;
        let commit = self.api(
            "POST",
            &format!("repos/{repo}/git/commits"),
            Some(&json!({ "message": pr.title, "tree": tree["sha"], "parents": [pr.parent] })),
        )?;
        let sha = commit["sha"].as_str().context("no commit SHA")?;
        if let Some(status) = &pr.status {
            self.api(
                "POST",
                &format!("repos/{repo}/statuses/{sha}"),
                Some(&json!({
                    "state": "success",
                    "context": status.context,
                    "description": status.description,
                })),
            )?;
        }
        let created = self.api(
            "POST",
            &format!("repos/{repo}/git/refs"),
            Some(&json!({ "ref": format!("refs/heads/{}", pr.branch), "sha": sha })),
        );
        match created {
            Err(err) if says(&err, "Reference already exists") => {
                self.api(
                    "PATCH",
                    &format!("repos/{repo}/git/refs/heads/{}", pr.branch),
                    Some(&json!({ "sha": sha, "force": true })),
                )?;
            }
            result => {
                result?;
            }
        }
        let opened = self.api(
            "POST",
            &format!("repos/{repo}/pulls"),
            Some(
                &json!({ "title": pr.title, "head": pr.branch, "base": pr.base, "body": pr.body }),
            ),
        )?;
        Ok(opened["html_url"].as_str().context("no PR URL")?.to_owned())
    }

    /// Runs git in `dir`, signed in to GitHub over HTTPS with this token
    /// (through gh, so the token never lands in a file). Gives its stdout.
    pub fn git(&self, dir: &Path, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .args(["-c", "credential.helper="])
            .args(["-c", "credential.helper=!gh auth git-credential"])
            .args(args)
            .current_dir(dir)
            .env("GH_TOKEN", &self.token)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .context("running git")?;
        if !out.status.success() {
            bail!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Turns on auto-merge (squash) for the PR at `url`: it merges once its
    /// required checks pass.
    pub fn auto_merge(&self, url: &str) -> Result<()> {
        let out = Command::new("gh")
            .args(["pr", "merge", url, "--auto", "--squash"])
            .env("GH_TOKEN", &self.token)
            .output()
            .context("running gh")?;
        if !out.status.success() {
            bail!(
                "turning on auto-merge for {url}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Sets an Actions secret.
    pub fn set_secret(&self, repo: &str, name: &str, value: &[u8]) -> Result<()> {
        self.http.set_secret(repo, name, value)
    }

    /// The account gh is signed in as.
    pub fn active_user() -> Result<String> {
        let out = Command::new("gh")
            .args(["api", "user", "--jq", ".login"])
            .output()
            .context("running gh")?;
        if !out.status.success() {
            bail!(
                "gh isn't signed in; run `gh auth login`\n{}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    /// Non-fork, non-archived repositories owned by `owner`, with whether
    /// each is public and its main language.
    pub fn source_repo_summaries(&self, owner: &str) -> Result<Vec<RepoSummary>> {
        let out = Command::new("gh")
            .args(["repo", "list", owner, "--source", "--no-archived"])
            .args([
                "--limit",
                "1000",
                "--json",
                "name,visibility,primaryLanguage",
            ])
            .env("GH_TOKEN", &self.token)
            .output()
            .context("running gh")?;
        if !out.status.success() {
            bail!(
                "listing repos: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let repos: Vec<Value> = serde_json::from_slice(&out.stdout)?;
        Ok(repos
            .iter()
            .filter_map(|repo| {
                Some(RepoSummary {
                    name: repo["name"].as_str()?.to_owned(),
                    public: repo["visibility"] == "PUBLIC",
                    language: repo["primaryLanguage"]["name"].as_str().map(str::to_owned),
                })
            })
            .collect())
    }

    /// Non-fork, non-archived repositories owned by `owner`.
    pub fn source_repos(&self, owner: &str) -> Result<Vec<String>> {
        let out = Command::new("gh")
            .args([
                "repo",
                "list",
                owner,
                "--source",
                "--no-archived",
                "--limit",
                "1000",
            ])
            .args(["--json", "name", "--jq", ".[].name"])
            .env("GH_TOKEN", &self.token)
            .output()
            .context("running gh")?;
        if !out.status.success() {
            bail!(
                "listing repos: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8(out.stdout)?
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

/// The JSON in a response's body; nothing, as a 204 has, is null.
fn parse(method: &str, path: &str, body: &[u8]) -> Result<Value> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(body).with_context(|| format!("{method} {path}: unexpected response"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::http::fake::Fake;

    /// A cache of its own for a test, gone with it.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!("forge-gh-{name}-{}", std::process::id())))
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A run of forge with the cache in `dir`.
    fn run(fake: &Arc<Fake>, dir: &Dir) -> Gh {
        Gh::with(Box::new(Arc::clone(fake)), Some(Cache::open(dir.0.clone())))
    }

    #[test]
    fn asks_again_but_reads_the_cache_while_it_holds() {
        let dir = Dir::new("etag");
        let fake = Fake::new(&[("repos/me/app", json!({ "private": true }))]);
        for _ in 0..2 {
            let app = run(&fake, &dir).get("repos/me/app").unwrap();
            assert_eq!(app["private"], true);
            // Asked both times: only GitHub knows whether it changed.
            assert_eq!(fake.asked(), ["GET repos/me/app"]);
        }
        fake.answer("GET", "repos/me/app", 200, &json!({ "private": false }));
        for _ in 0..2 {
            let app = run(&fake, &dir).get("repos/me/app").unwrap();
            assert_eq!(app["private"], false);
        }
        // What's cached is no answer once GitHub refuses.
        fake.refuse("GET", "repos/me/app", 403, "Forbidden");
        assert!(run(&fake, &dir).get("repos/me/app").is_err());
    }

    #[test]
    fn reads_files_through_one_tree() {
        let dir = Dir::new("tree");
        let fake = Fake::new(&[]);
        fake.files(
            "me/app",
            &[
                (".github/workflows/ci.yml", "on: push"),
                ("Cargo.toml", "[workspace]"),
                ("crates/a/Cargo.toml", "[package]"),
                ("crates/b.txt", "b"),
            ],
        );
        let gh = run(&fake, &dir);
        let file = |path: &str| gh.file("me/app", path, None).unwrap();
        assert_eq!(file("Cargo.toml").as_deref(), Some("[workspace]"));
        assert_eq!(file(".github/workflows/t.yml"), None);
        assert_eq!(file("crates"), None);
        let some = |names: &[&str]| Some(names.iter().map(ToString::to_string).collect());
        assert_eq!(
            gh.dir("me/app", ".github/workflows").unwrap(),
            some(&["ci.yml"])
        );
        assert_eq!(gh.dir("me/app", "crates").unwrap(), some(&["b.txt"]));
        assert_eq!(gh.subdirs("me/app", "crates").unwrap(), some(&["a"]));
        assert_eq!(gh.dir("me/app", "nope").unwrap(), None);
        assert_eq!(
            fake.asked(),
            [
                "GET repos/me/app/git/trees/HEAD?recursive=1",
                "GET repos/me/app/git/blobs/Cargo.toml-11"
            ]
        );

        // The next run asks for the tree again, but a blob never changes.
        run(&fake, &dir).file("me/app", "Cargo.toml", None).unwrap();
        assert_eq!(
            fake.asked(),
            ["GET repos/me/app/git/trees/HEAD?recursive=1"]
        );
    }

    #[test]
    fn a_repo_that_is_empty_or_missing_has_no_files() {
        let fake = Fake::new(&[]);
        let tree = "repos/me/new/git/trees/HEAD?recursive=1";
        fake.refuse("GET", tree, 409, "Git Repository is empty.");
        assert_eq!(fake.gh().file("me/new", "a", None).unwrap(), None);
        assert_eq!(fake.gh().file("me/gone", "a", None).unwrap(), None);
        fake.refuse("GET", tree, 403, "Resource not accessible");
        assert!(fake.gh().file("me/new", "a", None).is_err());
    }

    #[test]
    fn asks_for_what_a_tree_leaves_out() {
        let fake = Fake::new(&[
            (
                "repos/me/big/git/trees/HEAD?recursive=1",
                json!({ "truncated": true, "tree": [] }),
            ),
            ("repos/me/big/contents/a?ref=HEAD", json!("text")),
            (
                "repos/me/big/contents/dir",
                json!([{ "name": "b", "type": "file" }, { "name": "c", "type": "dir" }]),
            ),
        ]);
        let gh = fake.gh();
        assert_eq!(
            gh.file("me/big", "a", None).unwrap().as_deref(),
            Some("\"text\"")
        );
        assert_eq!(gh.file("me/big", "nope", None).unwrap(), None);
        assert_eq!(gh.dir("me/big", "dir").unwrap().unwrap(), ["b"]);
        assert_eq!(gh.subdirs("me/big", "dir").unwrap().unwrap(), ["c"]);
        assert_eq!(gh.dir("me/big", "nope").unwrap(), None);
    }

    #[test]
    fn a_branch_left_from_a_closed_pr_is_moved() {
        let fake = Fake::new(&[(
            "repos/me/app/git/commits/base",
            json!({ "tree": { "sha": "t0" } }),
        )]);
        for (path, answer) in [
            ("blobs", json!({ "sha": "b1" })),
            ("trees", json!({ "sha": "t1" })),
            ("commits", json!({ "sha": "c1" })),
        ] {
            fake.answer("POST", &format!("repos/me/app/git/{path}"), 201, &answer);
        }
        let refs = "repos/me/app/git/refs";
        fake.refuse("POST", refs, 422, "Reference already exists");
        let url = json!({ "html_url": "https://github.com/me/app/pull/1" });
        fake.answer("POST", "repos/me/app/pulls", 201, &url);
        let pr = NewPr {
            repo: "me/app",
            base: "main",
            parent: "base",
            branch: "forge/deps",
            files: &[("Cargo.lock", "new")],
            title: "t",
            body: "b",
            status: None,
        };
        assert_eq!(
            fake.gh().open_pr(&pr).unwrap(),
            "https://github.com/me/app/pull/1"
        );
        assert!(fake.asked().contains(
            &r#"PATCH repos/me/app/git/refs/heads/forge/deps {"force":true,"sha":"c1"}"#.to_owned()
        ));

        // Any other refusal is one.
        fake.refuse("POST", refs, 422, "Reference name is not valid");
        let err = fake.gh().open_pr(&pr).unwrap_err();
        assert!(err.to_string().contains("not valid"), "{err}");
    }
}
