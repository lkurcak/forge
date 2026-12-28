use std::collections::BTreeMap;
use std::fs;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use crate::cargo::Workspace;
use crate::diff::subset;
use crate::gh::{Gh, beyond_token};
use crate::http::{not_found, says};
use crate::manifest::{Actions, Manifest, Needs, Repo, Ruleset, Runners};
use crate::workflow::{Call, Permissions};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Check,
    Apply {
        /// Also overwrite secrets that already exist, e.g. after renewing a token.
        update_secrets: bool,
    },
}

impl Mode {
    pub const fn applies(self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

/// The built-in ruleset requiring pr-title.yml's check, which skips private
/// repos: a skipped check counts as passed.
const PR_TITLE_RULESET: &str = "require-pr-title";

/// What `forge check` says of an archived repo in the manifest.
pub const ARCHIVED: &str = "archived: take it out of the manifest";

/// What reconciling one repository found.
#[derive(Default)]
pub struct Outcome {
    /// A line per difference found (and fixed, when applying).
    pub drift: Vec<String>,
    /// Sections that couldn't be checked or fixed. Not those the token may
    /// not read: `Gh` keeps them, for the run to say once ([`Gh::unread`]).
    pub errors: Vec<String>,
    /// Sections skipped because the repository can't have them.
    pub skipped: Vec<String>,
    /// Differences forge can't fix itself, like secrets whose values it never sees.
    pub manual: Vec<String>,
    /// Things on their way to being right, like a release waiting on review.
    pub pending: Vec<String>,
    /// Pins of another repo's release that are behind it (`[pins]`), which
    /// `forge bump` opens PRs for.
    pub behind: Vec<String>,
}

/// Compares one repository against the manifest and, in apply mode, fixes it.
///
/// Each section is handled on its own, so one failing doesn't hide drift in the others.
pub fn reconcile(gh: &Gh, manifest: &Manifest, repo: &Repo, mode: Mode) -> Outcome {
    let owner = manifest.owner.as_str();
    let base = format!("repos/{owner}/{}", repo.name);
    let mut outcome = Outcome::default();

    // Everything below needs to know whether the repo is public.
    let actual = match gh.get(&base) {
        Ok(actual) => actual,
        Err(err) => {
            outcome.fail(&err);
            return outcome;
        }
    };
    // An archived repo is read-only, so there's nothing to keep in line, and
    // every write would fail. forge leaves out archived repos everywhere else.
    if actual["archived"] == true {
        outcome.manual.push(ARCHIVED.to_owned());
        return outcome;
    }

    let mut calls = Vec::new();
    for workflow in &manifest.workflows {
        let call = workflow.call(gh, owner, &repo.name);
        calls.push(outcome.value(call).flatten());
    }
    pins_behind(gh, manifest, repo, &mut outcome);
    let public = actual["private"] == false;
    workflows_drift(gh, manifest, repo, &calls, &actual, &mut outcome);

    let needs = manifest.needs(repo, &calls, public);
    outcome
        .manual
        .extend(needs.visibility_problems.iter().cloned());
    let mut missing_workflows = false;
    for (workflow, call) in manifest.workflows.iter().zip(&calls) {
        if call.is_none() && needs.calls.contains(&workflow.name) {
            outcome.manual.push(workflow.missing());
            missing_workflows = true;
        }
    }

    let alerts = outcome.value(crate::dependabot::alerts(gh, &base));
    if !needs.settings.is_empty() {
        let alerts_on = alerts.as_ref().map(|a| !a.is_null());
        let wanted = &needs.settings;
        settings_drift(gh, mode, &base, wanted, &actual, alerts_on, &mut outcome);
    }

    actions_drift(gh, mode, &base, &repo.actions, public, &mut outcome);

    outcome.manual.extend(unprotected_branches(&needs, public));
    let protected = public || manifest.private_protection;
    if protected {
        let mut rulesets = needs.rulesets.clone();
        if !public && rulesets.iter().any(|r| r.name == PR_TITLE_RULESET) {
            rulesets.retain(|r| r.name != PR_TITLE_RULESET);
            outcome.skipped.push(format!(
                "ruleset {PR_TITLE_RULESET} (pr-title skips private repos, so it would always pass)"
            ));
        }
        rulesets_drift(gh, mode, &base, &rulesets, missing_workflows, &mut outcome);
    } else {
        skip_protection(&needs, &mut outcome);
    }

    if !needs.variables.is_empty() || !needs.forbidden_variables.is_empty() {
        let result = variables_drift(gh, mode, &base, &needs);
        outcome.record(result);
    }

    if let Some(runners) = &needs.runners {
        runners_drift(gh, &base, runners, &mut outcome);
    }

    if !needs.secrets.is_empty() || !needs.forbidden_secrets.is_empty() {
        let result = gh
            .get(&format!("{base}/actions/secrets?per_page=100"))
            .and_then(|actual| {
                secrets_drift(gh, mode, owner, repo, &needs, &actual, &mut outcome.manual)
            });
        outcome.record(result);
    }

    if protected && !needs.environments.is_empty() {
        let result = environments_drift(gh, mode, &base, &needs);
        outcome.record(result);
    }

    let full_name = format!("{owner}/{}", repo.name);
    files_drift(gh, &full_name, &needs, &mut outcome);
    sizes_drift(gh, &full_name, &manifest.max_bytes, &mut outcome);

    if let Some(days) = manifest.deps.wait_days {
        match crate::dependabot::cooldowns(gh, &full_name, days) {
            Ok(problems) => outcome.manual.extend(problems),
            Err(err) => outcome.fail(&err),
        }
    }

    if repo.release_tag_prefix.is_some() {
        match crate::release::check(gh, owner, repo, &needs) {
            Ok(findings) => {
                outcome.manual.extend(findings.problems);
                outcome.pending.extend(findings.pending);
            }
            Err(err) => outcome.fail(&err),
        }
    }

    match crate::dependabot::check(gh, &base, alerts.as_ref().unwrap_or(&Value::Null)) {
        Ok(findings) => {
            outcome.manual.extend(findings.problems);
            outcome.pending.extend(findings.pending);
        }
        Err(err) => outcome.fail(&err),
    }

    outcome
}

/// The repo's `[pins]` that are behind the release they pin.
fn pins_behind(gh: &Gh, manifest: &Manifest, repo: &Repo, outcome: &mut Outcome) {
    for (file, pin, latest) in &manifest.pins {
        let Some(latest) = latest else { continue };
        match crate::pins::behind(gh, &manifest.owner, &repo.name, file, pin, latest) {
            Ok(Some(b)) => outcome
                .behind
                .push(crate::pins::describe(file, pin, &b.pinned, latest)),
            Ok(None) => {}
            Err(err) => outcome.fail(&err.context(file.clone())),
        }
    }
}

/// What's wrong with the repo's workflows: its calls of shared workflows,
/// files in .github/workflows that aren't calls or its own, and on private
/// repos its own workflows' jobs that belong on `[runner]`, and (when
/// `private_ci` watches their minutes) workflows that built a commit more
/// than once. Only reported, since the fix is a commit.
fn workflows_drift(
    gh: &Gh,
    manifest: &Manifest,
    repo: &Repo,
    calls: &[Option<Call>],
    actual: &Value,
    outcome: &mut Outcome,
) {
    let owner = manifest.owner.as_str();
    let base = format!("repos/{owner}/{}", repo.name);
    let public = actual["private"] == false;
    let default_branch = actual["default_branch"].as_str().unwrap_or("main");
    let default_token = Permissions::default_token(
        repo.actions
            .workflow
            .get("default_workflow_permissions")
            .and_then(Value::as_str),
    );
    for (workflow, call) in manifest.workflows.iter().zip(calls) {
        if let Some(call) = call {
            outcome
                .manual
                .extend(workflow.problems(call, default_branch, &default_token));
        }
    }
    let full_name = format!("{owner}/{}", repo.name);
    let files = match gh.dir(&full_name, ".github/workflows") {
        Ok(files) => files.unwrap_or_default(),
        Err(err) => {
            outcome.fail(&err);
            return;
        }
    };
    outcome.manual.extend(crate::workflow::file_problems(
        &full_name,
        &files,
        &manifest.workflows,
        calls,
        &repo.own_workflows,
    ));
    if let Some(label) = manifest.runner_label()
        && !public
    {
        for file in repo.own_workflows.iter().filter(|f| files.contains(f)) {
            let billed = gh
                .file(&full_name, &format!(".github/workflows/{file}"), None)
                .and_then(|text| {
                    crate::workflow::billed_jobs(file, &text.unwrap_or_default(), label)
                });
            match billed {
                Ok(found) => outcome.manual.extend(found),
                Err(err) => outcome.fail(&err),
            }
        }
    }
    if !public && manifest.watches_minutes() {
        match crate::runs::duplicates(gh, &base, &files) {
            Ok(found) => outcome.manual.extend(found),
            Err(err) => outcome.fail(&err),
        }
    }
}

impl Outcome {
    fn record(&mut self, result: Result<Vec<String>>) {
        match result {
            Ok(drift) => self.drift.extend(drift),
            Err(err) => self.fail(&err),
        }
    }

    /// What `result` holds, or nothing and its error recorded.
    fn value<T>(&mut self, result: Result<T>) -> Option<T> {
        result.map_err(|err| self.fail(&err)).ok()
    }

    /// Records what kept a section from being checked or fixed, unless it's
    /// a read GitHub refused as beyond the token: that's seldom this repo's
    /// alone, and `gh` has kept it.
    fn fail(&mut self, err: &anyhow::Error) {
        if !beyond_token(err) {
            self.errors.push(format!("{err:#}"));
        }
    }
}

/// What's wrong with the default branch's files: lints the Cargo manifests
/// lack, a library only its own binary uses, commands the Dockerfile lacks,
/// and scripts nothing checks. Only reported, since the fix is a commit.
fn files_drift(gh: &Gh, repo: &str, needs: &Needs, outcome: &mut Outcome) {
    if !needs.lints.is_empty() || needs.forbid_lone_lib {
        match Workspace::read(gh, repo) {
            Ok(Some(workspace)) => {
                outcome.manual.extend(workspace.lint_problems(&needs.lints));
                if needs.forbid_lone_lib {
                    let libs = workspace.lone_libs(gh, repo);
                    let libs = outcome.value(libs).unwrap_or_default();
                    outcome.manual.extend(libs.iter().map(|lib| {
                        format!(
                            "{lib}: only its own main.rs uses it, which hides dead code: declare its modules there"
                        )
                    }));
                }
            }
            Ok(None) => outcome
                .skipped
                .push("crates (no Cargo.toml at the root)".into()),
            Err(err) => outcome.fail(&err),
        }
    }

    if !needs.dockerfile_runs.is_empty() {
        match crate::docker::missing_runs(gh, repo, &needs.dockerfile_runs) {
            Ok(Some(problems)) => outcome.manual.extend(problems),
            Ok(None) => outcome
                .manual
                .push("Dockerfile: missing at the root".into()),
            Err(err) => outcome.fail(&err),
        }
    }

    for tag in &needs.scripts_need {
        let files = outcome.value(gh.files(repo)).unwrap_or_default();
        let scripts = crate::scripts::own(&files);
        if let Some(first) = scripts.first() {
            let more = match scripts.len() {
                1 => String::new(),
                n => format!(" and {} more", n - 1),
            };
            outcome.manual.push(format!(
                "{first}{more}: nothing checks the repo's scripts: have CI do it (`{tag}: true`), or tag it no-{tag}"
            ));
        }
    }
}

/// The default branch's files that have outgrown `[max_bytes]`. Only
/// reported: what to cut is for whoever wrote it to say.
fn sizes_drift(gh: &Gh, repo: &str, max_bytes: &BTreeMap<String, usize>, outcome: &mut Outcome) {
    for (path, max) in max_bytes {
        match gh.file(repo, path, None) {
            Ok(Some(text)) if text.len() > *max => outcome.manual.push(format!(
                "{path}: {} bytes, over the {max} of [max_bytes]",
                text.len()
            )),
            Ok(_) => {}
            Err(err) => outcome.fail(&err),
        }
    }
}

/// Settings for `PATCH /repos/{owner}/{repo}`. `security_and_analysis` goes
/// in a request of its own: GitHub ignores it when other settings change in
/// the same one. Its `dependabot_security_updates` is ignored even there, so
/// it's read and set through `/automated-security-fixes`. `vulnerability_alerts`
/// (Dependabot alerts) isn't a setting GitHub reports at all: whether they're
/// on is `alerts_on`, from asking for them, and unknown if that failed. Each
/// of the four is recorded on its own: one that can't be read hides no other.
fn settings_drift(
    gh: &Gh,
    mode: Mode,
    base: &str,
    settings: &Map<String, Value>,
    actual: &Value,
    alerts_on: Option<bool>,
    outcome: &mut Outcome,
) {
    let mut settings = settings.clone();
    let security = settings.remove("security_and_analysis");
    let alerts = settings.remove("vulnerability_alerts");
    outcome.record(object_drift(
        gh, mode, "settings", &settings, actual, "PATCH", base,
    ));
    if let (Some(alerts), Some(on)) = (alerts, alerts_on) {
        outcome.record(vulnerability_alerts_drift(gh, mode, base, &alerts, on));
    }
    if let Some(mut security) = security {
        // Ignored in the PATCH too, though its own endpoint works.
        let updates = security
            .as_object_mut()
            .and_then(|s| s.remove("dependabot_security_updates"));
        if let Some(updates) = updates {
            outcome.record(security_updates_drift(gh, mode, base, &updates));
        }
        // Private repos without GitHub Advanced Security report no
        // security_and_analysis at all, so an empty table isn't drift.
        if security.as_object().is_some_and(|s| !s.is_empty()) {
            // A public repo always has one, which GitHub leaves out of its
            // answer to a token that may not administer the repo.
            if actual["private"] == false {
                let held = !actual["security_and_analysis"].is_null();
                gh.note_part(base, "security_and_analysis", "administration=read", held);
                if !held {
                    return;
                }
            }
            let security = Map::from_iter([("security_and_analysis".into(), security)]);
            outcome.record(object_drift(
                gh, mode, "settings", &security, actual, "PATCH", base,
            ));
        }
    }
}

/// Dependabot security updates, its PRs fixing what alerts find. Read from
/// their own endpoint: private repos don't report `security_and_analysis`.
fn security_updates_drift(gh: &Gh, mode: Mode, base: &str, wanted: &Value) -> Result<Vec<String>> {
    let wanted = wanted["status"]
        .as_str()
        .context("settings.security_and_analysis.dependabot_security_updates needs a status")?;
    let fixes = format!("{base}/automated-security-fixes");
    let on = match gh.get(&fixes) {
        Ok(state) => state["enabled"] == true,
        Err(err) if not_found(&err) => false,
        Err(err) => return Err(err),
    };
    let found = if on { "enabled" } else { "disabled" };
    if found == wanted {
        return Ok(Vec::new());
    }
    if mode.applies() {
        if wanted == "enabled" {
            // They act on Dependabot alerts, which must be on first.
            gh.api("PUT", &format!("{base}/vulnerability-alerts"), None)?;
            gh.api("PUT", &fixes, None)?;
        } else {
            gh.api("DELETE", &fixes, None)?;
        }
    }
    Ok(vec![format!(
        "settings.security_and_analysis.dependabot_security_updates: expected {wanted}, found {found}"
    )])
}

/// Dependabot alerts, on or off. They're free on private repos too, unlike
/// most of `security_and_analysis`.
fn vulnerability_alerts_drift(
    gh: &Gh,
    mode: Mode,
    base: &str,
    wanted: &Value,
    on: bool,
) -> Result<Vec<String>> {
    let wanted = wanted
        .as_bool()
        .context("settings.vulnerability_alerts must be true or false")?;
    if on == wanted {
        return Ok(Vec::new());
    }
    if mode.applies() {
        let method = if wanted { "PUT" } else { "DELETE" };
        gh.api(method, &format!("{base}/vulnerability-alerts"), None)?;
    }
    Ok(vec![format!(
        "settings.vulnerability_alerts: expected {wanted}, found {on}"
    )])
}

/// The four Actions permission endpoints, each recorded on its own. The
/// allowlist only exists while `allowed_actions` is `selected` (GitHub answers
/// 409 otherwise), so it's set after the permissions that make it so. The
/// approval policy is for public repos: a private one's forks are its own
/// people's.
fn actions_drift(
    gh: &Gh,
    mode: Mode,
    base: &str,
    actions: &Actions,
    public: bool,
    outcome: &mut Outcome,
) {
    let path = format!("{base}/actions/permissions");
    let mut allowed = None;
    if !actions.permissions.is_empty() {
        let result = gh.get(&path).and_then(|actual| {
            allowed = actual.get("allowed_actions").cloned();
            object_drift(
                gh,
                mode,
                "actions",
                &actions.permissions,
                &actual,
                "PUT",
                &path,
            )
        });
        if mode.applies() && result.is_ok() {
            allowed = actions
                .permissions
                .get("allowed_actions")
                .cloned()
                .or(allowed);
        }
        outcome.record(result);
    }

    for (table, wanted, applies) in [
        ("workflow", &actions.workflow, true),
        (
            "fork-pr-contributor-approval",
            &actions.fork_approval,
            public,
        ),
    ] {
        if !applies || wanted.is_empty() {
            continue;
        }
        let path = format!("{path}/{table}");
        let result = gh.get(&path).and_then(|actual| {
            let label = format!("actions.{table}");
            object_drift(gh, mode, &label, wanted, &actual, "PUT", &path)
        });
        outcome.record(result);
    }

    if !actions.allowlist.is_empty() {
        let selected = |value: Option<&Value>| value.and_then(Value::as_str) == Some("selected");
        if selected(allowed.as_ref()) {
            let path = format!("{path}/selected-actions");
            let result = gh.get(&path).and_then(|actual| {
                let label = "actions.selected-actions";
                object_drift(gh, mode, label, &actions.allowlist, &actual, "PUT", &path)
            });
            outcome.record(result);
        } else if !selected(actions.permissions.get("allowed_actions")) {
            // When the manifest does ask for it, that's already reported.
            outcome
                .skipped
                .push("actions.selected-actions (allowed_actions isn't selected)".into());
        }
    }
}

fn object_drift(
    gh: &Gh,
    mode: Mode,
    label: &str,
    expected: &Map<String, Value>,
    actual: &Value,
    method: &str,
    path: &str,
) -> Result<Vec<String>> {
    let expected = Value::Object(expected.clone());
    let drift: Vec<String> = subset(label, &expected, actual)
        .iter()
        .map(ToString::to_string)
        .collect();
    if mode.applies() && !drift.is_empty() {
        gh.api(method, path, Some(&expected))?;
    }
    Ok(drift)
}

/// What others clone and install from a public repo is its default branch, and
/// rulesets are free there: one of them has to be for a branch, or it can be
/// force-pushed. Only reported, as which one is for the manifest to say.
fn unprotected_branches(needs: &Needs, public: bool) -> Option<String> {
    let none = public && needs.rulesets.iter().all(|r| r.body["target"] == "tag");
    none.then(|| {
        "public, and no ruleset of its is for a branch: give it protect-default-branch".to_owned()
    })
}

fn rulesets_drift(
    gh: &Gh,
    mode: Mode,
    base: &str,
    rulesets: &[Ruleset],
    missing_workflows: bool,
    outcome: &mut Outcome,
) {
    if rulesets.is_empty() {
        return;
    }
    match gh.get(&format!(
        "{base}/rulesets?includes_parents=false&per_page=100"
    )) {
        // Free accounts only get rulesets on public repositories.
        Err(err) if says(&err, "Upgrade to GitHub Pro") => {
            outcome
                .skipped
                .push("rulesets (private repos need GitHub Pro)".into());
        }
        Err(err) => outcome.fail(&err),
        Ok(existing) => {
            for ruleset in rulesets {
                // Don't require a check before the repo can run its workflow.
                if mode.applies()
                    && missing_workflows
                    && ruleset.body["rules"].as_array().is_some_and(|rules| {
                        rules
                            .iter()
                            .any(|rule| rule["type"] == "required_status_checks")
                    })
                {
                    outcome.skipped.push(format!(
                        "ruleset {} (install required workflows first)",
                        ruleset.name
                    ));
                    continue;
                }
                outcome.record(ruleset_drift(gh, mode, base, ruleset, &existing));
            }
        }
    }
}

fn ruleset_drift(
    gh: &Gh,
    mode: Mode,
    base: &str,
    ruleset: &Ruleset,
    existing: &Value,
) -> Result<Vec<String>> {
    let label = format!("ruleset {}", ruleset.name);
    let id = existing
        .as_array()
        .context("unexpected rulesets response")?
        .iter()
        .find(|r| r["name"] == ruleset.name.as_str())
        .and_then(|r| r["id"].as_u64());

    let Some(id) = id else {
        if mode.applies() {
            gh.api("POST", &format!("{base}/rulesets"), Some(&ruleset.body))?;
        }
        return Ok(vec![format!("{label}: missing")]);
    };

    let path = format!("{base}/rulesets/{id}");
    let actual = gh.get(&path)?;
    let drift: Vec<String> = subset(&label, &ruleset.body, &actual)
        .iter()
        .map(ToString::to_string)
        .collect();
    if mode.applies() && !drift.is_empty() {
        gh.api("PUT", &path, Some(&ruleset.body))?;
    }
    Ok(drift)
}

fn variables_drift(gh: &Gh, mode: Mode, base: &str, needs: &Needs) -> Result<Vec<String>> {
    let actual = gh.get(&format!("{base}/actions/variables?per_page=100"))?;
    let actual = actual["variables"]
        .as_array()
        .context("unexpected variables response")?;
    let mut drift = Vec::new();

    for (name, value) in &needs.variables {
        let body = serde_json::json!({ "name": name, "value": value });
        match actual.iter().find(|v| v["name"] == name.as_str()) {
            None => {
                drift.push(format!("variable {name}: missing"));
                if mode.applies() {
                    gh.api("POST", &format!("{base}/actions/variables"), Some(&body))?;
                }
            }
            Some(v) if v["value"] != value.as_str() => {
                drift.push(format!(
                    "variable {name}: expected {value:?}, found {}",
                    v["value"]
                ));
                if mode.applies() {
                    gh.api(
                        "PATCH",
                        &format!("{base}/actions/variables/{name}"),
                        Some(&body),
                    )?;
                }
            }
            Some(_) => {}
        }
    }

    for (name, why) in &needs.forbidden_variables {
        if actual.iter().any(|v| v["name"] == name.as_str()) {
            drift.push(format!("variable {name}: shouldn't exist ({why})"));
            if mode.applies() {
                gh.api("DELETE", &format!("{base}/actions/variables/{name}"), None)?;
            }
        }
    }

    Ok(drift)
}

fn runners_drift(gh: &Gh, base: &str, runners: &Runners, outcome: &mut Outcome) {
    match gh.get(&format!("{base}/actions/runners?per_page=100")) {
        Ok(actual) => outcome.manual.extend(runner_problems(runners, &actual)),
        Err(err) => outcome.fail(&err),
    }
}

/// What's wrong with a repo's self-hosted runners, from
/// `/actions/runners`. Only reported: registering or removing one happens
/// on the machine it runs on.
fn runner_problems(needs: &Runners, actual: &Value) -> Vec<String> {
    let runners = actual["runners"].as_array().map_or(&[][..], Vec::as_slice);
    match needs {
        Runners::None => runners
            .iter()
            .map(|r| {
                format!(
                    "runner {}: a public repo's, where anyone's pull request could run code on it; remove it",
                    r["name"].as_str().unwrap_or("?")
                )
            })
            .collect(),
        Runners::Online(label) => {
            let labeled: Vec<&Value> = runners
                .iter()
                .filter(|r| {
                    r["labels"]
                        .as_array()
                        .is_some_and(|l| l.iter().any(|l| l["name"] == label.as_str()))
                })
                .collect();
            if labeled.is_empty() {
                vec![format!(
                    "runner: none labeled {label}, so its jobs wait for one; register one"
                )]
            } else if labeled.iter().all(|r| r["status"] != "online") {
                let names: Vec<&str> = labeled
                    .iter()
                    .map(|r| r["name"].as_str().unwrap_or("?"))
                    .collect();
                vec![format!(
                    "runner {}: offline, so jobs labeled {label} wait for it",
                    names.join(", ")
                )]
            } else {
                Vec::new()
            }
        }
    }
}

/// Rulesets, and environments' deployment policies, need GitHub Pro on private
/// repos, a plan that can lapse without the manifest changing. So a private
/// repo only gets them with `private_protection`; without it both are skipped.
fn skip_protection(needs: &Needs, outcome: &mut Outcome) {
    let sections = [
        ("rulesets", needs.rulesets.is_empty()),
        ("environments", needs.environments.is_empty()),
    ];
    for (section, empty) in sections {
        if !empty {
            outcome.skipped.push(format!(
                "{section} (private repo, without private_protection)"
            ));
        }
    }
}

/// Missing environments are created without protection rules, so the jobs
/// using them run without waiting. Those with `deploy_tags` only accept
/// deployments from refs matching them, and from no branch.
fn environments_drift(gh: &Gh, mode: Mode, base: &str, needs: &Needs) -> Result<Vec<String>> {
    let actual = gh.get(&format!("{base}/environments?per_page=100"))?;
    let actual = actual["environments"]
        .as_array()
        .context("unexpected environments response")?;
    let mut drift = Vec::new();
    for (name, environment) in &needs.environments {
        let path = format!("{base}/environments/{name}");
        let label = format!("environment {name}");
        let tags_only = json!({ "protected_branches": false, "custom_branch_policies": true });
        let existing = actual.iter().find(|e| e["name"] == name.as_str());
        if existing.is_none() {
            drift.push(format!("{label}: missing"));
        }
        if environment.deploy_tags.is_empty() {
            if existing.is_none() && mode.applies() {
                gh.api("PUT", &path, None)?;
            }
            continue;
        }
        let policy = existing.map_or(&Value::Null, |e| &e["deployment_branch_policy"]);

        if *policy != tags_only {
            drift.push(format!(
                "{label}: deployment policy expected tags only, found {policy}"
            ));
            if mode.applies() {
                let body = json!({ "deployment_branch_policy": tags_only });
                gh.api("PUT", &path, Some(&body))?;
            }
        }

        // There's no policy list until the policy above allows custom ones.
        let policies = if *policy == tags_only {
            gh.get(&format!("{path}/deployment-branch-policies?per_page=100"))?
        } else {
            json!({ "branch_policies": [] })
        };
        let policies = policies["branch_policies"]
            .as_array()
            .context("unexpected deployment policies response")?;
        for pattern in &environment.deploy_tags {
            let wanted = json!({ "name": pattern, "type": "tag" });
            if policies.iter().any(|p| subset("", &wanted, p).is_empty()) {
                continue;
            }
            drift.push(format!("{label}: tag {pattern} can't deploy"));
            if mode.applies() {
                gh.api(
                    "POST",
                    &format!("{path}/deployment-branch-policies"),
                    Some(&wanted),
                )?;
            }
        }
        for p in policies {
            let allowed = p["type"] == "tag"
                && environment
                    .deploy_tags
                    .iter()
                    .any(|t| p["name"] == t.as_str());
            if allowed {
                continue;
            }
            drift.push(format!("{label}: {} {} can deploy", p["type"], p["name"]));
            if mode.applies() {
                let id = p["id"]
                    .as_u64()
                    .context("deployment policy without an id")?;
                gh.api(
                    "DELETE",
                    &format!("{path}/deployment-branch-policies/{id}"),
                    None,
                )?;
            }
        }
    }
    Ok(drift)
}

/// Secrets are write-only, so only their presence is checked: missing ones are
/// set from their local files, unwanted ones are left for a human to remove
/// once nothing uses them.
fn secrets_drift(
    gh: &Gh,
    mode: Mode,
    owner: &str,
    repo: &Repo,
    needs: &Needs,
    actual: &Value,
    manual: &mut Vec<String>,
) -> Result<Vec<String>> {
    let names: Vec<&str> = actual["secrets"]
        .as_array()
        .context("unexpected secrets response")?
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    let mut drift = Vec::new();

    let update_existing = matches!(
        mode,
        Mode::Apply {
            update_secrets: true
        }
    );
    for (name, file) in &needs.secrets {
        let exists = names.contains(&name.as_str());
        if exists && !update_existing {
            continue;
        }
        if !file.exists() {
            manual.push(format!(
                "secret {name}: {}, and there's no value at {} to set it from",
                if exists { "can't update" } else { "missing" },
                file.display()
            ));
            continue;
        }
        drift.push(format!(
            "secret {name}: {}",
            if exists { "updated" } else { "missing" }
        ));
        if mode.applies() {
            let value = fs::read(file)
                .with_context(|| format!("reading secret {name} from {}", file.display()))?;
            // Files usually end in a newline, which would break a token.
            let value = value.trim_ascii_end();
            gh.set_secret(&format!("{owner}/{}", repo.name), name, value)?;
        }
    }

    manual.extend(
        needs
            .forbidden_secrets
            .iter()
            .filter(|s| names.contains(&s.as_str()))
            .map(|s| format!("secret {s}: should be removed")),
    );

    Ok(drift)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::gh::Unread;
    use crate::http::fake::Fake;
    use crate::manifest::Environment;

    const BASE: &str = "repos/me/app";
    const APPLY: Mode = Mode::Apply {
        update_secrets: false,
    };

    fn map(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => panic!("not an object"),
        }
    }

    /// What [`settings_drift`] finds of `wanted` in `actual`.
    fn settings(
        gh: &Gh,
        mode: Mode,
        wanted: &Map<String, Value>,
        actual: &Value,
        alerts_on: Option<bool>,
    ) -> Outcome {
        let mut outcome = Outcome::default();
        settings_drift(gh, mode, BASE, wanted, actual, alerts_on, &mut outcome);
        assert_eq!(outcome.errors, Vec::<String>::new());
        outcome
    }

    /// What a section reports with `mode`, and what it sends: `f` runs with a
    /// check first, which must send nothing.
    fn applied(
        fake: &std::sync::Arc<Fake>,
        f: impl Fn(&Gh, Mode) -> Vec<String>,
    ) -> (Vec<String>, Vec<String>) {
        let checked = f(&fake.gh(), Mode::Check);
        assert_eq!(fake.written(), Vec::<String>::new());
        let reported = f(&fake.gh(), APPLY);
        assert_eq!(checked, reported);
        (reported, fake.written())
    }

    #[test]
    fn a_file_past_its_size_is_reported() {
        let fake = Fake::new(&[]);
        fake.files("me/app", &[("CLAUDE.md", "12345"), ("docs/a.md", "1234")]);
        let found = |sizes: &[(&str, usize)]| {
            let sizes = sizes.iter().map(|(p, max)| ((*p).to_owned(), *max));
            let mut outcome = Outcome::default();
            sizes_drift(&fake.gh(), "me/app", &sizes.collect(), &mut outcome);
            assert_eq!(outcome.errors, Vec::<String>::new());
            outcome.manual
        };
        assert_eq!(
            found(&[("CLAUDE.md", 4), ("docs/a.md", 3)]),
            [
                "CLAUDE.md: 5 bytes, over the 4 of [max_bytes]",
                "docs/a.md: 4 bytes, over the 3 of [max_bytes]",
            ]
        );
        // One as long as it may be, and one the repo doesn't have.
        assert_eq!(
            found(&[("CLAUDE.md", 5), ("NOTES.md", 0)]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn scripts_nothing_checks_are_reported() {
        let found = |files: &[(&str, &str)], needs: &Needs| {
            let fake = Fake::new(&[]);
            fake.files("me/app", files);
            let mut outcome = Outcome::default();
            files_drift(&fake.gh(), "me/app", needs, &mut outcome);
            assert_eq!(outcome.errors, Vec::<String>::new());
            outcome.manual
        };
        let needs = Needs {
            scripts_need: vec!["deno".to_owned()],
            ..Needs::default()
        };
        let page = [("src/app.js", ""), ("src/main.rs", ""), ("src/sync.js", "")];
        let told =
            "nothing checks the repo's scripts: have CI do it (`deno: true`), or tag it no-deno";
        assert_eq!(
            found(&page, &needs),
            [format!("src/app.js and 1 more: {told}")]
        );
        assert_eq!(found(&page[..2], &needs), [format!("src/app.js: {told}")]);
        assert_eq!(found(&page[1..2], &needs), Vec::<String>::new());
        assert_eq!(found(&page, &Needs::default()), Vec::<String>::new());
    }

    #[test]
    fn settings_take_a_request_each_where_github_ignores_them_together() {
        let fake = Fake::new(&[(
            "repos/me/app/automated-security-fixes",
            json!({ "enabled": false }),
        )]);
        let wanted = map(json!({
            "has_wiki": false,
            "vulnerability_alerts": true,
            "security_and_analysis": {
                "secret_scanning": { "status": "enabled" },
                "dependabot_security_updates": { "status": "enabled" },
            },
        }));
        let actual = json!({
            "has_wiki": true,
            "security_and_analysis": { "secret_scanning": { "status": "disabled" } },
        });
        let (reported, sent) = applied(&fake, |gh, mode| {
            settings(gh, mode, &wanted, &actual, Some(false)).drift
        });
        assert_eq!(reported.len(), 4, "{reported:?}");
        assert_eq!(
            sent,
            [
                r#"PATCH repos/me/app {"has_wiki":false}"#,
                "PUT repos/me/app/vulnerability-alerts",
                // The updates act on alerts, so those go on first.
                "PUT repos/me/app/vulnerability-alerts",
                "PUT repos/me/app/automated-security-fixes",
                r#"PATCH repos/me/app {"security_and_analysis":{"secret_scanning":{"status":"enabled"}}}"#,
            ]
        );
    }

    #[test]
    fn settings_as_wanted_send_nothing() {
        // No answer for automated-security-fixes: a 404 is off.
        let fake = Fake::new(&[]);
        let wanted = map(json!({
            "has_wiki": false,
            "vulnerability_alerts": true,
            "security_and_analysis": { "dependabot_security_updates": { "status": "disabled" } },
        }));
        // A private repo reports no security_and_analysis.
        let actual = json!({ "has_wiki": false });
        let (reported, sent) = applied(&fake, |gh, mode| {
            settings(gh, mode, &wanted, &actual, Some(true)).drift
        });
        assert_eq!((reported, sent), (Vec::new(), Vec::new()));

        // Alerts that couldn't be read are neither on nor off.
        let (reported, sent) = applied(&fake, |gh, mode| {
            settings(gh, mode, &wanted, &actual, None).drift
        });
        assert_eq!((reported, sent), (Vec::new(), Vec::new()));
    }

    #[test]
    fn a_setting_the_token_may_not_read_hides_no_other() {
        let fake = Fake::new(&[]);
        let admin = "administration=read";
        fake.beyond_token("repos/me/app/automated-security-fixes", admin);
        let wanted = map(json!({
            "has_wiki": false,
            "security_and_analysis": {
                "secret_scanning": { "status": "enabled" },
                "dependabot_security_updates": { "status": "enabled" },
            },
        }));
        // GitHub leaves a public repo's security_and_analysis out of what
        // it gives such a token.
        let actual = json!({ "private": false, "has_wiki": true });
        let unread = |what: &str| Unread {
            what: what.to_owned(),
            needs: Some(admin.to_owned()),
            only_in: Vec::new(),
        };
        let (reported, sent) = applied(&fake, |gh, mode| {
            let outcome = settings(gh, mode, &wanted, &actual, None);
            let unread = [
                unread("automated-security-fixes"),
                unread("security_and_analysis"),
            ];
            assert_eq!(gh.unread(), unread);
            outcome.drift
        });
        assert_eq!(reported, ["settings.has_wiki: expected false, found true"]);
        assert_eq!(sent, [r#"PATCH repos/me/app {"has_wiki":false}"#]);

        // A private repo may have none to report.
        let actual = json!({ "private": true, "has_wiki": false });
        let gh = fake.gh();
        let outcome = settings(&gh, Mode::Check, &wanted, &actual, None);
        assert_eq!(gh.unread(), [unread("automated-security-fixes")]);
        assert_eq!(outcome.drift.len(), 1, "{:?}", outcome.drift);
    }

    #[test]
    fn what_the_token_may_not_read_is_no_error_of_the_repos() {
        let mut outcome = Outcome::default();
        let variables = "repos/me/app/actions/variables?per_page=100";
        let fake = Fake::new(&[]);
        fake.beyond_token(variables, "actions_variables=read");
        let gh = fake.gh();
        outcome.fail(&gh.get(variables).unwrap_err());
        assert_eq!(gh.unread().len(), 1);
        // Writing is refused the same way, but where there's something to
        // write, and that's a repo's own.
        let token = "Resource not accessible by personal access token";
        fake.refuse("PUT", "repos/me/app/topics", 403, token);
        outcome.fail(&gh.api("PUT", "repos/me/app/topics", None).unwrap_err());
        outcome.fail(&gh.get("repos/me/app/nope").unwrap_err());
        assert_eq!(
            outcome.errors,
            [
                format!("PUT repos/me/app/topics: {token} (HTTP 403)"),
                "GET repos/me/app/nope: Not Found (HTTP 404)".to_owned(),
            ]
        );
        assert_eq!(gh.unread().len(), 1);
    }

    #[test]
    fn the_allowlist_waits_for_the_permissions_that_make_it() {
        let permissions = "repos/me/app/actions/permissions";
        let list = "repos/me/app/actions/permissions/selected-actions";
        let actions = Actions {
            permissions: map(json!({ "allowed_actions": "selected" })),
            allowlist: map(json!({ "github_owned_allowed": true })),
            ..Actions::default()
        };
        let fake = Fake::new(&[
            (permissions, json!({ "allowed_actions": "all" })),
            (list, json!({ "github_owned_allowed": false })),
        ]);
        let run = |actions: &Actions, mode| {
            let mut outcome = Outcome::default();
            actions_drift(&fake.gh(), mode, BASE, actions, true, &mut outcome);
            assert_eq!(outcome.errors, Vec::<String>::new());
            (outcome.drift.len(), outcome.skipped.len(), fake.asked())
        };
        // There's no list to read while every action is allowed.
        assert_eq!(
            run(&actions, Mode::Check),
            (1, 0, vec![format!("GET {permissions}")])
        );
        assert_eq!(
            run(&actions, APPLY),
            (
                2,
                0,
                vec![
                    format!("GET {permissions}"),
                    format!(r#"PUT {permissions} {{"allowed_actions":"selected"}}"#),
                    format!("GET {list}"),
                    format!(r#"PUT {list} {{"github_owned_allowed":true}}"#),
                ]
            )
        );
        let unselected = Actions {
            permissions: map(json!({ "allowed_actions": "all" })),
            ..actions
        };
        assert_eq!(
            run(&unselected, APPLY),
            (0, 1, vec![format!("GET {permissions}")])
        );
    }

    #[test]
    fn only_public_repos_have_forks_to_approve() {
        let path = "repos/me/app/actions/permissions/fork-pr-contributor-approval";
        let actions = Actions {
            fork_approval: map(json!({ "approval_policy": "all_external_contributors" })),
            ..Actions::default()
        };
        let fake = Fake::new(&[(
            path,
            json!({ "approval_policy": "first_time_contributors" }),
        )]);
        let run = |public| {
            let mut outcome = Outcome::default();
            actions_drift(&fake.gh(), APPLY, BASE, &actions, public, &mut outcome);
            assert_eq!(outcome.errors, Vec::<String>::new());
            (outcome.drift, fake.asked())
        };
        assert_eq!(run(false), (vec![], vec![]));
        let (drift, asked) = run(true);
        assert_eq!(
            drift,
            [
                "actions.fork-pr-contributor-approval.approval_policy: expected \
                 \"all_external_contributors\", found \"first_time_contributors\""
            ]
        );
        assert_eq!(
            asked,
            [
                format!("GET {path}"),
                format!(r#"PUT {path} {{"approval_policy":"all_external_contributors"}}"#),
            ]
        );
    }

    fn ruleset(name: &str, rule: &str) -> Ruleset {
        Ruleset {
            name: name.to_owned(),
            body: json!({ "name": name, "rules": [{ "type": rule }] }),
        }
    }

    const RULESETS: &str = "repos/me/app/rulesets?includes_parents=false&per_page=100";

    #[test]
    fn a_public_repo_needs_a_ruleset_on_a_branch() {
        let reported = |public, targets: &[&str]| {
            let rulesets = targets.iter().map(|target| Ruleset {
                name: (*target).to_owned(),
                body: json!({ "target": target }),
            });
            let needs = Needs {
                rulesets: rulesets.collect(),
                ..Needs::default()
            };
            unprotected_branches(&needs, public).is_some()
        };
        assert!(reported(true, &[]));
        assert!(reported(true, &["tag"]));
        assert!(!reported(true, &["tag", "branch"]));
        assert!(!reported(false, &[]));
    }

    #[test]
    fn rulesets_are_made_or_brought_in_line() {
        let fake = Fake::new(&[
            (
                RULESETS,
                json!([
                    { "id": 1, "name": "same" },
                    { "id": 2, "name": "other" },
                ]),
            ),
            (
                "repos/me/app/rulesets/1",
                json!({ "id": 1, "name": "same", "rules": [{ "type": "deletion" }] }),
            ),
            (
                "repos/me/app/rulesets/2",
                json!({ "id": 2, "name": "other", "rules": [{ "type": "update" }] }),
            ),
        ]);
        let wanted = [
            ruleset("same", "deletion"),
            ruleset("other", "deletion"),
            ruleset("new", "deletion"),
        ];
        let (reported, sent) = applied(&fake, |gh, mode| {
            let mut outcome = Outcome::default();
            rulesets_drift(gh, mode, BASE, &wanted, false, &mut outcome);
            assert_eq!(outcome.errors, Vec::<String>::new());
            outcome.drift
        });
        assert_eq!(reported.len(), 2, "{reported:?}");
        assert!(reported[0].starts_with("ruleset other"), "{reported:?}");
        assert_eq!(reported[1], "ruleset new: missing");
        assert_eq!(
            sent,
            [
                r#"PUT repos/me/app/rulesets/2 {"name":"other","rules":[{"type":"deletion"}]}"#,
                r#"POST repos/me/app/rulesets {"name":"new","rules":[{"type":"deletion"}]}"#,
            ]
        );
    }

    #[test]
    fn a_ruleset_waits_for_the_workflow_it_requires() {
        let fake = Fake::new(&[(RULESETS, json!([]))]);
        let wanted = [ruleset("require-ci", "required_status_checks")];
        let run = |mode| {
            let mut outcome = Outcome::default();
            rulesets_drift(&fake.gh(), mode, BASE, &wanted, true, &mut outcome);
            (outcome.drift, outcome.skipped, fake.written().len())
        };
        let missing = vec!["ruleset require-ci: missing".to_owned()];
        assert_eq!(run(Mode::Check), (missing, vec![], 0));
        let skipped = "ruleset require-ci (install required workflows first)";
        assert_eq!(run(APPLY), (vec![], vec![skipped.to_owned()], 0));
    }

    #[test]
    fn rulesets_a_plan_leaves_out_are_skipped() {
        let fake = Fake::new(&[]);
        let run = |message: &str| {
            fake.refuse("GET", RULESETS, 403, message);
            let mut outcome = Outcome::default();
            let wanted = [ruleset("r", "deletion")];
            rulesets_drift(&fake.gh(), APPLY, BASE, &wanted, false, &mut outcome);
            (outcome.skipped.len(), outcome.errors.len())
        };
        let plan = "Upgrade to GitHub Pro or make this repository public to enable this feature.";
        assert_eq!(run(plan), (1, 0));
        assert_eq!(run("Resource not accessible"), (0, 1));
    }

    #[test]
    fn variables_are_made_changed_and_deleted() {
        let fake = Fake::new(&[(
            "repos/me/app/actions/variables?per_page=100",
            json!({ "variables": [
                { "name": "SAME", "value": "1" },
                { "name": "OTHER", "value": "1" },
                { "name": "BANNED", "value": "1" },
                { "name": "OWN", "value": "1" },
            ] }),
        )]);
        let variable = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let needs = Needs {
            variables: BTreeMap::from([
                variable("SAME", "1"),
                variable("OTHER", "2"),
                variable("NEW", "3"),
            ]),
            forbidden_variables: BTreeMap::from([
                variable("BANNED", "it's public"),
                variable("ABSENT", "it's public"),
            ]),
            ..Needs::default()
        };
        let (reported, sent) = applied(&fake, |gh, mode| {
            variables_drift(gh, mode, BASE, &needs).unwrap()
        });
        assert_eq!(
            reported,
            [
                "variable NEW: missing",
                "variable OTHER: expected \"2\", found \"1\"",
                "variable BANNED: shouldn't exist (it's public)",
            ]
        );
        assert_eq!(
            sent,
            [
                r#"POST repos/me/app/actions/variables {"name":"NEW","value":"3"}"#,
                r#"PATCH repos/me/app/actions/variables/OTHER {"name":"OTHER","value":"2"}"#,
                "DELETE repos/me/app/actions/variables/BANNED",
            ]
        );
    }

    #[test]
    fn environments_take_deployments_from_their_tags_alone() {
        let tags_only = json!({ "protected_branches": false, "custom_branch_policies": true });
        let fake = Fake::new(&[
            (
                "repos/me/app/environments?per_page=100",
                json!({ "environments": [
                    { "name": "release", "deployment_branch_policy": tags_only },
                    { "name": "open", "deployment_branch_policy": null },
                ] }),
            ),
            (
                "repos/me/app/environments/release/deployment-branch-policies?per_page=100",
                json!({ "branch_policies": [
                    { "id": 1, "name": "v*", "type": "tag" },
                    { "id": 2, "name": "main", "type": "branch" },
                ] }),
            ),
        ]);
        let environment = |name: &str, tags: &[&str]| {
            let deploy_tags = tags.iter().map(ToString::to_string).collect();
            (name.to_owned(), Environment { deploy_tags })
        };
        let needs = Needs {
            environments: BTreeMap::from([
                environment("new", &[]),
                environment("open", &["v*"]),
                environment("release", &["v*", "w*"]),
            ]),
            ..Needs::default()
        };
        let (reported, sent) = applied(&fake, |gh, mode| {
            environments_drift(gh, mode, BASE, &needs).unwrap()
        });
        assert_eq!(
            reported,
            [
                "environment new: missing",
                "environment open: deployment policy expected tags only, found null",
                "environment open: tag v* can't deploy",
                "environment release: tag w* can't deploy",
                "environment release: \"branch\" \"main\" can deploy",
            ]
        );
        let policies = "deployment-branch-policies";
        assert_eq!(
            sent,
            [
                "PUT repos/me/app/environments/new".to_owned(),
                format!(
                    "PUT repos/me/app/environments/open {}",
                    json!({ "deployment_branch_policy": tags_only })
                ),
                format!(
                    r#"POST repos/me/app/environments/open/{policies} {{"name":"v*","type":"tag"}}"#
                ),
                format!(
                    r#"POST repos/me/app/environments/release/{policies} {{"name":"w*","type":"tag"}}"#
                ),
                format!("DELETE repos/me/app/environments/release/{policies}/2"),
            ]
        );
    }

    #[test]
    fn secrets_are_set_from_their_files() {
        let dir = std::env::temp_dir().join(format!("forge-secrets-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("token"), "abc\n").unwrap();
        let path = dir.join("forge.toml");
        fs::write(&path, "owner = \"me\"\n[repos.app]\n").unwrap();
        let manifest = Manifest::load(&path).unwrap();
        let secret = |name: &str, file: &str| (name.to_owned(), dir.join(file));
        let needs = Needs {
            secrets: BTreeMap::from([
                secret("HAS", "token"),
                secret("LOST", "nope"),
                secret("NEW", "token"),
            ]),
            forbidden_secrets: vec!["OLD".to_owned(), "ABSENT".to_owned()],
            ..Needs::default()
        };
        let actual = json!({ "secrets": [{ "name": "HAS" }, { "name": "OLD" }] });
        let fake = Fake::new(&[]);
        let run = |mode| {
            let (gh, repo) = (fake.gh(), &manifest.repos[0]);
            let mut manual = Vec::new();
            let drift = secrets_drift(&gh, mode, "me", repo, &needs, &actual, &mut manual).unwrap();
            assert_eq!(manual.len(), 2, "{manual:?}");
            assert!(manual[0].starts_with("secret LOST: missing"), "{manual:?}");
            assert_eq!(manual[1], "secret OLD: should be removed");
            (drift, fake.written())
        };
        let new = "secret NEW: missing".to_owned();
        let set = |name: &str| format!("SECRET me/app {name}=\"abc\"");
        assert_eq!(run(Mode::Check), (vec![new.clone()], vec![]));
        assert_eq!(run(APPLY), (vec![new.clone()], vec![set("NEW")]));
        let update = Mode::Apply {
            update_secrets: true,
        };
        assert_eq!(
            run(update),
            (
                vec!["secret HAS: updated".to_owned(), new],
                vec![set("HAS"), set("NEW")]
            )
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    fn runners(list: &[(&str, &str, &[&str])]) -> Value {
        let runners: Vec<Value> = list
            .iter()
            .map(|(name, status, labels)| {
                let labels: Vec<Value> = labels.iter().map(|l| json!({ "name": l })).collect();
                json!({ "name": name, "status": status, "labels": labels })
            })
            .collect();
        json!({ "total_count": runners.len(), "runners": runners })
    }

    #[test]
    fn private_repos_need_one_labeled_runner_online() {
        let home = Runners::Online("home".to_owned());
        let online = runners(&[
            ("home-app", "online", &["self-hosted", "home"]),
            ("old", "offline", &["self-hosted", "home"]),
        ]);
        assert_eq!(runner_problems(&home, &online), Vec::<String>::new());

        let offline = runners(&[("home-app", "offline", &["self-hosted", "home"])]);
        let problems = runner_problems(&home, &offline);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("home-app: offline"), "{problems:?}");

        let other = runners(&[("gpu", "online", &["self-hosted", "gpu"])]);
        let problems = runner_problems(&home, &other);
        assert!(problems[0].contains("none labeled home"), "{problems:?}");
        assert_eq!(runner_problems(&home, &runners(&[])).len(), 1);
    }

    /// What [`workflows_drift`] says of a repo with a build.yml of its own on
    /// GitHub's runner, with `manifest` at the top of the manifest.
    fn own_workflow(name: &str, manifest: &str, private: bool) -> Vec<String> {
        let path = std::env::temp_dir().join(format!("forge-{name}-{}.toml", std::process::id()));
        let app = "[repos.app]\nown_workflows = [\"build.yml\"]\n";
        fs::write(&path, format!("owner = \"me\"\n{manifest}\n{app}")).unwrap();
        let manifest = Manifest::load(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let fake = Fake::new(&[]);
        let job = "on: push\njobs:\n  x:\n    runs-on: ubuntu-latest\n";
        fake.files("me/app", &[(".github/workflows/build.yml", job)]);
        let mut outcome = Outcome::default();
        let actual = json!({ "private": private, "default_branch": "main" });
        let repo = &manifest.repos[0];
        workflows_drift(&fake.gh(), &manifest, repo, &[], &actual, &mut outcome);
        assert_eq!(outcome.errors, Vec::<String>::new());
        outcome.manual
    }

    #[test]
    fn a_private_repos_own_workflow_belongs_on_the_runner() {
        let runner = "[runner]\nlabel = \"home\"";
        let private = own_workflow("own-private", runner, true);
        assert_eq!(private.len(), 1, "{private:?}");
        assert!(private[0].contains("build.yml: private repo, so job x"));
        assert_eq!(
            own_workflow("own-public", runner, false),
            Vec::<String>::new()
        );
        assert_eq!(own_workflow("own-without", "", true), Vec::<String>::new());
    }

    #[test]
    fn public_repos_need_no_runner_at_all() {
        assert_eq!(
            runner_problems(&Runners::None, &runners(&[])),
            Vec::<String>::new()
        );
        let problems = runner_problems(
            &Runners::None,
            &runners(&[("home-app", "online", &["self-hosted"])]),
        );
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("home-app"), "{problems:?}");
    }
}
