//! `forge land`: waits for a pull request's checks, merges it, and pulls its
//! base branch into the clone it was run from.
//!
//! The checks are the head commit's workflow runs and commit statuses, which
//! any token that reads Actions can see; a private repo's check runs need a
//! token that reads checks.

use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde_json::{Value, json};

use crate::days;
use crate::gh::Gh;

/// Conclusions that count as passed.
const PASSED: [&str; 3] = ["success", "skipped", "neutral"];
/// Seconds a push's first workflow run may take to appear.
const APPEAR: i64 = 60;
/// Seconds after a commit's first run starts that its other runs may still
/// appear: workflows a push triggers start within seconds of each other.
const SETTLE: i64 = 30;
/// Failed calls in a row before giving up, so a blip doesn't end a long wait.
const RETRIES: u32 = 3;

/// Seconds to the next look: often at first, when checks appear and quick
/// ones finish, then every half minute.
const fn interval(elapsed: i64) -> i64 {
    if elapsed < 120 { 10 } else { 30 }
}

pub fn run(target: Option<&str>, timeout_minutes: i64) -> Result<ExitCode> {
    let origin = git(&["remote", "get-url", "origin"])
        .ok()
        .and_then(|url| github_repo(&url));
    let clone = || {
        origin
            .clone()
            .context("not in a clone of a GitHub repo: give the PR's URL")
    };
    let (repo, which) = match target.map(parse_target) {
        Some(Target::Url(repo, number)) => (repo, Target::Number(number)),
        Some(target) => (clone()?, target),
        None => {
            let branch = git(&["branch", "--show-current"])?;
            if branch.is_empty() {
                bail!("HEAD isn't on a branch: name the PR");
            }
            (clone()?, Target::Branch(branch))
        }
    };
    let in_clone = origin.is_some_and(|o| o.eq_ignore_ascii_case(&repo));
    let owner = repo.split('/').next().unwrap_or(&repo);
    let gh = Gh::new(owner)?;
    let number = match which {
        Target::Number(number) => number,
        Target::Branch(branch) => find_pr(&gh, &repo, owner, &branch)?,
        Target::Url(..) => unreachable!("a URL names its repo"),
    };
    let name = format!("{repo}#{number}");

    let pr = gh.get(&format!("repos/{repo}/pulls/{number}"))?;
    let head = pr["head"]["ref"].as_str().unwrap_or_default().to_owned();
    if in_clone {
        unpushed(&gh, &head)?;
    }

    let live = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
    live.set_style(
        ProgressStyle::with_template("{spinner} {msg} {elapsed}").expect("valid template"),
    );
    live.enable_steady_tick(Duration::from_millis(100));
    let start = days::now();
    let deadline = start + timeout_minutes * 60;
    let mut errors = 0;
    let outcome = loop {
        match look(&gh, &repo, number, start) {
            Ok(Look::Waiting(waiting)) => {
                errors = 0;
                live.set_message(format!("{name}: waiting for {}", waiting.describe()));
                let now = days::now();
                if now >= deadline {
                    break Err(format!(
                        "still waiting after {timeout_minutes} minutes, for:{}",
                        waiting.list(&gh, &repo)
                    ));
                }
                let pause = interval(now - start).min(deadline - now);
                thread::sleep(Duration::from_secs(pause.unsigned_abs()));
            }
            Ok(Look::Merged(merged)) => break Ok(merged),
            Ok(Look::Failed(why)) => break Err(why),
            Err(err) => {
                errors += 1;
                if errors > RETRIES {
                    live.finish_and_clear();
                    return Err(err);
                }
                thread::sleep(Duration::from_secs(10));
            }
        }
    };
    live.finish_and_clear();

    match outcome {
        Ok(merged) => {
            let sha = merged.sha.get(..7).unwrap_or(&merged.sha);
            let local = if in_clone {
                match pull(&gh, &merged) {
                    Ok(done) => format!("; {done}"),
                    Err(err) => format!(", but {} wasn't pulled: {err:#}", merged.base),
                }
            } else {
                String::new()
            };
            println!("✓ {name} merged as {sha}{local}");
            Ok(ExitCode::SUCCESS)
        }
        Err(why) => {
            println!("✗ {name} {why}");
            Ok(ExitCode::FAILURE)
        }
    }
}

enum Target {
    Number(u64),
    /// `owner/name` and the PR's number.
    Url(String, u64),
    Branch(String),
}

fn parse_target(arg: &str) -> Target {
    let arg = arg.trim();
    if let Ok(number) = arg.trim_start_matches('#').parse() {
        return Target::Number(number);
    }
    if let Some((repo, number)) = pr_url(arg) {
        return Target::Url(repo, number);
    }
    Target::Branch(arg.to_owned())
}

/// The repo and number in a PR's URL, like
/// `https://github.com/owner/name/pull/12/files`.
fn pr_url(url: &str) -> Option<(String, u64)> {
    let path = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
        .strip_prefix("github.com/")?;
    let mut parts = path.split(['/', '#', '?']);
    let (owner, name) = (parts.next()?, parts.next()?);
    if parts.next()? != "pull" || owner.is_empty() || name.is_empty() {
        return None;
    }
    Some((format!("{owner}/{name}"), parts.next()?.parse().ok()?))
}

/// `owner/name` for a GitHub remote's URL, over HTTPS or SSH.
fn github_repo(url: &str) -> Option<String> {
    let url = url.trim();
    let path = ["https://", "http://", "ssh://"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme))
        .map_or_else(
            || {
                url.split_once('@')
                    .map(|(_, rest)| rest.replacen(':', "/", 1))
            },
            |rest| Some(rest.rsplit('@').next().unwrap_or(rest).to_owned()),
        )?;
    let path = path.strip_prefix("github.com/")?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// The newest PR from `branch` of the repo itself, open or not.
fn find_pr(gh: &Gh, repo: &str, owner: &str, branch: &str) -> Result<u64> {
    let prs = gh.get(&format!(
        "repos/{repo}/pulls?state=all&head={owner}:{branch}&per_page=1"
    ))?;
    prs.as_array()
        .and_then(|prs| prs.first())
        .and_then(|pr| pr["number"].as_u64())
        .with_context(|| format!("no pull request from {branch} in {repo}; open one first"))
}

/// Fails if the clone is on the PR's branch with commits that aren't pushed:
/// they'd be left out of the merge.
fn unpushed(gh: &Gh, head: &str) -> Result<()> {
    if git(&["branch", "--show-current"])? != head {
        return Ok(());
    }
    // A branch already merged and deleted has nothing to compare with.
    if gh.git(Path::new("."), &["fetch", "origin", head]).is_err() {
        return Ok(());
    }
    let ahead = git(&["rev-list", "--count", "FETCH_HEAD..HEAD"])?;
    if ahead != "0" {
        bail!("{head} has {ahead} commits not pushed, which the merge would leave out: push them");
    }
    Ok(())
}

/// What one look at the PR found.
enum Look {
    Waiting(Waiting),
    Merged(Merged),
    /// Why it can't merge, to follow the PR's name.
    Failed(String),
}

struct Merged {
    sha: String,
    base: String,
    head: String,
    head_sha: String,
}

/// Looks at the PR and its checks, and merges it once they've passed.
fn look(gh: &Gh, repo: &str, number: u64, start: i64) -> Result<Look> {
    let pr = gh.get(&format!("repos/{repo}/pulls/{number}"))?;
    let text = |key: &str| pr[key].as_str().unwrap_or_default().to_owned();
    let base = pr["base"]["ref"].as_str().unwrap_or_default().to_owned();
    let head = pr["head"]["ref"].as_str().unwrap_or_default().to_owned();
    let sha = pr["head"]["sha"].as_str().unwrap_or_default().to_owned();
    let merged = |merge_sha: String| Merged {
        sha: merge_sha,
        base: base.clone(),
        head: head.clone(),
        head_sha: sha.clone(),
    };
    if pr["merged"] == true {
        return Ok(Look::Merged(merged(text("merge_commit_sha"))));
    }
    if pr["state"] != "open" {
        return Ok(Look::Failed("was closed without merging".to_owned()));
    }
    if pr["draft"] == true {
        return Ok(Look::Failed(
            "is a draft: mark it ready with `gh pr ready`".to_owned(),
        ));
    }
    if pr["mergeable"] == false && pr["mergeable_state"] == "dirty" {
        // CI doesn't run on a PR that conflicts, so nothing would come.
        return Ok(Look::Failed(format!(
            "conflicts with {base}: rebase it on {base} and push"
        )));
    }

    let runs = latest_runs(&gh.get(&format!(
        "repos/{repo}/actions/runs?head_sha={sha}&per_page=100"
    ))?);
    let statuses = statuses(&gh.get(&format!("repos/{repo}/commits/{sha}/status"))?);
    let pushed = days::seconds(&text("updated_at")).unwrap_or(start);
    match checks(runs, statuses, days::now(), start.max(pushed) + APPEAR) {
        Checks::Waiting(waiting) => Ok(Look::Waiting(waiting)),
        Checks::Failed(failed) => Ok(Look::Failed(format!(
            "failed its checks:{}",
            failed.list(gh, repo)
        ))),
        Checks::Passed => {
            // A push GitHub took but hasn't moved the PR to yet: merging now
            // would leave it out.
            let head_repo = pr["head"]["repo"]["full_name"].as_str().unwrap_or(repo);
            let tip = gh.get(&format!("repos/{head_repo}/git/ref/heads/{head}"));
            if tip.is_ok_and(|tip| tip["object"]["sha"] != sha.as_str()) {
                return Ok(Look::Waiting(Waiting::default()));
            }
            let merge = gh.api(
                "PUT",
                &format!("repos/{repo}/pulls/{number}/merge"),
                Some(&json!({ "merge_method": "squash", "sha": sha })),
            );
            match merge {
                Ok(done) => Ok(Look::Merged(merged(
                    done["sha"].as_str().unwrap_or_default().to_owned(),
                ))),
                Err(err) => {
                    let msg = format!("{err:#}");
                    // Merged meanwhile, by auto-merge, say.
                    let now = gh.get(&format!("repos/{repo}/pulls/{number}"))?;
                    if now["merged"] == true {
                        let sha = now["merge_commit_sha"].as_str().unwrap_or_default();
                        return Ok(Look::Merged(merged(sha.to_owned())));
                    }
                    if msg.contains("(HTTP 409)") {
                        // Its head moved: look again.
                        return Ok(Look::Waiting(Waiting::default()));
                    }
                    if ["(HTTP 403)", "(HTTP 405)", "(HTTP 422)"]
                        .iter()
                        .any(|code| msg.contains(code))
                    {
                        let msg = msg.split_once(": ").map_or(msg.as_str(), |(_, m)| m);
                        let msg = msg.trim_start_matches("gh: ");
                        return Ok(Look::Failed(format!(
                            "passed its checks, but GitHub won't merge it: {}",
                            msg.split_whitespace().collect::<Vec<_>>().join(" ")
                        )));
                    }
                    Err(err)
                }
            }
        }
    }
}

/// A workflow run, the last of its workflow and event.
#[derive(Debug)]
struct Run {
    id: u64,
    name: String,
    url: String,
    completed: bool,
    conclusion: String,
    created: Option<i64>,
}

impl Run {
    fn failed(&self) -> bool {
        self.completed && !PASSED.contains(&self.conclusion.as_str())
    }
}

/// The last run of each workflow and event: a run cancelled by a later one
/// of its workflow lists too.
fn latest_runs(runs: &Value) -> Vec<Run> {
    let mut latest: Vec<(&Value, &Value, Run)> = Vec::new();
    for run in runs["workflow_runs"].as_array().into_iter().flatten() {
        let Some(id) = run["id"].as_u64() else {
            continue;
        };
        let key = (&run["workflow_id"], &run["event"]);
        let new = Run {
            id,
            name: run["name"].as_str().unwrap_or("?").to_owned(),
            url: run["html_url"].as_str().unwrap_or_default().to_owned(),
            completed: run["status"] == "completed",
            conclusion: run["conclusion"].as_str().unwrap_or_default().to_owned(),
            created: run["created_at"].as_str().and_then(days::seconds),
        };
        match latest.iter_mut().find(|(w, e, _)| (*w, *e) == key) {
            Some((_, _, old)) if old.id < id => *old = new,
            Some(_) => {}
            None => latest.push((key.0, key.1, new)),
        }
    }
    latest.into_iter().map(|(_, _, run)| run).collect()
}

/// A commit status: its context, state and link.
#[derive(Debug)]
struct Status {
    context: String,
    state: String,
    url: String,
}

/// A commit's statuses, the latest of each context.
fn statuses(combined: &Value) -> Vec<Status> {
    combined["statuses"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| Status {
            context: s["context"].as_str().unwrap_or("?").to_owned(),
            state: s["state"].as_str().unwrap_or_default().to_owned(),
            url: s["target_url"].as_str().unwrap_or_default().to_owned(),
        })
        .collect()
}

#[derive(Debug)]
enum Checks {
    /// For these, or for the checks to appear.
    Waiting(Waiting),
    Failed(Waiting),
    Passed,
}

/// Runs and statuses not done, or that failed.
#[derive(Debug, Default)]
struct Waiting {
    runs: Vec<Run>,
    statuses: Vec<Status>,
}

impl Waiting {
    /// For the live line: what's still running.
    fn describe(&self) -> String {
        let names: Vec<&str> = self
            .runs
            .iter()
            .map(|r| r.name.as_str())
            .chain(self.statuses.iter().map(|s| s.context.as_str()))
            .collect();
        if names.is_empty() {
            "checks to start".to_owned()
        } else {
            names.join(", ")
        }
    }

    /// A line per job of these runs that isn't done or failed, and per
    /// status, each with its link.
    fn list(&self, gh: &Gh, repo: &str) -> String {
        let mut text = String::new();
        let mut line = |name: &str, how: &str, url: &str| {
            let how = if how.is_empty() || how == "failure" {
                String::new()
            } else {
                format!(" ({})", how.replace('_', " "))
            };
            let url = if url.is_empty() {
                String::new()
            } else {
                format!(": {url}")
            };
            write!(text, "\n    {name}{how}{url}").expect("writing to a String");
        };
        for run in &self.runs {
            let jobs = gh
                .get(&format!(
                    "repos/{repo}/actions/runs/{}/jobs?per_page=100",
                    run.id
                ))
                .unwrap_or(Value::Null);
            let mut listed = false;
            for job in jobs["jobs"].as_array().into_iter().flatten() {
                let done = job["status"] == "completed";
                let conclusion = job["conclusion"].as_str().unwrap_or_default();
                if done && PASSED.contains(&conclusion) {
                    continue;
                }
                let how = if done {
                    conclusion
                } else {
                    job["status"].as_str().unwrap_or_default()
                };
                let name = job["name"].as_str().unwrap_or("?");
                line(name, how, job["html_url"].as_str().unwrap_or_default());
                listed = true;
            }
            // A run that failed to start has no jobs: point at the run.
            if !listed {
                let how = if run.completed { &run.conclusion } else { "" };
                line(&run.name, how, &run.url);
            }
        }
        for status in &self.statuses {
            line(&status.context, &status.state, &status.url);
        }
        if text.is_empty() {
            text.push_str(" checks to start");
        }
        text
    }
}

/// Where a commit's checks stand at `now`. Until `appear_by`, no runs means
/// they haven't started yet; after it, that none will.
fn checks(runs: Vec<Run>, statuses: Vec<Status>, now: i64, appear_by: i64) -> Checks {
    let first = runs.iter().filter_map(|r| r.created).min();
    let none = runs.is_empty();
    let failed_status = |s: &Status| s.state == "failure" || s.state == "error";
    if runs.iter().any(Run::failed) || statuses.iter().any(failed_status) {
        return Checks::Failed(Waiting {
            runs: runs.into_iter().filter(Run::failed).collect(),
            statuses: statuses.into_iter().filter(failed_status).collect(),
        });
    }
    let pending = Waiting {
        runs: runs.into_iter().filter(|r| !r.completed).collect(),
        statuses: statuses
            .into_iter()
            .filter(|s| s.state == "pending")
            .collect(),
    };
    let settling = if none {
        now < appear_by
    } else {
        first.is_some_and(|first| now < first + SETTLE)
    };
    if !pending.runs.is_empty() || !pending.statuses.is_empty() || settling {
        return Checks::Waiting(pending);
    }
    Checks::Passed
}

/// Brings the clone up to date with the merge: switches from the PR's
/// branch to its base, deleting the branch, or pulls the base. Says what it
/// did.
fn pull(gh: &Gh, merged: &Merged) -> Result<String> {
    gh.git(Path::new("."), &["fetch", "--prune", "origin"])?;
    settle(Path::new("."), merged)
}

/// `pull`'s work in the clone, once it has fetched: in `dir`, a clone or
/// a worktree of one.
fn settle(dir: &Path, merged: &Merged) -> Result<String> {
    let base = &merged.base;
    let upstream = format!("origin/{base}");
    let current = git_in(dir, &["branch", "--show-current"])?;
    // A base checked out in another worktree of the clone can't be switched
    // to here or fetched into: it's pulled where it is.
    let elsewhere = if current == *base {
        None
    } else {
        checked_out(&git_in(dir, &["worktree", "list", "--porcelain"])?, base)
    };
    let pull_elsewhere = |there: &str| -> Result<()> {
        git_in(Path::new(there), &["merge", "--ff-only", &upstream])?;
        Ok(())
    };
    let mut done = if current == merged.head {
        let mut done = if let Some(there) = &elsewhere {
            pull_elsewhere(there)?;
            git_in(dir, &["switch", "--detach", &upstream])?;
            format!("pulled {base} in {there}, and detached this worktree at it")
        } else {
            git_in(dir, &["switch", base])?;
            git_in(dir, &["merge", "--ff-only", &upstream])?;
            format!("switched to {base} and pulled it")
        };
        let tip = git_in(dir, &["rev-parse", &format!("refs/heads/{}", merged.head)])?;
        if tip == merged.head_sha {
            git_in(dir, &["branch", "-D", &merged.head])?;
        } else {
            write!(
                done,
                ", keeping {}: it has commits the PR doesn't",
                merged.head
            )?;
        }
        done
    } else if current == *base {
        git_in(dir, &["merge", "--ff-only", &upstream])?;
        format!("pulled {base}")
    } else if let Some(there) = &elsewhere {
        pull_elsewhere(there)?;
        format!("pulled {base} in {there}, staying on {current}")
    } else {
        // Moves the base forward without touching the work in progress.
        git_in(dir, &["fetch", ".", &format!("{upstream}:{base}")])?;
        format!("updated {base}, staying on {current}")
    };
    let at = git_in(dir, &["rev-parse", "--short", base])?;
    write!(done, ", at {at}")?;
    Ok(done)
}

/// The worktree `branch` is checked out in, from what
/// `git worktree list --porcelain` says of the clone's worktrees.
fn checked_out(list: &str, branch: &str) -> Option<String> {
    let checkout = format!("branch refs/heads/{branch}");
    list.split("\n\n").find_map(|entry| {
        let mut lines = entry.lines();
        let path = lines.next()?.strip_prefix("worktree ")?;
        lines.any(|line| line == checkout).then(|| path.to_owned())
    })
}

/// Runs git in the current directory, as its user; gives its output,
/// trimmed.
fn git(args: &[&str]) -> Result<String> {
    git_in(Path::new("."), args)
}

/// Runs git in `dir`, as its user; gives its output, trimmed.
fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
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
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_remotes() {
        for url in [
            "https://github.com/lkurcak/forge.git",
            "https://github.com/lkurcak/forge",
            "https://token@github.com/lkurcak/forge.git",
            "git@github.com:lkurcak/forge.git",
            "ssh://git@github.com/lkurcak/forge.git",
            "https://github.com/lkurcak/forge/\n",
        ] {
            assert_eq!(github_repo(url).as_deref(), Some("lkurcak/forge"), "{url}");
        }
        assert_eq!(github_repo("https://gitlab.com/lkurcak/forge.git"), None);
        assert_eq!(github_repo("/home/lubo/repos/forge"), None);
    }

    #[test]
    fn reads_targets() {
        assert!(matches!(parse_target("12"), Target::Number(12)));
        assert!(matches!(parse_target("#12"), Target::Number(12)));
        assert!(matches!(parse_target("fix-ci"), Target::Branch(b) if b == "fix-ci"));
        let url = parse_target("https://github.com/lkurcak/t-lang/pull/180/files");
        assert!(matches!(url, Target::Url(repo, 180) if repo == "lkurcak/t-lang"));
        let url = parse_target("github.com/lkurcak/t-lang/pull/7#issuecomment-1");
        assert!(matches!(url, Target::Url(repo, 7) if repo == "lkurcak/t-lang"));
        assert!(matches!(
            parse_target("https://github.com/lkurcak/t-lang/issues/7"),
            Target::Branch(_)
        ));
    }

    fn run(id: u64, workflow: u64, status: &str, conclusion: Option<&str>) -> Value {
        json!({
            "id": id,
            "workflow_id": workflow,
            "event": "pull_request",
            "name": format!("workflow {workflow}"),
            "html_url": format!("https://github.com/o/r/actions/runs/{id}"),
            "status": status,
            "conclusion": conclusion,
            "created_at": "2026-12-10T12:00:00Z",
        })
    }

    const CREATED: i64 = 20_797 * 86_400 + 12 * 3600;

    fn runs(list: &[Value]) -> Vec<Run> {
        latest_runs(&json!({ "workflow_runs": list }))
    }

    #[test]
    fn a_later_run_of_a_workflow_replaces_the_cancelled_one() {
        let latest = runs(&[
            run(2, 7, "completed", Some("success")),
            run(1, 7, "completed", Some("cancelled")),
            run(3, 8, "in_progress", None),
        ]);
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].id, 2);
        assert!(!latest[0].failed());
        assert_eq!(latest[1].id, 3);
    }

    #[test]
    fn waits_for_checks_to_appear_then_passes_without_any() {
        let at = CREATED;
        assert!(matches!(
            checks(vec![], vec![], at, at + 60),
            Checks::Waiting(_)
        ));
        assert!(matches!(
            checks(vec![], vec![], at + 60, at + 60),
            Checks::Passed
        ));
    }

    #[test]
    fn a_status_alone_doesnt_end_the_wait_for_runs() {
        let status = || Status {
            context: "forge/deps".to_owned(),
            state: "success".to_owned(),
            url: String::new(),
        };
        assert!(matches!(
            checks(vec![], vec![status()], CREATED, CREATED + 60),
            Checks::Waiting(_)
        ));
    }

    #[test]
    fn passes_once_every_run_passed_and_the_rest_had_time_to_appear() {
        let done = || {
            runs(&[
                run(1, 7, "completed", Some("success")),
                run(2, 8, "completed", Some("skipped")),
            ])
        };
        assert!(matches!(
            checks(done(), vec![], CREATED + 10, 0),
            Checks::Waiting(_)
        ));
        assert!(matches!(
            checks(done(), vec![], CREATED + SETTLE, 0),
            Checks::Passed
        ));
    }

    #[test]
    fn fails_as_soon_as_one_fails() {
        let list = runs(&[
            run(1, 7, "completed", Some("failure")),
            run(2, 8, "in_progress", None),
        ]);
        let Checks::Failed(failed) = checks(list, vec![], CREATED + 600, 0) else {
            panic!("should fail");
        };
        assert_eq!(failed.runs.len(), 1);
        assert_eq!(failed.runs[0].id, 1);
    }

    #[test]
    fn waits_while_a_run_or_status_is_pending() {
        let list = runs(&[run(1, 7, "queued", None)]);
        let Checks::Waiting(waiting) = checks(list, vec![], CREATED + 600, 0) else {
            panic!("should wait");
        };
        assert_eq!(waiting.describe(), "workflow 7");
        let status = Status {
            context: "deploy".to_owned(),
            state: "pending".to_owned(),
            url: String::new(),
        };
        let list = runs(&[run(1, 7, "completed", Some("success"))]);
        assert!(matches!(
            checks(list, vec![status], CREATED + 600, 0),
            Checks::Waiting(_)
        ));
    }

    #[test]
    fn finds_where_a_branch_is_checked_out() {
        let list = "worktree /repos/auburn\nHEAD 1111\nbranch refs/heads/main\n\n\
                    worktree /repos/auburn/.claude/worktrees/x\nHEAD 2222\ndetached\n\n\
                    worktree /repos/auburn/.claude/worktrees/y\nHEAD 3333\nbranch refs/heads/main-fix";
        assert_eq!(checked_out(list, "main").as_deref(), Some("/repos/auburn"));
        let y = checked_out(list, "main-fix");
        assert_eq!(y.as_deref(), Some("/repos/auburn/.claude/worktrees/y"));
        assert_eq!(checked_out(list, "fix"), None);
    }

    /// Runs git in `dir` for a test's setup, away from the user's config.
    fn setup_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "forge")
            .env("GIT_AUTHOR_EMAIL", "forge@example.com")
            .env("GIT_COMMITTER_NAME", "forge")
            .env("GIT_COMMITTER_EMAIL", "forge@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A clone on main, with a worktree on the PR's branch `fix` and one on
    /// `next`, once the PR has been squash merged and fetched.
    struct Landed {
        root: std::path::PathBuf,
        clone: std::path::PathBuf,
        merged: Merged,
    }

    impl Landed {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("forge-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let path = |name: &str| root.join(name).to_str().unwrap().to_owned();
            let commit = |dir: &Path, file: &str| {
                std::fs::write(dir.join(file), file).unwrap();
                setup_git(dir, &["add", file]);
                setup_git(dir, &["commit", "-q", "-m", file]);
            };
            setup_git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
            setup_git(&root, &["clone", "-q", &path("origin.git"), "clone"]);
            let clone = root.join("clone");
            commit(&clone, "one");
            setup_git(&clone, &["push", "-q", "origin", "main"]);
            setup_git(
                &clone,
                &["worktree", "add", "-q", "-b", "fix", &path("fix")],
            );
            setup_git(
                &clone,
                &["worktree", "add", "-q", "-b", "next", &path("next")],
            );
            let fix = root.join("fix");
            commit(&fix, "two");
            setup_git(&fix, &["push", "-q", "origin", "fix"]);
            // GitHub's squash merge, from a clone of its own.
            setup_git(&root, &["clone", "-q", &path("origin.git"), "github"]);
            let github = root.join("github");
            setup_git(&github, &["merge", "-q", "--squash", "origin/fix"]);
            setup_git(&github, &["commit", "-q", "-m", "fix (#1)"]);
            setup_git(&github, &["push", "-q", "origin", "main"]);
            setup_git(&clone, &["fetch", "-q", "--prune", "origin"]);
            let merged = Merged {
                sha: setup_git(&github, &["rev-parse", "HEAD"]),
                base: "main".to_owned(),
                head: "fix".to_owned(),
                head_sha: setup_git(&fix, &["rev-parse", "HEAD"]),
            };
            Self {
                root,
                clone,
                merged,
            }
        }

        fn rev(&self, worktree: &str, rev: &str) -> Option<String> {
            git_in(
                &self.root.join(worktree),
                &["rev-parse", "--verify", "-q", rev],
            )
            .ok()
        }
    }

    impl Drop for Landed {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn lands_in_a_worktree_whose_base_the_clone_has_checked_out() {
        let landed = Landed::new("land-worktree");
        let done = settle(&landed.root.join("fix"), &landed.merged).unwrap();
        assert!(done.starts_with("pulled main in "), "{done}");
        assert!(done.contains("detached this worktree at it"), "{done}");
        let merge = Some(landed.merged.sha.clone());
        assert_eq!(landed.rev("clone", "refs/heads/main"), merge);
        assert_eq!(
            git_in(&landed.clone, &["branch", "--show-current"]).unwrap(),
            "main"
        );
        assert_eq!(landed.rev("fix", "HEAD"), merge);
        assert_eq!(
            git_in(&landed.root.join("fix"), &["branch", "--show-current"]).unwrap(),
            ""
        );
        assert_eq!(
            landed.rev("clone", "refs/heads/fix"),
            None,
            "fix is deleted"
        );
    }

    #[test]
    fn pulls_a_base_checked_out_elsewhere_from_another_branch() {
        let landed = Landed::new("land-elsewhere");
        let done = settle(&landed.root.join("next"), &landed.merged).unwrap();
        assert!(done.starts_with("pulled main in "), "{done}");
        assert!(done.contains("staying on next"), "{done}");
        assert_eq!(
            landed.rev("clone", "refs/heads/main"),
            Some(landed.merged.sha.clone())
        );
        assert_eq!(
            git_in(&landed.root.join("next"), &["branch", "--show-current"]).unwrap(),
            "next"
        );
    }

    #[test]
    fn lands_in_the_clone_itself() {
        let landed = Landed::new("land-clone");
        setup_git(&landed.root.join("fix"), &["switch", "-q", "--detach"]);
        setup_git(&landed.clone, &["switch", "-q", "fix"]);
        let done = settle(&landed.clone, &landed.merged).unwrap();
        assert!(
            done.starts_with("switched to main and pulled it, at "),
            "{done}"
        );
        assert_eq!(landed.rev("clone", "HEAD"), Some(landed.merged.sha.clone()));
        assert_eq!(
            landed.rev("clone", "refs/heads/fix"),
            None,
            "fix is deleted"
        );
    }
}
