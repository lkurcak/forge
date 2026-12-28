//! The owner's open PRs in microsoft/winget-pkgs, and whose turn each is.
//!
//! winget's pipeline and moderators speak through labels, whose descriptions
//! come with them. forge only knows which ones ask nothing of the author:
//! any other, a new one too, is for the owner to look into.

use std::fmt::Write as _;
use std::process::ExitCode;

use anyhow::Result;
use serde_json::Value;

use crate::days;
use crate::gh::Gh;

pub const REPO: &str = "microsoft/winget-pkgs";

/// Without news for this many days, waiting for a reviewer is worth a look.
const QUIET_DAYS: i64 = 14;

/// Of a reviewer's comment, about as much as fits a screen.
const COMMENT_CHARS: usize = 2000;

/// Labels that say how far a PR is, or what's in it. `Validation-Guide` comes
/// with any other finding, and its comment asks for changes even where only a
/// reviewer can go on.
const NEUTRAL: [&str; 15] = [
    "Azure-Pipeline-Passed",
    "Validation-Completed",
    "Manual-Validation-Completed",
    "Moderator-Approved",
    "Merge-Ready",
    "Publish-Pipeline-Succeeded",
    "New-Manifest",
    "New-Package",
    "New-Version",
    "Package-Update",
    "Manifest-Only-Metadata",
    "Validation-Guide",
    "Validation-InstallationMetadata-Update",
    "Validation-Skip-Automations",
    "Dependencies",
];
const NEUTRAL_PREFIXES: [&str; 3] = ["Waived-", "Retry-", "size-"];

/// Labels that winget's people, or its pipeline, have to clear.
const THEIRS: [&str; 13] = [
    "Needs-Attention",
    "Needs-Triage",
    "Needs-Review",
    "Needs-Manual-Review",
    "Needs-Manual-Merge",
    "Error-Analysis-Timeout",
    "Timeout-Retry",
    "Validation-Retry",
    "Validation-Domain",
    "Validation-Unapproved-URL",
    "Validate-Domain-Installer",
    "Validation-Agreement-Domain",
    "Validation-Hash-Flagged",
];
const THEIR_PREFIXES: [&str; 2] = ["Policy-Test-", "Internal-Error"];

#[derive(Debug, PartialEq, Eq)]
pub struct Status {
    /// Whether the owner should look into it, rather than wait.
    pub yours: bool,
    pub text: String,
}

/// Whose turn `pr` is, one of the search API's items, and why.
pub fn status(pr: &Value, today: i64) -> Status {
    let is = |name: &str, names: &[&str], prefixes: &[&str]| {
        names.contains(&name) || prefixes.iter().any(|p| name.starts_with(p))
    };
    let mut names = Vec::new();
    let mut yours = Vec::new();
    let mut theirs = Vec::new();
    for label in pr["labels"].as_array().into_iter().flatten() {
        let name = label["name"].as_str().unwrap_or_default();
        names.push(name);
        if is(name, &NEUTRAL, &NEUTRAL_PREFIXES) {
            continue;
        }
        let said = match (name, label["description"].as_str().unwrap_or_default()) {
            ("Needs-Author-Feedback", _) => {
                "Needs-Author-Feedback (a bot closes it 10 days after that, unless you answer)"
                    .to_owned()
            }
            (_, "") => name.to_owned(),
            (_, description) => format!("{name} ({})", description.trim().trim_end_matches('.')),
        };
        if is(name, &THEIRS, &THEIR_PREFIXES) {
            theirs.push(said);
        } else {
            yours.push(said);
        }
    }

    let has = |name: &str| names.contains(&name);
    if !yours.is_empty() {
        let text = format!("look into {}", yours.join(", "));
        return Status { yours: true, text };
    }
    let mut text = if !theirs.is_empty() {
        format!("waiting for winget's reviewers: {}", theirs.join(", "))
    } else if has("Moderator-Approved") {
        "approved, and about to be merged".to_owned()
    } else if has("Azure-Pipeline-Passed") || has("Validation-Completed") {
        "validated, waiting for a moderator to approve it".to_owned()
    } else {
        "waiting for winget's validation".to_owned()
    };
    let quiet = pr["updated_at"]
        .as_str()
        .and_then(days::parse)
        .map_or(0, |updated| today - updated);
    let stuck = quiet >= QUIET_DAYS;
    if stuck {
        write!(text, ", without news for {quiet} days").expect("writing to a String");
    }
    Status { yours: stuck, text }
}

/// Lists the open PRs for the owner's packages (`{owner}.{repo}`), or for
/// those of `repos`, each with whose turn it is and the last thing a person
/// other than its author wrote there. Fails if one is the owner's to look into.
pub fn run(gh: &Gh, owner: &str, repos: &[String]) -> Result<ExitCode> {
    let (text, yours) = list(gh, owner, repos, days::today())?;
    println!("{text}");
    Ok(if yours {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn list(gh: &Gh, owner: &str, repos: &[String], today: i64) -> Result<(String, bool)> {
    let query = format!("repo:{REPO}+is:pr+is:open+in:title+{owner}&per_page=100");
    let found = gh.get(&format!("search/issues?q={query}"))?;
    let mut blocks = Vec::new();
    let mut any_yours = false;
    for pr in found["items"].as_array().into_iter().flatten() {
        let title = pr["title"].as_str().unwrap_or_default();
        if !names_package(title, owner, repos) {
            continue;
        }
        let Status { yours, text } = status(pr, today);
        any_yours |= yours;
        let number = &pr["number"];
        let mut block = format!(
            "{} {}\n    https://github.com/{REPO}/pull/{number}\n    {}",
            if yours { "✗" } else { "✓" },
            printable(title),
            printable(&text)
        );
        if let Some(comment) = last_comment(gh, pr)? {
            write!(block, "\n    {comment}")?;
        }
        blocks.push(block);
    }
    if blocks.is_empty() {
        blocks.push(format!("no open pull requests in {REPO}"));
    }
    Ok((blocks.join("\n"), any_yours))
}

/// Whether a word of `title` is one of the owner's packages, or of `repos`' if
/// there are any. winget's ids don't mind the case.
fn names_package(title: &str, owner: &str, repos: &[String]) -> bool {
    title.split_whitespace().any(|word| {
        word.split_once('.').is_some_and(|(publisher, name)| {
            publisher.eq_ignore_ascii_case(owner)
                && (repos.is_empty() || repos.iter().any(|r| r.eq_ignore_ascii_case(name)))
        })
    })
}

/// What a person other than the PR's author wrote there last, quoted. The
/// bots' comments only say what the labels do.
fn last_comment(gh: &Gh, pr: &Value) -> Result<Option<String>> {
    let count = pr["comments"].as_u64().unwrap_or_default();
    if count == 0 {
        return Ok(None);
    }
    // Oldest first, whatever one asks for: the last page has the newest.
    let page = count.div_ceil(100);
    let path = format!(
        "repos/{REPO}/issues/{}/comments?per_page=100&page={page}",
        pr["number"]
    );
    let comments = gh.get(&path)?;
    let comment = comments.as_array().into_iter().flatten().rfind(|c| {
        c["user"]["type"] == "User"
            && c["user"]["login"] != "wingetbot"
            && c["user"]["login"] != pr["user"]["login"]
    });
    Ok(comment.map(|c| {
        let body = printable(c["body"].as_str().unwrap_or_default());
        let mut text = format!(
            "{} wrote on {}:",
            c["user"]["login"].as_str().unwrap_or_default(),
            c["created_at"]
                .as_str()
                .and_then(|at| at.get(..10))
                .unwrap_or_default()
        );
        let cut: String = body.chars().take(COMMENT_CHARS).collect();
        for line in cut.trim().lines() {
            write!(text, "\n    > {line}").expect("writing to a String");
        }
        if cut.len() < body.len() {
            text.push_str("\n    > …");
        }
        text
    }))
}

/// Without the escape sequences that could write to the terminal: anyone can
/// comment there.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::http::fake::Fake;

    const SEARCH: &str = "search/issues?q=repo:microsoft/winget-pkgs+is:pr+is:open+in:title+me\
                          &per_page=100";

    /// A PR last updated on 2026-12-28, with these labels.
    fn pr(labels: &[(&str, &str)]) -> Value {
        let labels: Vec<Value> = labels
            .iter()
            .map(|(name, description)| json!({ "name": name, "description": description }))
            .collect();
        json!({
            "number": 9,
            "title": "New version: me.app version 1.2.0",
            "updated_at": "2026-12-28T04:44:59Z",
            "user": { "login": "me" },
            "comments": 0,
            "labels": labels,
        })
    }

    fn after(days: i64, labels: &[(&str, &str)]) -> (bool, String) {
        let today = days::parse("2026-12-28").unwrap() + days;
        let status = status(&pr(labels), today);
        (status.yours, status.text)
    }

    #[test]
    fn the_labels_say_whose_turn_it_is() {
        let passed = ("Azure-Pipeline-Passed", "Validation pipeline passed.");
        let guide = ("Validation-Guide", "Something happened during validation.");
        let policy = ("Policy-Test-1.2", "Requires manual review.");
        let wait = |text: &str| (false, text.to_owned());
        let look = |text: &str| (true, text.to_owned());

        assert_eq!(after(0, &[]), wait("waiting for winget's validation"));
        assert_eq!(
            after(0, &[passed]),
            wait("validated, waiting for a moderator to approve it")
        );
        assert_eq!(
            after(0, &[passed, ("Moderator-Approved", "")]),
            wait("approved, and about to be merged")
        );
        let review = "waiting for winget's reviewers: Policy-Test-1.2 (Requires manual review)";
        assert_eq!(after(13, &[passed, policy, guide]), wait(review));
        assert_eq!(
            after(14, &[passed, policy, guide]),
            look(&format!("{review}, without news for 14 days"))
        );
        // The author's turn comes before the reviewers', and a label forge
        // has never heard of is the owner's to look into.
        assert_eq!(
            after(0, &[passed, policy, ("Needs-Author-Feedback", "x")]),
            look(
                "look into Needs-Author-Feedback (a bot closes it 10 days after that, unless \
                 you answer)"
            )
        );
        assert_eq!(
            after(0, &[("Brand-New", "Says why."), ("Other-New", "")]),
            look("look into Brand-New (Says why), Other-New")
        );
    }

    #[test]
    fn lists_the_owners_prs_with_the_last_word_of_a_person() {
        let fake = Fake::new(&[(SEARCH, json!({ "items": [] }))]);
        let today = days::parse("2026-12-28").unwrap();
        let listed = |repos: &[&str]| {
            let repos: Vec<String> = repos.iter().map(ToString::to_string).collect();
            list(&fake.gh(), "me", &repos, today).unwrap()
        };
        let none = "no open pull requests in microsoft/winget-pkgs";
        assert_eq!(listed(&[]), (none.to_owned(), false));

        let mut mine = pr(&[("Needs-Author-Feedback", "")]);
        mine["comments"] = json!(104);
        let mut others = pr(&[]);
        others["title"] = json!("New version: Some.app version 1.2.0 for me");
        fake.answer("GET", SEARCH, 200, &json!({ "items": [mine, others] }));
        let said = |login: &str, kind: &str, body: &str| {
            json!({
                "user": { "login": login, "type": kind },
                "created_at": "2026-12-17T19:54:31Z",
                "body": body,
            })
        };
        let comments = json!([
            said("mod", "User", "An older one"),
            said("mod", "User", "Please add\u{1b}[2J\r\na `PrivacyUrl`."),
            said("me", "User", "Done"),
            said("policy[bot]", "Bot", "Hello"),
            said("wingetbot", "User", "Published"),
        ]);
        let page = "repos/microsoft/winget-pkgs/issues/9/comments?per_page=100&page=2";
        fake.answer("GET", page, 200, &comments);
        let text = "✗ New version: me.app version 1.2.0
    https://github.com/microsoft/winget-pkgs/pull/9
    look into Needs-Author-Feedback (a bot closes it 10 days after that, unless you answer)
    mod wrote on 2026-12-17:
    > Please add[2J
    > a `PrivacyUrl`.";
        assert_eq!(listed(&[]), (text.to_owned(), true));
        assert_eq!(listed(&["app"]), (text.to_owned(), true));
        assert_eq!(listed(&["other"]), (none.to_owned(), false));
    }
}
