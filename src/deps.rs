//! `forge deps`: each Rust repo's Cargo.lock moved to the newest versions
//! its Cargo.toml allows, in one PR, opened once clippy and the tests pass
//! on this machine. It stands in for a bot's PR per crate, each running CI,
//! on Actions minutes that may be billed.
//!
//! With `[deps] wait_days`, a version has to have been out for that long. It
//! gets built and tested here, and then merged: by a week after it's out, one
//! from a hijacked account has mostly been found.
//!
//! Repos are cloned into forge's cache directory and kept there, build cache
//! and all, for the next run. A path dependency leading out of the repo, like
//! `../../libs/x`, is cloned from the owner's repo named like its last part,
//! to where the path expects it.
//!
//! It also names the crates each repo locks that nobody maintains any more.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use semver::Version;
use serde::Deserialize;
use serde_json::Value;
use toml::Table;

use crate::cargo::{dependency_paths, normalize};
use crate::gh::{Gh, NewPr, Status};
use crate::http::{Limit, says};
use crate::lock::all_but_moved_back;
use crate::manifest::{Manifest, Repo};
use crate::progress::Progress;
use crate::unmaintained::{self, Advisories, Unmaintained};

/// The branch forge's PR comes from.
pub const BRANCH: &str = "forge/deps";
const TITLE: &str = "chore(deps): update dependencies";

/// What the updated Cargo.lock must pass, as `rust-ci.yml` runs it.
const CHECKS: [&[&str]; 2] = [
    &[
        "clippy",
        "--config",
        "build.warnings=\"deny\"",
        "--workspace",
        "--all-targets",
        "--all-features",
        "--locked",
        "--",
        "-D",
        "warnings",
    ],
    &["test", "--workspace", "--all-features", "--locked"],
];

/// The commit status the PR's commit gets, saying what passed here. Light
/// `rust-ci.yml` skips PRs from [`BRANCH`] on the strength of it.
const STATUS: Status = Status {
    context: "forge/deps",
    description: "Passed locally: cargo clippy -D warnings, cargo test (all features)",
};

/// The first cargo that waits for a version to have been out for some time,
/// its major and minor version. An older one takes the setting for nothing.
const FIRST_TO_WAIT: (u64, u64) = (1, 100);

/// `[deps]`: which repos `forge deps` leaves alone, and which versions.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deps {
    /// Repos with any of these tags are only updated when they have open
    /// Dependabot alerts about their Rust crates (or when named).
    #[serde(default)]
    pub alerts_only: Vec<String>,
    /// How many days a version must have been out before a Cargo.lock moves
    /// to it, and before Dependabot's version updates may (which `forge
    /// check` looks at).
    pub wait_days: Option<u32>,
}

/// A repo to update.
struct Target {
    /// `owner/name`.
    full: String,
    branch: String,
    auto_merge: bool,
}

enum Plan {
    Update(Target),
    /// Left alone, and why. With its Cargo.lock, unless the repo is archived
    /// and nothing can be done about what's in there.
    Skip {
        why: String,
        lock: Option<String>,
    },
    /// No Cargo.lock at the root, so nothing to update.
    NoLock,
}

/// What `cargo update` changed, what it couldn't, and which crates locked now
/// are unmaintained.
#[derive(Default, Debug, PartialEq, Eq)]
struct Update {
    changes: Vec<Change>,
    held: Vec<Held>,
    unmaintained: Vec<Unmaintained>,
}

/// A crate whose locked version changed: `None` on one side when it was
/// added or removed.
#[derive(Debug, PartialEq, Eq)]
struct Change {
    name: String,
    from: Option<String>,
    to: Option<String>,
}

/// A crate with a newer version than its Cargo.toml requirement allows.
#[derive(Debug, PartialEq, Eq)]
struct Held {
    name: String,
    locked: String,
    available: String,
}

enum Done {
    UpToDate,
    Opened(String),
    WouldOpen,
    /// A Cargo.toml asks for a version that hasn't been out for `wait_days`:
    /// what cargo says of it.
    Waits(String),
    /// A check failed: its command, and the log of the checks.
    Failed(String, PathBuf),
}

/// Updates `repos`, one at a time, since the checks build them. `named` when
/// they were named on the command line: then `[deps] alerts_only` doesn't
/// apply, and a repo without a Cargo.lock is reported. Clones live under
/// `cache/repos`, check logs under `cache/logs`.
pub fn run(
    gh: &Gh,
    manifest: &Manifest,
    repos: &[&Repo],
    named: bool,
    dry_run: bool,
    cache: &Path,
) -> Result<ExitCode> {
    let mut plans = Vec::new();
    for repo in repos {
        let plan = plan(gh, manifest, repo, named);
        plans.push(unless_limited(&repo.name, plan)?);
    }

    let root = cache.join("repos");
    let mut failed = false;
    // The updates go on without them.
    let database = unmaintained::DATABASE.0;
    let advisories = unless_limited(database, fetch_advisories(gh, &root))?;
    let advisories = advisories.unwrap_or_else(|err| {
        failed = true;
        println!("! {database}\n    error: {err:#}");
        Advisories::default()
    });

    let mut targets = Vec::new();
    for (repo, plan) in repos.iter().zip(plans) {
        match plan {
            Ok(Plan::Update(target)) => targets.push((repo.name.as_str(), target)),
            Ok(Plan::Skip { why, lock }) => {
                let found = lock.map_or_else(|| Ok(Vec::new()), |lock| advisories.find(&lock));
                let text = found.map_or_else(
                    |err| {
                        failed = true;
                        format!("\n    error: {err:#}")
                    },
                    |found| unmaintained_lines(&found),
                );
                println!("- {}: {why}{text}", repo.name);
            }
            Ok(Plan::NoLock) if named => println!("- {}: no Cargo.lock at the root", repo.name),
            Ok(Plan::NoLock) => {}
            Err(err) => {
                failed = true;
                println!("! {}\n    error: {err:#}", repo.name);
            }
        }
    }

    let logs = cache.join("logs");
    let lines: Vec<&str> = targets.iter().map(|(name, _)| *name).collect();
    let progress = Progress::new(&lines);
    for (i, (name, target)) in targets.iter().enumerate() {
        progress.start(i);
        let log = logs.join(format!("{name}.log"));
        let wait_days = manifest.deps.wait_days;
        let result = update(gh, target, &advisories, wait_days, &root, &log, dry_run);
        let result = unless_limited(name, result)?;
        let (mark, text) = match &result {
            Ok((update, done)) => report(update, done),
            Err(err) => ("!", format!("\n    error: {err:#}")),
        };
        failed |= matches!(mark, "!" | "✗");
        progress.finish(i, mark);
        progress.report(i, &format!("{mark} {name}{text}"));
    }

    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// `result`, of what was done for `name`, unless it's that GitHub takes no more
/// requests: that ends the run, where another error is `name`'s alone.
fn unless_limited<T>(name: &str, result: Result<T>) -> Result<Result<T>> {
    match result {
        Err(err) if Limit::of(&err).is_some() => Err(err.context(name.to_owned())),
        result => Ok(result),
    }
}

/// Whether and how to update `repo`, from what the API says of it.
fn plan(gh: &Gh, manifest: &Manifest, repo: &Repo, named: bool) -> Result<Plan> {
    let full = format!("{}/{}", manifest.owner, repo.name);
    let Some(lock) = gh.file(&full, "Cargo.lock", None)? else {
        return Ok(Plan::NoLock);
    };
    let info = gh.get(&format!("repos/{full}"))?;
    if info["archived"] == true {
        return Ok(Plan::Skip {
            why: crate::reconcile::ARCHIVED.to_owned(),
            lock: None,
        });
    }
    if let Some(url) = gh.open_pr_from(&full, BRANCH)? {
        return Ok(Plan::Skip {
            why: format!("{url} is still open"),
            lock: Some(lock),
        });
    }
    if !named
        && let Some(tag) = repo
            .tags
            .iter()
            .find(|t| manifest.deps.alerts_only.contains(t))
        && !has_alerts(gh, &full)?
    {
        return Ok(Plan::Skip {
            why: format!("tagged {tag}, and no open Dependabot alerts"),
            lock: Some(lock),
        });
    }
    Ok(Plan::Update(Target {
        branch: info["default_branch"]
            .as_str()
            .context("no default branch")?
            .to_owned(),
        auto_merge: info["allow_auto_merge"] == true,
        full,
    }))
}

/// Whether `repo` has open Dependabot alerts about Rust crates.
fn has_alerts(gh: &Gh, repo: &str) -> Result<bool> {
    let path = format!("repos/{repo}/dependabot/alerts?state=open&ecosystem=rust&per_page=1");
    match gh.get(&path) {
        Err(err) if says(&err, "alerts are disabled") => Ok(false),
        result => Ok(result?.as_array().is_some_and(|a| !a.is_empty())),
    }
}

/// Clones or refreshes `RustSec`'s advisories, and reads them.
fn fetch_advisories(gh: &Gh, root: &Path) -> Result<Advisories> {
    let (repo, branch) = unmaintained::DATABASE;
    let dir = root.join(repo);
    checkout(gh, repo, branch, &dir)?;
    Advisories::read(&dir)
}

/// Clones or refreshes the repo, updates Cargo.lock, checks it, and opens the
/// PR.
fn update(
    gh: &Gh,
    target: &Target,
    advisories: &Advisories,
    wait_days: Option<u32>,
    root: &Path,
    log: &Path,
    dry_run: bool,
) -> Result<(Update, Done)> {
    let dir = root.join(&target.full);
    let head = checkout(gh, &target.full, &target.branch, &dir)?;
    let owner = target.full.split('/').next().unwrap_or_default();
    fetch_path_dependencies(gh, owner, &dir, root)?;

    let lock = dir.join("Cargo.lock");
    let before = fs::read_to_string(&lock).context("reading Cargo.lock")?;
    let mut update = match update_lock(&dir, &lock, &before, wait_days)? {
        Ok(update) => update,
        Err(TooNew(why)) => return Ok((Update::default(), Done::Waits(why))),
    };
    let direct = direct_dependencies(&dir)?;
    update.held.retain(|h| direct.contains(&h.name));

    let after = fs::read_to_string(&lock).context("reading Cargo.lock")?;
    update.unmaintained = advisories.find(&after)?;
    if !update.unmaintained.is_empty() {
        let built = built(&dir)?;
        update
            .unmaintained
            .retain(|u| built.contains(&(u.name.clone(), u.version.clone())));
    }
    if before == after {
        return Ok((update, Done::UpToDate));
    }

    if let Some(parent) = log.parent() {
        fs::create_dir_all(parent)?;
    }
    File::create(log).with_context(|| format!("creating {}", log.display()))?;
    for check in CHECKS {
        if !run_logged(&dir, check, log)? {
            let command = format!("cargo {}", check[0]);
            return Ok((update, Done::Failed(command, log.to_owned())));
        }
    }
    if dry_run {
        return Ok((update, Done::WouldOpen));
    }

    let url = gh.open_pr(&NewPr {
        repo: &target.full,
        base: &target.branch,
        parent: &head,
        branch: BRANCH,
        files: &[("Cargo.lock", &after)],
        title: TITLE,
        body: &body(&update, wait_days),
        status: Some(STATUS),
    })?;
    if target.auto_merge {
        gh.auto_merge(&url)
            .with_context(|| format!("opened {url}"))?;
    }
    Ok((update, Done::Opened(url)))
}

/// Moves `lock`, the Cargo.lock in `dir` that holds `before`, to the newest
/// versions its Cargo.toml allows, of those out for `wait_days`.
///
/// One that's younger and locked already, like Dependabot's fix for an alert,
/// stays. A plain `cargo update` would take it back to an older one, so then
/// this names it every other crate.
fn update_lock(
    dir: &Path,
    lock: &Path,
    before: &str,
    wait_days: Option<u32>,
) -> Result<Result<Update, TooNew>> {
    if wait_days.is_some() {
        check_waits(dir)?;
    }
    let updated = cargo_update(dir, wait_days, &[])?;
    if wait_days.is_none() || updated.is_err() {
        return Ok(updated);
    }
    let after = fs::read_to_string(lock).context("reading Cargo.lock")?;
    let Some(crates) = all_but_moved_back(before, &after)? else {
        return Ok(updated);
    };
    fs::write(lock, before).context("writing Cargo.lock")?;
    if crates.is_empty() {
        // Without a name, cargo would update every crate.
        return Ok(Ok(Update::default()));
    }
    cargo_update(dir, wait_days, &crates)
}

/// Why `cargo update` found no versions to lock: a Cargo.toml asks for one
/// that hasn't been out for long enough.
struct TooNew(String);

/// `cargo update` in `dir`: of `crates` alone, unless there are none, and only
/// to versions out for `wait_days`.
fn cargo_update(
    dir: &Path,
    wait_days: Option<u32>,
    crates: &[String],
) -> Result<Result<Update, TooNew>> {
    let mut cmd = cargo(dir, &["update", "--verbose"]);
    cmd.args(crates);
    if let Some(days) = wait_days {
        cmd.env(
            "CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE",
            format!("{days} days"),
        );
    }
    let out = cmd.output().context("running cargo")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        return Ok(Ok(parse_update(&stderr)));
    }
    match too_new(&stderr) {
        Some(why) => Ok(Err(TooNew(why))),
        None => bail!("cargo update: {}", stderr.trim()),
    }
}

/// What `cargo update` says on stderr of a requirement that only versions
/// younger than the wait meet: the requirement, and one of them.
fn too_new(stderr: &str) -> Option<String> {
    let mut lines = stderr.lines().map(str::trim);
    let version = lines.clone().find(|l| l.contains(" is too new ("))?;
    let error = lines.find_map(|l| l.strip_prefix("error: "))?;
    Some(format!("{error}: {version}"))
}

/// Fails if `dir`'s cargo is too old to wait for a version, which it wouldn't
/// say.
fn check_waits(dir: &Path) -> Result<()> {
    let out = cargo(dir, &["--version"])
        .output()
        .context("running cargo")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text
        .split_whitespace()
        .nth(1)
        .and_then(|v| Version::parse(v).ok())
        .with_context(|| format!("no version in {text:?}, from cargo --version"))?;
    let (major, minor) = FIRST_TO_WAIT;
    if (version.major, version.minor) < FIRST_TO_WAIT {
        bail!("[deps] wait_days takes cargo {major}.{minor}, and this repo's is {version}");
    }
    Ok(())
}

/// A repo's mark and the lines after its name.
fn report(update: &Update, done: &Done) -> (&'static str, String) {
    let n = update.changes.len();
    let crates = if n == 1 { "crate" } else { "crates" };
    let (mark, mut text) = match done {
        Done::UpToDate => ("✓", ": up to date".to_owned()),
        Done::Opened(url) => ("↻", format!(": {n} {crates} updated in {url}")),
        Done::WouldOpen => ("↻", format!(": {n} {crates} to update; would open a PR")),
        Done::Waits(why) => ("-", format!(": waits, as cargo {why}")),
        Done::Failed(command, log) => {
            let tail = fs::read_to_string(log).unwrap_or_default();
            let lines: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
            let mut text = format!(
                ": {n} {crates} to update, but {command} failed (log: {})",
                log.display()
            );
            for line in &lines[lines.len().saturating_sub(12)..] {
                write!(text, "\n    | {line}").expect("writing to a String");
            }
            ("✗", text)
        }
    };
    for held in &update.held {
        write!(
            text,
            "\n    Cargo.toml holds back {} {} ({} is out)",
            held.name, held.locked, held.available
        )
        .expect("writing to a String");
    }
    text.push_str(&unmaintained_lines(&update.unmaintained));
    (mark, text)
}

/// A line for each unmaintained crate, to follow a repo's own.
fn unmaintained_lines(found: &[Unmaintained]) -> String {
    let mut text = String::new();
    for unmaintained in found {
        write!(text, "\n    {unmaintained}").expect("writing to a String");
    }
    text
}

/// The PR's description: what changed, and what Cargo.toml holds back.
fn body(update: &Update, wait_days: Option<u32>) -> String {
    let waited = wait_days.map_or_else(String::new, |days| {
        format!(", of those out for {days} days or more")
    });
    let mut body = format!(
        "Cargo.lock at the newest versions Cargo.toml allows{waited}.\n\n\
         | Crate | From | To |\n| --- | --- | --- |\n",
    );
    for change in &update.changes {
        writeln!(
            body,
            "| {} | {} | {} |",
            change.name,
            change.from.as_deref().unwrap_or("(new)"),
            change.to.as_deref().unwrap_or("(removed)")
        )
        .expect("writing to a String");
    }
    if !update.held.is_empty() {
        body.push_str("\nCargo.toml would have to change for these:\n\n");
        for held in &update.held {
            writeln!(body, "- {} {} → {}", held.name, held.locked, held.available)
                .expect("writing to a String");
        }
    }
    body.push_str(
        "\nOpened by `forge deps`, after clippy and the tests passed with these versions.\n",
    );
    body
}

/// `cargo` in `dir`, with plain output. The repo's rust-toolchain.toml picks
/// the toolchain, as in CI, even when forge runs under `cargo run`, which
/// sets `RUSTUP_TOOLCHAIN` to its own.
///
/// It gets no token of forge's, as it hands its environment to every build
/// script, macro and test. One that looks for the token still finds it, as
/// they run as forge's own user: what protects from that is the wait.
fn cargo(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args(args)
        .current_dir(dir)
        .env("CARGO_TERM_COLOR", "never")
        .env_remove("RUSTUP_TOOLCHAIN")
        .env_remove("RUSTUP_TOOLCHAIN_SOURCE")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN");
    cmd
}

/// Runs cargo with `args` in `dir`, appending its output to `log`. Gives
/// whether it passed.
fn run_logged(dir: &Path, args: &[&str], log: &Path) -> Result<bool> {
    let mut file = OpenOptions::new()
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    writeln!(file, "$ cargo {}", args.join(" "))?;
    let status = cargo(dir, args)
        .stdout(file.try_clone()?)
        .stderr(file)
        .status()
        .context("running cargo")?;
    Ok(status.success())
}

/// Puts the tip of `branch` of `repo` (`owner/name`) in `dir`, cloning it
/// there the first time, and gives its commit. Files git ignores, like
/// `target/`, stay, so builds there stay incremental.
fn checkout(gh: &Gh, repo: &str, branch: &str, dir: &Path) -> Result<String> {
    if !dir.join(".git").exists() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        gh.git(dir, &["init", "--quiet"])?;
    }
    let url = format!("https://github.com/{repo}.git");
    let refspec = format!("refs/heads/{branch}");
    gh.git(
        dir,
        &[
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "--no-tags",
            &url,
            &refspec,
        ],
    )?;
    gh.git(
        dir,
        &["checkout", "--quiet", "--force", "--detach", "FETCH_HEAD"],
    )?;
    gh.git(dir, &["clean", "--quiet", "--force", "-d"])?;
    Ok(gh.git(dir, &["rev-parse", "HEAD"])?.trim().to_owned())
}

/// Clones the path dependencies leading out of `dir`, and out of those in
/// turn, from `owner`'s repos named like each path's last part. They must
/// land inside `root`, forge's own directory.
fn fetch_path_dependencies(gh: &Gh, owner: &str, dir: &Path, root: &Path) -> Result<()> {
    let mut queue = vec![dir.to_owned()];
    let mut seen = BTreeSet::new();
    while let Some(dir) = queue.pop() {
        for (manifest, path) in outside_paths(&dir)? {
            if !seen.insert(path.clone()) {
                continue;
            }
            let from = || format!("{}: path dependency {}", manifest.display(), path.display());
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .with_context(from)?;
            if !path.starts_with(root) {
                bail!("{}, which leads out of {}", from(), root.display());
            }
            let repo = format!("{owner}/{name}");
            let info = gh
                .get(&format!("repos/{repo}"))
                .with_context(|| format!("{}, from {repo}", from()))?;
            let branch = info["default_branch"]
                .as_str()
                .context("no default branch")?;
            checkout(gh, &repo, branch, &path)?;
            queue.push(path);
        }
    }
    Ok(())
}

/// The path dependencies of `dir`'s Cargo workspace that lead out of it,
/// resolved, with the manifest naming each. Follows workspace members and
/// path dependencies inside `dir`.
fn outside_paths(dir: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut queue = vec![dir.join("Cargo.toml")];
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    while let Some(manifest) = queue.pop() {
        if !seen.insert(manifest.clone()) {
            continue;
        }
        // A missing one is cargo's to report.
        let Ok(text) = fs::read_to_string(&manifest) else {
            continue;
        };
        let table: Table = text
            .parse()
            .with_context(|| format!("parsing {}", manifest.display()))?;
        let here = manifest.parent().unwrap_or(dir);
        for member in members(&table, here)? {
            queue.push(member.join("Cargo.toml"));
        }
        for path in dependency_paths(&table) {
            let path = normalize(&here.join(path));
            if path.starts_with(dir) {
                queue.push(path.join("Cargo.toml"));
            } else {
                found.push((manifest.clone(), path));
            }
        }
    }
    Ok(found)
}

/// The directories of a workspace's members, in `here`. A member ending in
/// `/*` is every directory in its parent with a Cargo.toml.
fn members(manifest: &Table, here: &Path) -> Result<Vec<PathBuf>> {
    let members = manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str);
    let mut dirs = Vec::new();
    for member in members {
        match member.strip_suffix("/*") {
            Some(parent) => {
                let parent = here.join(parent);
                for entry in fs::read_dir(&parent)
                    .with_context(|| format!("listing {}", parent.display()))?
                {
                    let path = entry?.path();
                    if path.join("Cargo.toml").exists() {
                        dirs.push(path);
                    }
                }
            }
            None => dirs.push(here.join(member)),
        }
    }
    Ok(dirs)
}

/// The packages the workspace's members depend on by name.
fn direct_dependencies(dir: &Path) -> Result<BTreeSet<String>> {
    let out = cargo(dir, &["metadata", "--no-deps", "--format-version", "1"])
        .output()
        .context("running cargo")?;
    if !out.status.success() {
        bail!(
            "cargo metadata: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let metadata: Value = serde_json::from_slice(&out.stdout).context("reading cargo metadata")?;
    Ok(metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|p| p["dependencies"].as_array().into_iter().flatten())
        .filter_map(|d| d["name"].as_str().map(str::to_owned))
        .collect())
}

/// The packages some build of the workspace takes, on any target and with any
/// features, each with its version. Cargo.lock may hold more: optional
/// dependencies nothing turns on.
fn built(dir: &Path) -> Result<BTreeSet<(String, String)>> {
    let args = [
        "tree",
        "--workspace",
        "--all-features",
        "--target",
        "all",
        "--edges",
        "normal,build,dev",
        "--prefix",
        "none",
        "--locked",
    ];
    let out = cargo(dir, &args).output().context("running cargo")?;
    if !out.status.success() {
        bail!(
            "cargo tree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_tree(&String::from_utf8_lossy(&out.stdout)))
}

/// The packages in `cargo tree --prefix none`'s output, whose lines are like
/// `serde_derive v1.0.230 (proc-macro) (*)`.
fn parse_tree(output: &str) -> BTreeSet<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let mut words = line.split(' ');
            let name = words.next()?;
            let version = words.next()?.strip_prefix('v')?;
            Some((name.to_owned(), version.to_owned()))
        })
        .collect()
}

/// What `cargo update --verbose` reports on stderr: `Updating a v1 -> v2`,
/// `Adding`, `Removing`, `Downgrading` and `Unchanged a v1`. Each may end in
/// `(available: v3)`, for one its requirement holds back, or in
/// `(available: v3, published 2 days ago)`, for one that's only too young.
fn parse_update(output: &str) -> Update {
    let version = |words: &[&str]| -> Option<String> {
        let words = words.join(" ");
        let words = words.strip_prefix('v').unwrap_or(&words);
        (!words.is_empty()).then(|| words.to_owned())
    };
    let mut update = Update::default();
    for line in output.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let [verb, name, rest @ ..] = words.as_slice() else {
            continue;
        };
        let name = (*name).to_owned();
        match *verb {
            // `Updating crates.io index` has no arrow.
            "Updating" | "Downgrading" => {
                if let Some(arrow) = rest.iter().position(|w| *w == "->") {
                    let to = &rest[arrow + 1..];
                    update.held.extend(held(&name, to));
                    update.changes.push(Change {
                        name,
                        from: version(&rest[..arrow]),
                        to: version(&to[..to.len().min(1)]),
                    });
                }
            }
            "Adding" => update.changes.push(Change {
                name,
                from: None,
                to: version(&rest[..rest.len().min(1)]),
            }),
            "Removing" => update.changes.push(Change {
                name,
                from: version(&rest[..rest.len().min(1)]),
                to: None,
            }),
            "Unchanged" => update.held.extend(held(&name, rest)),
            _ => {}
        }
    }
    update
}

/// The newer version that `name`'s requirement holds back, if `words`, a line
/// of cargo's from the version locked now on, names one.
fn held(name: &str, words: &[&str]) -> Option<Held> {
    let [locked, "(available:", available, more @ ..] = words else {
        return None;
    };
    // It's only too young, and gets its turn.
    if more.contains(&"published") {
        return None;
    }
    Some(Held {
        name: name.to_owned(),
        locked: locked.trim_start_matches('v').to_owned(),
        available: available
            .trim_start_matches('v')
            .trim_end_matches([')', ','])
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_cargo_update() {
        let output = "    Updating crates.io index
     Locking 3 packages to latest compatible versions
    Updating anyhow v1.0.90 -> v1.0.104
    Updating toml v1.1.7+spec-1.1.0 -> v1.2.1+spec-1.1.0
    Updating bevy v0.19.0 -> v0.19.1 (available: v0.20.1)
    Updating cc v1.13.0 -> v1.15.0 (available: v1.16.0, published 41 hours ago)
    Updating sign-in v0.1.0 (https://github.com/me/sign-in#25c9c5c7) -> #eec4dd72
 Downgrading pxfm v0.2.3 -> v0.2.2 (available: v0.2.4, published 42 hours ago)
      Adding foldhash v0.2.0
    Removing once_cell v1.21.4
   Unchanged itoa v1.0.18 (available: v1.0.19)
   Unchanged semver v0.11.0 (available: v1.0.28, requires Rust 1.90)
   Unchanged js-sys v0.3.107 (available: v0.3.108, published 2 days ago)
   Unchanged tokio v1.55.0 (published 6 days ago, minimum age 7 days)
note: to see how you depend on a package, run `cargo tree --invert <dep>@<ver>`
";
        let change = |name: &str, from: Option<&str>, to: Option<&str>| Change {
            name: name.to_owned(),
            from: from.map(str::to_owned),
            to: to.map(str::to_owned),
        };
        let held = |name: &str, locked: &str, available: &str| Held {
            name: name.to_owned(),
            locked: locked.to_owned(),
            available: available.to_owned(),
        };
        assert_eq!(
            parse_update(output),
            Update {
                changes: vec![
                    change("anyhow", Some("1.0.90"), Some("1.0.104")),
                    change("toml", Some("1.1.7+spec-1.1.0"), Some("1.2.1+spec-1.1.0")),
                    change("bevy", Some("0.19.0"), Some("0.19.1")),
                    change("cc", Some("1.13.0"), Some("1.15.0")),
                    change(
                        "sign-in",
                        Some("0.1.0 (https://github.com/me/sign-in#25c9c5c7)"),
                        Some("#eec4dd72")
                    ),
                    change("pxfm", Some("0.2.3"), Some("0.2.2")),
                    change("foldhash", None, Some("0.2.0")),
                    change("once_cell", Some("1.21.4"), None),
                ],
                held: vec![
                    held("bevy", "0.19.1", "0.20.1"),
                    held("itoa", "1.0.18", "1.0.19"),
                    held("semver", "0.11.0", "1.0.28"),
                ],
                unmaintained: Vec::new(),
            }
        );
    }

    #[test]
    fn reads_why_a_repo_waits() {
        let output = "    Updating crates.io index
error: failed to select a version for the requirement `tokio = \"^1.55\"`
  version 1.55.0 is too new (published 6 days ago, minimum age 7 days)
location searched: crates.io index
required by package `app v0.1.0 (/home/me/app)`
help: to preserve the min-publish-age, downgrade the requirement to \"1.54.2\"
";
        assert_eq!(
            too_new(output).unwrap(),
            "failed to select a version for the requirement `tokio = \"^1.55\"`: \
             version 1.55.0 is too new (published 6 days ago, minimum age 7 days)"
        );
        let output = "error: failed to select a version for the requirement `tokio = \"^3\"`
candidate versions found which didn't match: 1.55.0, 1.54.2, 1.54.1, ...
";
        assert_eq!(too_new(output), None);
    }

    #[test]
    fn cargo_gets_no_token() {
        let cmd = cargo(Path::new("."), &["test"]);
        for name in ["GH_TOKEN", "GITHUB_TOKEN"] {
            assert!(cmd.get_envs().any(|var| var == (name.as_ref(), None)));
        }
    }

    #[test]
    fn reads_cargo_tree() {
        let output = "app v0.1.0 (/home/me/app)
serde_derive v1.0.230 (proc-macro)
toml v1.2.3+spec-1.1.0

core v0.1.0 (/home/me/app/core)
toml v1.2.3+spec-1.1.0 (*)
";
        let built = parse_tree(output);
        let built: Vec<_> = built.iter().map(|(n, v)| (&n[..], &v[..])).collect();
        assert_eq!(
            built,
            [
                ("app", "0.1.0"),
                ("core", "0.1.0"),
                ("serde_derive", "1.0.230"),
                ("toml", "1.2.3+spec-1.1.0"),
            ]
        );
    }

    #[test]
    fn finds_paths_leading_out_of_the_workspace() {
        let dir = std::env::temp_dir().join(format!("forge-deps-{}", std::process::id()));
        let repo = dir.join("me/game");
        fs::create_dir_all(repo.join("crates/client")).unwrap();
        fs::create_dir_all(repo.join("crates/core")).unwrap();
        fs::create_dir_all(repo.join("crates/notes")).unwrap();
        fs::write(
            repo.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        fs::write(
            repo.join("crates/client/Cargo.toml"),
            "[dependencies]\ncore = { path = \"../core\" }\ncmd = { path = \"../../../../libs/cmd\" }\n",
        )
        .unwrap();
        fs::write(
            repo.join("crates/core/Cargo.toml"),
            "[dependencies]\nserde = \"1\"\n",
        )
        .unwrap();
        let found = outside_paths(&repo).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(
            found,
            [(repo.join("crates/client/Cargo.toml"), dir.join("libs/cmd"))]
        );
    }

    /// Light `rust-ci.yml` skips `forge deps`' pull requests for having passed
    /// here, so here they pass what it runs.
    #[test]
    fn checks_what_rust_ci_does() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/rust-ci.yml");
        let yaml = crate::yaml::parse(&fs::read_to_string(path).unwrap()).unwrap();
        for check in CHECKS {
            let words = check.join(" ");
            for job in [check[0], "ok"] {
                let steps = yaml["jobs"][job]["steps"].as_array().unwrap();
                let runs = steps.iter().any(|step| {
                    let run = step["run"].as_str().unwrap_or_default();
                    run.replace('\'', "") == format!("cargo {words}")
                });
                assert!(runs, "rust-ci.yml's {job} doesn't run cargo {words}");
            }
        }
    }

    #[test]
    fn describes_the_update() {
        let update = Update {
            changes: vec![Change {
                name: "anyhow".to_owned(),
                from: Some("1.0.90".to_owned()),
                to: Some("1.0.104".to_owned()),
            }],
            held: vec![Held {
                name: "semver".to_owned(),
                locked: "0.11.0".to_owned(),
                available: "1.0.28".to_owned(),
            }],
            unmaintained: Vec::new(),
        };
        let waited = body(&update, Some(7));
        assert!(
            waited.starts_with(
                "Cargo.lock at the newest versions Cargo.toml allows, of those out for 7 days or more.\n"
            ),
            "{waited}"
        );
        let body = body(&update, None);
        assert!(
            body.starts_with("Cargo.lock at the newest versions Cargo.toml allows.\n"),
            "{body}"
        );
        assert!(body.contains("| anyhow | 1.0.90 | 1.0.104 |"), "{body}");
        assert!(body.contains("- semver 0.11.0 → 1.0.28"), "{body}");
    }
}
