//! Dependabot alerts, and PRs bots opened that nobody merged.
//!
//! These only report: fixing them means merging, bumping a dependency, or
//! dismissing an alert that doesn't apply.

use std::collections::BTreeSet;

use anyhow::Result;
use serde_json::Value;

use crate::days;
use crate::gh::Gh;
use crate::http::says;
use crate::release::Findings;

/// How many days a bot's PR may stay open before it's worth a look.
const BOT_PR_DAYS: i64 = 7;

/// The repo's open alerts, or null if it has alerts turned off.
pub fn alerts(gh: &Gh, base: &str) -> Result<Value> {
    match gh.get(&format!("{base}/dependabot/alerts?state=open&per_page=100")) {
        Err(err) if says(&err, "alerts are disabled") => Ok(Value::Null),
        result => result,
    }
}

/// Each of [`alerts`], pending while a young bot or `forge deps` PR fixes it,
/// and bot PRs open for longer than [`BOT_PR_DAYS`].
pub fn check(gh: &Gh, base: &str, alerts: &Value) -> Result<Findings> {
    let pulls = gh.get(&format!("{base}/pulls?state=open&per_page=100"))?;
    let bot_prs: Vec<&Value> = pulls
        .as_array()
        .into_iter()
        .flatten()
        .filter(|pr| pr["user"]["type"] == "Bot")
        .collect();
    // `forge deps` PRs fix alerts too.
    let fixing: Vec<&Value> = pulls
        .as_array()
        .into_iter()
        .flatten()
        .filter(|pr| pr["user"]["type"] == "Bot" || pr["head"]["ref"] == crate::deps::BRANCH)
        .collect();
    let today = days::today();
    let open_for = |pr: &Value| {
        pr["created_at"]
            .as_str()
            .and_then(days::parse)
            .map_or(0, |created| today - created)
    };

    let mut findings = Findings::default();
    let mut fixes = BTreeSet::new();
    for alert in alerts.as_array().into_iter().flatten() {
        let package = alert["dependency"]["package"]["name"]
            .as_str()
            .unwrap_or_default();
        let what = format!(
            "dependabot alert #{}: {package} ({})",
            alert["number"],
            alert["security_advisory"]["severity"]
                .as_str()
                .unwrap_or("unknown")
        );
        // Dependabot's PRs link each package they bump as `[name](url)`;
        // `forge deps` lists them in a table, `| name | from | to |`.
        let fix = fixing.iter().find(|pr| {
            pr["body"].as_str().is_some_and(|body| {
                body.contains(&format!("[{package}]")) || body.contains(&format!("| {package} |"))
            })
        });
        let patched =
            alert["security_vulnerability"]["first_patched_version"]["identifier"].as_str();
        match (fix, patched) {
            (Some(pr), _) => {
                fixes.insert(pr["number"].as_u64());
                let days = open_for(pr);
                if days > BOT_PR_DAYS {
                    findings.problems.push(format!(
                        "{what}: fix in #{} open for {days} days",
                        pr["number"]
                    ));
                } else {
                    findings
                        .pending
                        .push(format!("{what}: fix in #{}", pr["number"]));
                }
            }
            (None, Some(version)) => findings
                .problems
                .push(format!("{what}: fixed in {version}, but no PR bumps it")),
            (None, None) => findings.problems.push(format!(
                "{what}: no fixed version yet; dismiss it if it doesn't affect you"
            )),
        }
    }

    for pr in bot_prs {
        let days = open_for(pr);
        if days > BOT_PR_DAYS && !fixes.contains(&pr["number"].as_u64()) {
            findings.problems.push(format!(
                "#{} by {} open for {days} days: {}",
                pr["number"],
                pr["user"]["login"].as_str().unwrap_or("a bot"),
                pr["title"].as_str().unwrap_or_default()
            ));
        }
    }
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::http::fake::Fake;

    const ALERTS: &str = "repos/me/app/dependabot/alerts?state=open&per_page=100";
    const PULLS: &str = "repos/me/app/pulls?state=open&per_page=100";

    fn alert(number: u64, package: &str, patched: Option<&str>) -> Value {
        json!({
            "number": number,
            "dependency": { "package": { "name": package } },
            "security_advisory": { "severity": "high" },
            "security_vulnerability": {
                "first_patched_version": patched.map(|v| json!({ "identifier": v })),
            },
        })
    }

    /// A PR opened `age` days ago.
    fn pull(number: u64, kind: &str, branch: &str, age: i64, body: &str) -> Value {
        json!({
            "number": number,
            "title": "bump",
            "user": { "type": kind, "login": "dependabot[bot]" },
            "head": { "ref": branch },
            "created_at": format!("{}T00:00:00Z", days::format(days::today() - age)),
            "body": body,
        })
    }

    #[test]
    fn alerts_can_be_off() {
        let fake = Fake::new(&[]);
        let off = "Dependabot alerts are disabled for this repository.";
        fake.refuse("GET", ALERTS, 403, off);
        assert_eq!(alerts(&fake.gh(), "repos/me/app").unwrap(), Value::Null);
        // A token that can't see them doesn't mean they're off.
        fake.refuse("GET", ALERTS, 403, "Resource not accessible");
        assert!(alerts(&fake.gh(), "repos/me/app").is_err());
    }

    #[test]
    fn an_alert_is_pending_while_a_young_pr_names_its_crate() {
        let pulls = json!([
            pull(
                1,
                "Bot",
                "dependabot/a",
                1,
                "Bumps [a](https://x) from 1 to 2"
            ),
            pull(
                2,
                "User",
                crate::deps::BRANCH,
                0,
                "| crate | from | to |\n| b | 1 | 2 |"
            ),
            pull(
                3,
                "Bot",
                "dependabot/c",
                9,
                "Bumps [c](https://x) from 1 to 2"
            ),
            pull(4, "User", "mine", 0, "[d]"),
            pull(5, "Bot", "dependabot/z", 8, "Bumps [z](https://x)"),
            pull(6, "Bot", "dependabot/y", 7, "Bumps [y](https://x)"),
        ]);
        let fake = Fake::new(&[(PULLS, pulls)]);
        let alerts = json!([
            alert(10, "a", Some("2")),
            alert(11, "b", Some("2")),
            alert(12, "c", Some("2")),
            alert(13, "d", Some("2")),
            alert(14, "e", None),
        ]);
        let found = check(&fake.gh(), "repos/me/app", &alerts).unwrap();
        assert_eq!(
            found.pending,
            [
                "dependabot alert #10: a (high): fix in #1",
                "dependabot alert #11: b (high): fix in #2",
            ]
        );
        assert_eq!(
            found.problems,
            [
                "dependabot alert #12: c (high): fix in #3 open for 9 days",
                "dependabot alert #13: d (high): fixed in 2, but no PR bumps it",
                "dependabot alert #14: e (high): no fixed version yet; dismiss it if it doesn't affect you",
                "#5 by dependabot[bot] open for 8 days: bump",
            ]
        );
    }
}
