use std::fs;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use crate::cargo::Workspace;
use crate::diff::subset;
use crate::gh::Gh;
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
    /// Sections that couldn't be checked or fixed.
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
            outcome.errors.push(format!("{err:#}"));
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
        let call = match workflow.call(gh, owner, &repo.name) {
            Ok(call) => call,
            Err(err) => {
                outcome.errors.push(format!("{err:#}"));
                None
            }
        };
        calls.push(call);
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

    if !needs.settings.is_empty() {
        let result = settings_drift(gh, mode, &base, &needs.settings, &actual);
        outcome.record(result);
    }

    actions_drift(gh, mode, &base, &repo.actions, &mut outcome);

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

    files_drift(gh, &format!("{owner}/{}", repo.name), &needs, &mut outcome);

    if repo.release_tag_prefix.is_some() {
        match crate::release::check(gh, owner, repo, &needs) {
            Ok(findings) => {
                outcome.manual.extend(findings.problems);
                outcome.pending.extend(findings.pending);
            }
            Err(err) => outcome.errors.push(format!("{err:#}")),
        }
    }

    match crate::dependabot::check(gh, &base) {
        Ok(findings) => {
            outcome.manual.extend(findings.problems);
            outcome.pending.extend(findings.pending);
        }
        Err(err) => outcome.errors.push(format!("{err:#}")),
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
            Err(err) => outcome.errors.push(format!("{file}: {err:#}")),
        }
    }
}

/// What's wrong with the repo's workflows: its calls of shared workflows,
/// files in .github/workflows that aren't calls or its own, and (on private
/// repos, when `private_ci` watches their minutes) workflows that built a
/// commit more than once. Only reported, since the fix is a commit.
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
            outcome.errors.push(format!("{err:#}"));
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
    if !public && manifest.watches_minutes() {
        match crate::runs::duplicates(gh, &base, &files) {
            Ok(found) => outcome.manual.extend(found),
            Err(err) => outcome.errors.push(format!("{err:#}")),
        }
    }
}

impl Outcome {
    fn record(&mut self, result: Result<Vec<String>>) {
        match result {
            Ok(drift) => self.drift.extend(drift),
            Err(err) => self.errors.push(format!("{err:#}")),
        }
    }
}

/// What the default branch's files lack: lints in the Cargo manifests, and
/// commands in the Dockerfile. Only reported, since the fix is a commit.
fn files_drift(gh: &Gh, repo: &str, needs: &Needs, outcome: &mut Outcome) {
    if !needs.lints.is_empty() {
        match Workspace::read(gh, repo) {
            Ok(Some(workspace)) => outcome.manual.extend(workspace.lint_problems(&needs.lints)),
            Ok(None) => outcome
                .skipped
                .push("lints (no Cargo.toml at the root)".into()),
            Err(err) => outcome.errors.push(format!("{err:#}")),
        }
    }

    if !needs.dockerfile_runs.is_empty() {
        match crate::docker::missing_runs(gh, repo, &needs.dockerfile_runs) {
            Ok(Some(problems)) => outcome.manual.extend(problems),
            Ok(None) => outcome
                .manual
                .push("Dockerfile: missing at the root".into()),
            Err(err) => outcome.errors.push(format!("{err:#}")),
        }
    }
}

/// Settings for `PATCH /repos/{owner}/{repo}`. `security_and_analysis` goes
/// in a request of its own: GitHub ignores it when other settings change in
/// the same one. Its `dependabot_security_updates` is ignored even there, so
/// it's read and set through `/automated-security-fixes`. `vulnerability_alerts`
/// (Dependabot alerts) isn't a setting GitHub reports at all; it has an
/// endpoint of its own.
fn settings_drift(
    gh: &Gh,
    mode: Mode,
    base: &str,
    settings: &Map<String, Value>,
    actual: &Value,
) -> Result<Vec<String>> {
    let mut settings = settings.clone();
    let security = settings.remove("security_and_analysis");
    let alerts = settings.remove("vulnerability_alerts");
    let mut drift = object_drift(gh, mode, "settings", &settings, actual, "PATCH", base)?;
    if let Some(alerts) = alerts {
        drift.extend(vulnerability_alerts_drift(gh, mode, base, &alerts)?);
    }
    if let Some(mut security) = security {
        // Ignored in the PATCH too, though its own endpoint works.
        let updates = security
            .as_object_mut()
            .and_then(|s| s.remove("dependabot_security_updates"));
        if let Some(updates) = updates {
            drift.extend(security_updates_drift(gh, mode, base, &updates)?);
        }
        // Private repos without GitHub Advanced Security report no
        // security_and_analysis at all, so an empty table isn't drift.
        if security.as_object().is_some_and(|s| !s.is_empty()) {
            let security = Map::from_iter([("security_and_analysis".into(), security)]);
            drift.extend(object_drift(
                gh, mode, "settings", &security, actual, "PATCH", base,
            )?);
        }
    }
    Ok(drift)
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
        Err(err) if err.to_string().contains("(HTTP 404)") => false,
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

/// Dependabot alerts, on or off. Their endpoint answers 204 when they're on
/// and 404 when they're off. They're free on private repos too, unlike most
/// of `security_and_analysis`.
fn vulnerability_alerts_drift(
    gh: &Gh,
    mode: Mode,
    base: &str,
    wanted: &Value,
) -> Result<Vec<String>> {
    let wanted = wanted
        .as_bool()
        .context("settings.vulnerability_alerts must be true or false")?;
    let path = format!("{base}/vulnerability-alerts");
    let on = match gh.get(&path) {
        Ok(_) => true,
        Err(err) if err.to_string().contains("(HTTP 404)") => false,
        Err(err) => return Err(err),
    };
    if on == wanted {
        return Ok(Vec::new());
    }
    if mode.applies() {
        gh.api(if wanted { "PUT" } else { "DELETE" }, &path, None)?;
    }
    Ok(vec![format!(
        "settings.vulnerability_alerts: expected {wanted}, found {on}"
    )])
}

/// The three Actions permission endpoints, each recorded on its own. The
/// allowlist only exists while `allowed_actions` is `selected` (GitHub answers
/// 409 otherwise), so it's set after the permissions that make it so.
fn actions_drift(gh: &Gh, mode: Mode, base: &str, actions: &Actions, outcome: &mut Outcome) {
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

    if !actions.workflow.is_empty() {
        let path = format!("{path}/workflow");
        let result = gh.get(&path).and_then(|actual| {
            object_drift(
                gh,
                mode,
                "actions.workflow",
                &actions.workflow,
                &actual,
                "PUT",
                &path,
            )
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
        Err(err) if err.to_string().contains("Upgrade to GitHub Pro") => {
            outcome
                .skipped
                .push("rulesets (private repos need GitHub Pro)".into());
        }
        Err(err) => outcome.errors.push(format!("{err:#}")),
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
        Err(err) => outcome.errors.push(format!("{err:#}")),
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
