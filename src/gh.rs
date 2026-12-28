use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::cache::Cache;
use crate::days;
use crate::http::{Http, Limit, Network, Refusal, Request, Response, failure, not_found, says};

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
///
/// A read GitHub refuses as beyond the token can't be cached, and counts
/// against the rate limit each time. But in a user's repos a token is allowed
/// the same in every one it's for, so what one repo's answer says of the
/// others isn't asked of them: see [`Reads`]. What was refused is kept, for a
/// run to say once ([`Gh::unread`]), and the error says so ([`BeyondToken`]).
///
/// GitHub is asked for one thing at a time, git's and gh's requests included
/// (which takes three minutes for a check of 46 repos, not 14 seconds), and
/// for nothing more once it has refused one for a [`Limit`]: what's asked
/// for after that gets the same error. A command looks at [`Gh::limit`] to
/// stop there.
pub struct Gh {
    token: String,
    http: Box<dyn Http>,
    cache: Option<Cache>,
    /// The limit GitHub refused a request for, if it has. Locked while it
    /// answers one, so that the next waits for it.
    limit: Mutex<Option<Limit>>,
    /// Whether each of a user's repos read so far is private, by
    /// `owner/name`. Not an organization's: there what a member's token may
    /// do differs with their role, repo by repo.
    private: Mutex<HashMap<String, bool>>,
    /// What the token met of each kind of thing asked for so far.
    kinds: Mutex<HashMap<String, Arc<Reads>>>,
    /// The files of each repo read so far, by repo and ref. A run sees a repo
    /// as it was when it first looked.
    trees: Mutex<HashMap<(String, String), Arc<Tree>>>,
}

/// What the token met of one kind of thing in the repos, like their
/// `actions/permissions`: what a path is after `repos/{owner}/{name}/`,
/// without the query.
#[derive(Default)]
struct Reads {
    /// Whether the token may read it in a user's private repo. One that
    /// answers at all is a repo the token is for, so the first one's answer
    /// is every one's.
    private: Mutex<Reach>,
    /// Whether it may in a public repo, where that follows from one's answer:
    /// once a private repo's was refused. Till then a public repo's refusal
    /// may be its own, as GitHub also answers a token that isn't for it, with
    /// what anyone may read.
    public: Mutex<Reach>,
    met: Mutex<Met>,
}

/// Whether the token may read a kind of thing in a class of repos.
#[derive(Default)]
enum Reach {
    /// Nothing has had an answer yet.
    #[default]
    Unknown,
    Allowed,
    /// How GitHub refused the first read.
    Refused(Refusal),
}

/// The answers about a kind of thing so far.
#[derive(Default)]
struct Met {
    /// Whether GitHub let the token have any repo's.
    read: bool,
    /// The repos (`owner/name`) whose it refused the token.
    refused: BTreeSet<String>,
    /// The permissions GitHub said reading it takes.
    needs: Option<String>,
}

/// A kind of thing GitHub refused the token, so that it went unread.
#[derive(Debug, PartialEq, Eq)]
pub struct Unread {
    /// What a repo's path is after its name, like `actions/permissions`, or
    /// the part of an answer GitHub left out.
    pub what: String,
    /// The permissions GitHub says reading it takes, where it says.
    pub needs: Option<String>,
    /// The repos (their names) that refused it, where another repo's was
    /// read. None where no repo's was: then it's the token's lack, not theirs.
    pub only_in: Vec<String>,
}

/// What an error says on top of the [`Refusal`], where [`Gh`] keeps it for
/// [`Gh::unread`].
#[derive(Debug)]
pub struct BeyondToken;

impl fmt::Display for BeyondToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the token may not read this")
    }
}

/// Whether `err` is a read GitHub refused as beyond the token, which [`Gh`]
/// has kept.
pub fn beyond_token(err: &anyhow::Error) -> bool {
    err.downcast_ref::<BeyondToken>().is_some()
}

/// The repo (`owner/name`) and the kind of thing `path` asks of it. `None`
/// for the repo itself, and for what isn't a repo's.
fn of_repo(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("repos/")?;
    let (name, _) = rest.match_indices('/').nth(1)?;
    let kind = &rest[name + 1..];
    let kind = kind.split('?').next().unwrap_or(kind);
    (!kind.is_empty()).then_some((&rest[..name], kind))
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
            limit: Mutex::default(),
            private: Mutex::default(),
            kinds: Mutex::default(),
            trees: Mutex::default(),
        })
    }

    #[cfg(test)]
    pub fn with(http: Box<dyn Http>, cache: Option<Cache>) -> Self {
        Self {
            token: String::new(),
            http,
            cache,
            limit: Mutex::default(),
            private: Mutex::default(),
            kinds: Mutex::default(),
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
    /// an error: a [`Refusal`], or GitHub's [`Limit`].
    fn ask(&self, request: &Request) -> Result<Response> {
        let elsewhere = request.path.contains("://");
        let send = || {
            let response = self.http.send(request)?;
            match response.status {
                200..300 => Ok(response),
                304 if request.etag.is_some() => Ok(response),
                _ => match Limit::of_answer(&response, days::now()) {
                    Some(limit) if !elsewhere => Err(limit.into()),
                    _ => Err(Refusal::new(request, &response).into()),
                },
            }
        };
        if elsewhere {
            send()
        } else {
            self.in_turn(send)
        }
    }

    /// Runs `ask`, which asks GitHub for something, once it has answered the
    /// one before. Not at all if it has refused one for a limit.
    fn in_turn<T>(&self, ask: impl FnOnce() -> Result<T>) -> Result<T> {
        let mut limit = lock(&self.limit);
        if let Some(limit) = &*limit {
            return Err(limit.clone().into());
        }
        let answer = ask();
        if let Err(err) = &answer {
            *limit = Limit::of(err).cloned();
        }
        answer
    }

    /// The limit GitHub refused a request for, if it has: nothing was asked
    /// of it since.
    pub fn limit(&self) -> Option<Limit> {
        lock(&self.limit).clone()
    }

    /// Asks GitHub again, for whoever has waited till the time it named.
    pub fn resume(&self) {
        *lock(&self.limit) = None;
    }

    /// GETs `path`, from the cache if GitHub says that still holds, or not at
    /// all where another repo's answer says GitHub would refuse the token.
    fn read(&self, path: &str, accept: &str) -> Result<Vec<u8>> {
        let Some((repo, what)) = of_repo(path) else {
            let body = self.fetch(path, accept)?;
            self.learn_visibility(path, &body);
            return Ok(body);
        };
        let kind = self.reads(what);
        let private = lock(&self.private).get(repo).copied();
        let answer = match private {
            Some(true) => self.first(&kind.private, path, accept),
            Some(false) if self.private_refused(what) => self.first(&kind.public, path, accept),
            _ => self.fetch(path, accept),
        };
        let mut met = lock(&kind.met);
        match answer.as_ref().map_err(Refusal::of) {
            Err(Some(refusal)) if refusal.beyond_token() => {
                met.refused.insert(repo.to_owned());
                met.needs.clone_from(&refusal.permissions);
                drop(met);
                answer.context(BeyondToken)
            }
            // Any other answer is GitHub's to a token it lets ask.
            Ok(_) | Err(Some(_)) => {
                met.read = true;
                drop(met);
                answer
            }
            Err(None) => answer,
        }
    }

    /// Whether a private repo refused the token `kind`, or what `kind` is
    /// under: only public repos are asked for the policy on their forks'
    /// pull requests, and `actions/permissions` above it tells. Waits for a
    /// private repo's first read, if one is on its way.
    fn private_refused(&self, kind: &str) -> bool {
        std::iter::successors(Some(kind), |k| Some(k.rsplit_once('/')?.0))
            .any(|kind| matches!(*lock(&self.reads(kind).private), Reach::Refused(_)))
    }

    /// What the token met of `kind` so far.
    fn reads(&self, kind: &str) -> Arc<Reads> {
        Arc::clone(lock(&self.kinds).entry(kind.to_owned()).or_default())
    }

    /// Takes whether a user's repo is private from GitHub's answer about it.
    fn learn_visibility(&self, path: &str, body: &[u8]) {
        let repo = path.strip_prefix("repos/").filter(|repo| {
            repo.matches('/').count() == 1 && !repo.ends_with('/') && !repo.contains('?')
        });
        if let Some(repo) = repo
            && let Ok(answer) = serde_json::from_slice::<Value>(body)
            && answer["owner"]["type"] == "User"
            && let Some(private) = answer["private"].as_bool()
        {
            lock(&self.private).insert(repo.to_owned(), private);
        }
    }

    /// GETs `path` for a class of repos that `reach` is of: the class's first
    /// read is made while its others wait, and if GitHub refuses it as
    /// beyond the token, that's their answer too, without asking.
    fn first(&self, reach: &Mutex<Reach>, path: &str, accept: &str) -> Result<Vec<u8>> {
        let mut reach = lock(reach);
        match &*reach {
            Reach::Allowed => {
                drop(reach);
                self.fetch(path, accept)
            }
            Reach::Refused(refusal) => Err(refusal.of_read(path).into()),
            Reach::Unknown => {
                let answer = self.fetch(path, accept);
                match answer.as_ref().map_err(Refusal::of) {
                    Err(Some(refusal)) if refusal.beyond_token() => {
                        *reach = Reach::Refused(refusal.clone());
                    }
                    Ok(_) | Err(Some(_)) => *reach = Reach::Allowed,
                    // No answer at all: the next read of the kind asks.
                    Err(None) => {}
                }
                answer
            }
        }
    }

    /// Notes whether GitHub's answer about the repo at `base` held `part`,
    /// which it leaves out for a token without the permissions `needs`.
    pub fn note_part(&self, base: &str, part: &str, needs: &str, held: bool) {
        let kind = self.reads(part);
        let mut met = lock(&kind.met);
        if held {
            met.read = true;
        } else {
            let repo = base.strip_prefix("repos/").unwrap_or(base);
            met.refused.insert(repo.to_owned());
            met.needs = Some(needs.to_owned());
        }
    }

    /// What GitHub refused the token so far, in order.
    pub fn unread(&self) -> Vec<Unread> {
        let kinds = lock(&self.kinds);
        let mut unread: Vec<Unread> = kinds
            .iter()
            .filter_map(|(what, kind)| {
                let met = lock(&kind.met);
                let name = |repo: &String| repo.rsplit('/').next().unwrap_or(repo).to_owned();
                (!met.refused.is_empty()).then(|| Unread {
                    what: what.clone(),
                    needs: met.needs.clone(),
                    only_in: if met.read {
                        met.refused.iter().map(name).collect()
                    } else {
                        Vec::new()
                    },
                })
            })
            .collect();
        drop(kinds);
        unread.sort_by(|a, b| a.what.cmp(&b.what));
        unread
    }

    /// GETs `path`, from the cache if GitHub says that still holds.
    fn fetch(&self, path: &str, accept: &str) -> Result<Vec<u8>> {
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

    /// The path of every file on `repo`'s default branch, but for those GitHub
    /// leaves out past 100,000.
    pub fn files(&self, repo: &str) -> Result<Vec<String>> {
        let tree = self.tree(repo, HEAD)?;
        Ok(tree
            .entries
            .iter()
            .filter(|(_, (mode, _))| Kind::of(mode) == Kind::File)
            .map(|(path, _)| path.clone())
            .collect())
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
        self.in_turn(|| {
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
                return Err(failure(&out.stderr).context(format!("git {}", args.join(" "))));
            }
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        })
    }

    /// Runs `gh`, with this token. Gives its stdout.
    fn cli(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.in_turn(|| {
            let out = Command::new("gh")
                .args(args)
                .env("GH_TOKEN", &self.token)
                .output()
                .context("running gh")?;
            if !out.status.success() {
                return Err(failure(&out.stderr));
            }
            Ok(out.stdout)
        })
    }

    /// Turns on auto-merge (squash) for the PR at `url`: it merges once its
    /// required checks pass.
    pub fn auto_merge(&self, url: &str) -> Result<()> {
        self.cli(&["pr", "merge", url, "--auto", "--squash"])
            .with_context(|| format!("turning on auto-merge for {url}"))?;
        Ok(())
    }

    /// Sets an Actions secret.
    pub fn set_secret(&self, repo: &str, name: &str, value: &[u8]) -> Result<()> {
        self.in_turn(|| self.http.set_secret(repo, name, value))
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
    pub fn source_repos(&self, owner: &str) -> Result<Vec<RepoSummary>> {
        let fields = "name,visibility,primaryLanguage";
        let list = ["repo", "list", owner, "--source", "--no-archived"];
        let all = ["--limit", "1000", "--json", fields];
        let listed = self.cli(&[&list[..], &all].concat());
        let repos: Vec<Value> = serde_json::from_slice(&listed.context("listing repos")?)?;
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
}

/// Locks what no thread panics while holding.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("no panic while locked")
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::http::Limits;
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

    /// A GitHub with these private and public repos of `me`, a user or an
    /// organization, and a run of forge that has read each.
    fn repos_of(owner: &str, private: &[&str], public: &[&str]) -> (Arc<Fake>, Gh) {
        let fake = Fake::new(&[]);
        let gh = fake.gh();
        for (names, private) in [(private, true), (public, false)] {
            for name in names {
                let repo = format!("repos/me/{name}");
                let answer = json!({ "private": private, "owner": { "type": owner } });
                fake.answer("GET", &repo, 200, &answer);
                gh.get(&repo).unwrap();
            }
        }
        fake.asked();
        (fake, gh)
    }

    fn repos(private: &[&str], public: &[&str]) -> (Arc<Fake>, Gh) {
        repos_of("User", private, public)
    }

    /// The names of the repos asked for `kind` since the last time.
    fn asked_of(fake: &Fake, kind: &str) -> Vec<String> {
        let asked = fake.asked().into_iter().map(|asked| {
            let (repo, asked_kind) = of_repo(asked.strip_prefix("GET ").unwrap()).unwrap();
            assert_eq!(asked_kind, kind);
            repo.strip_prefix("me/").unwrap().to_owned()
        });
        asked.collect()
    }

    const VARIABLES: &str = "actions/variables";
    const ALERTS: &str = "dependabot/alerts";

    /// Whether the token may read `repo`'s `kind`.
    fn may_read(gh: &Gh, repo: &str, kind: &str) -> bool {
        let path = format!("repos/me/{repo}/{kind}?per_page=100");
        match gh.get(&path) {
            Ok(_) => true,
            Err(err) => {
                assert!(beyond_token(&err), "{err:#}");
                assert_eq!(Refusal::of(&err).unwrap().request, format!("GET {path}"));
                assert!(format!("{err:#}").starts_with("the token may not read this: GET "));
                false
            }
        }
    }

    fn refuse(fake: &Fake, repos: &[&str], kind: &str, needs: &str) {
        for repo in repos {
            fake.beyond_token(&format!("repos/me/{repo}/{kind}?per_page=100"), needs);
        }
    }

    fn unread(what: &str, needs: &str, only_in: &[&str]) -> Unread {
        Unread {
            what: what.to_owned(),
            needs: Some(needs.to_owned()),
            only_in: only_in.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn what_the_token_may_not_read_is_asked_of_one_repo() {
        let (fake, gh) = repos(&["a", "b", "c"], &["p", "q", "r"]);
        let all = ["a", "b", "c", "p", "q", "r"];
        refuse(&fake, &all, VARIABLES, "actions_variables=read");
        // A public repo's refusal may be its own, till a private repo's says
        // the token lacks what it takes.
        for repo in ["p", "a", "b", "q", "r", "c"] {
            assert!(!may_read(&gh, repo, VARIABLES));
        }
        assert_eq!(asked_of(&fake, VARIABLES), ["p", "a", "q"]);
        let variables = unread(VARIABLES, "actions_variables=read", &[]);
        assert_eq!(gh.unread(), [variables]);

        // The next run asks again: the token may be allowed more by then.
        let (_, gh) = (fake.asked(), fake.gh());
        assert!(gh.get("repos/me/c/actions/variables?per_page=100").is_err());
        assert_eq!(asked_of(&fake, VARIABLES), ["c"]);
    }

    #[test]
    fn a_public_repo_the_token_isnt_for_speaks_for_itself() {
        let (fake, gh) = repos(&["a", "b"], &["p", "q", "r"]);
        // The token may read alerts, but it isn't for p and r.
        refuse(&fake, &["p", "r"], ALERTS, "vulnerability_alerts=read");
        for repo in ["a", "b", "q"] {
            let alerts = format!("repos/me/{repo}/{ALERTS}?per_page=100");
            fake.answer("GET", &alerts, 200, &json!([]));
        }
        let read: Vec<bool> = ["p", "a", "b", "q", "r"]
            .iter()
            .map(|repo| may_read(&gh, repo, ALERTS))
            .collect();
        assert_eq!(read, [false, true, true, true, false]);
        assert_eq!(asked_of(&fake, ALERTS), ["p", "a", "b", "q", "r"]);
        let alerts = unread(ALERTS, "vulnerability_alerts=read", &["p", "r"]);
        assert_eq!(gh.unread(), [alerts]);
    }

    #[test]
    fn what_anyone_may_read_of_a_public_repo_is_still_read() {
        let (fake, gh) = repos(&["a", "b"], &["p", "q"]);
        refuse(&fake, &["a", "b"], "environments", "actions=read");
        for repo in ["p", "q"] {
            let environments = format!("repos/me/{repo}/environments?per_page=100");
            fake.answer("GET", &environments, 200, &json!({}));
        }
        let read: Vec<bool> = ["a", "p", "b", "q"]
            .iter()
            .map(|repo| may_read(&gh, repo, "environments"))
            .collect();
        assert_eq!(read, [false, true, false, true]);
        assert_eq!(asked_of(&fake, "environments"), ["a", "p", "q"]);
        let environments = unread("environments", "actions=read", &["a", "b"]);
        assert_eq!(gh.unread(), [environments]);
    }

    #[test]
    fn what_only_public_repos_have_is_refused_as_whats_above_it() {
        const ABOVE: &str = "actions/permissions";
        const POLICY: &str = "actions/permissions/fork-pr-contributor-approval";
        let (fake, gh) = repos(&["a"], &["p", "q", "r"]);
        refuse(&fake, &["a"], ABOVE, "administration=read");
        refuse(&fake, &["p", "q", "r"], POLICY, "administration=read");
        assert!(!may_read(&gh, "a", ABOVE));
        assert_eq!(asked_of(&fake, ABOVE), ["a"]);
        for repo in ["p", "q", "r"] {
            assert!(!may_read(&gh, repo, POLICY));
        }
        assert_eq!(asked_of(&fake, POLICY), ["p"]);
        let refused = [ABOVE, POLICY].map(|what| unread(what, "administration=read", &[]));
        assert_eq!(gh.unread(), refused);
    }

    #[test]
    fn a_repo_forge_hasnt_read_is_asked() {
        let (fake, gh) = repos(&["a"], &[]);
        refuse(&fake, &["a", "x", "y"], VARIABLES, "actions_variables=read");
        for repo in ["a", "x", "y"] {
            assert!(!may_read(&gh, repo, VARIABLES));
        }
        assert_eq!(asked_of(&fake, VARIABLES), ["a", "x", "y"]);
    }

    #[test]
    fn an_organizations_repos_are_each_asked() {
        // A member's token may do in each what their role there allows.
        let (fake, gh) = repos_of("Organization", &["a", "b", "c"], &[]);
        refuse(&fake, &["a", "c"], VARIABLES, "actions_variables=read");
        let variables = "repos/me/b/actions/variables?per_page=100";
        fake.answer("GET", variables, 200, &json!({}));
        let read: Vec<bool> = ["a", "b", "c"]
            .iter()
            .map(|repo| may_read(&gh, repo, VARIABLES))
            .collect();
        assert_eq!(read, [false, true, false]);
        assert_eq!(asked_of(&fake, VARIABLES), ["a", "b", "c"]);
        let variables = unread(VARIABLES, "actions_variables=read", &["a", "c"]);
        assert_eq!(gh.unread(), [variables]);
    }

    #[test]
    fn nothing_is_asked_after_a_limit() {
        let fake = Fake::new(&[
            ("repos/me/b", json!({})),
            ("https://crates.io/a", json!({})),
        ]);
        fake.limit("GET", "repos/me/a", Limits::default());
        let gh = fake.gh();
        assert_eq!(gh.limit(), None);
        gh.get("repos/me/a").unwrap_err();
        let limit = gh.limit().expect("GitHub refused it for a limit");
        assert_eq!(limit.message, "You have exceeded a secondary rate limit");
        assert_eq!(fake.asked(), ["GET repos/me/a"]);

        // Everything else gets the same answer, with nothing sent.
        let errors = [
            gh.get("repos/me/b").unwrap_err(),
            gh.file("me/b", "a", None).unwrap_err(),
            gh.api("PUT", "repos/me/b/topics", None).unwrap_err(),
            gh.set_secret("me/b", "TOKEN", b"abc").unwrap_err(),
            gh.auto_merge("https://github.com/me/b/pull/1").unwrap_err(),
            gh.git(Path::new("."), &["--version"]).unwrap_err(),
        ];
        for err in errors {
            assert_eq!(Limit::of(&err), Some(&limit), "{err:#}");
        }
        assert_eq!(fake.asked(), Vec::<String>::new());

        // The limit is GitHub's alone.
        gh.get("https://crates.io/a").unwrap();
        assert_eq!(fake.asked(), ["GET https://crates.io/a"]);
        gh.resume();
        gh.get("repos/me/b").unwrap();
        assert_eq!(fake.asked(), ["GET repos/me/b"]);
    }

    #[test]
    fn a_limit_elsewhere_doesnt_stop_what_github_is_asked() {
        let fake = Fake::new(&[("repos/me/a", json!({}))]);
        fake.limit("GET", "https://crates.io/a", Limits::default());
        let gh = fake.gh();
        let err = gh.get("https://crates.io/a").unwrap_err();
        assert_eq!(Refusal::of(&err).unwrap().status, 403);
        assert_eq!(gh.limit(), None);
        gh.get("repos/me/a").unwrap();
    }

    #[test]
    fn github_is_asked_for_one_thing_at_a_time() {
        /// A GitHub that takes its time, and says how many it's answering.
        #[derive(Default)]
        struct Slow(AtomicUsize);
        impl Http for Arc<Slow> {
            fn send(&self, _: &Request) -> Result<Response> {
                assert_eq!(self.0.fetch_add(1, Ordering::SeqCst), 0);
                std::thread::sleep(std::time::Duration::from_millis(5));
                self.0.fetch_sub(1, Ordering::SeqCst);
                Ok(Response {
                    status: 200,
                    etag: None,
                    permissions: None,
                    limits: Limits::default(),
                    body: b"{}".to_vec(),
                })
            }
            fn set_secret(&self, _: &str, _: &str, _: &[u8]) -> Result<()> {
                unreachable!()
            }
        }
        let gh = Gh::with(Box::new(Arc::new(Slow::default())), None);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let gh = &gh;
                scope.spawn(move || gh.get(&format!("repos/me/{n}")).unwrap());
            }
        });
    }

    #[test]
    fn repos_read_at_once_wait_for_the_first_answer() {
        let names: Vec<String> = (0..16).map(|n| n.to_string()).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (fake, gh) = repos(&names, &[]);
        refuse(&fake, &names, "actions/runners", "administration=read");
        std::thread::scope(|scope| {
            for name in &names {
                let gh = &gh;
                scope.spawn(move || assert!(!may_read(gh, name, "actions/runners")));
            }
        });
        assert_eq!(fake.asked().len(), 1);
    }

    #[test]
    fn knows_what_a_path_asks_of_which_repo() {
        let variables = "repos/me/app/actions/variables?per_page=100";
        assert_eq!(of_repo(variables), Some(("me/app", "actions/variables")));
        assert_eq!(
            of_repo("repos/me/app/pulls/1/files"),
            Some(("me/app", "pulls/1/files"))
        );
        for other in [
            "repos/me/app",
            "repos/me/app/",
            "user/repos",
            "search/issues?q=a/b/c",
        ] {
            assert_eq!(of_repo(other), None, "{other}");
        }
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
