//! Checks on what a repository has published, rather than how it's configured.
//!
//! These only report: fixing them means cutting a new release, or merging the
//! PRs a release opened.

use anyhow::Result;
use serde_json::Value;

use crate::cargo::Workspace;
use crate::days;
use crate::gh::Gh;
use crate::http::not_found;
use crate::manifest::{Needs, Repo};
use crate::winget;

/// The repo holding the Homebrew formulas, under the manifest's owner.
const TAP: &str = "homebrew-tap";

#[derive(Default)]
pub struct Findings {
    pub problems: Vec<String>,
    /// Releases still on their way somewhere, like a PR awaiting review.
    pub pending: Vec<String>,
}

/// Checks the latest release's tag and binary archives, and that it reached
/// the package managers the repo's tags name.
///
/// Archives are expected as `{repo}-{tag}-{target}.tar.gz`, or `.zip` on Windows.
pub fn check(gh: &Gh, owner: &str, repo: &Repo, needs: &Needs) -> Result<Findings> {
    let base = format!("repos/{owner}/{}", repo.name);
    let mut findings = Findings::default();
    let Some(release) = latest(gh, &base)? else {
        // Only worth mentioning if binaries are expected.
        if !needs.release_targets.is_empty() {
            findings.problems.push("release: none published yet".into());
        }
        return Ok(findings);
    };

    let tag = release["tag_name"].as_str().unwrap_or_default();
    let problems = &mut findings.problems;

    if let Some(prefix) = &repo.release_tag_prefix {
        let version_ok = tag.strip_prefix(prefix.as_str()).is_some_and(is_version);
        if !version_ok {
            problems.push(format!("release {tag}: tag should look like {prefix}X.Y.Z"));
        }
    }

    // HEAD is the default branch. A tag ahead of it, like one pushed before
    // its PR was squash merged, points at a commit the branch doesn't have.
    let compare = gh.get(&format!("{base}/compare/HEAD...{tag}?per_page=1"))?;
    if matches!(compare["status"].as_str(), Some("ahead" | "diverged")) {
        problems.push(format!("release {tag}: tag isn't on the default branch"));
    }

    let assets: Vec<&str> = release["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a["name"].as_str())
        .collect();
    for target in &needs.release_targets {
        let stem = format!("{}-{tag}-{target}", repo.name);
        let found = assets.iter().any(|name| {
            [".tar.gz", ".zip"].iter().any(|ext| {
                name.strip_suffix(ext)
                    .is_some_and(|name| glob_match(&stem, name))
            })
        });
        if !found {
            problems.push(format!("release {tag}: no archive for {target}"));
        }
    }

    let Some(version) = repo
        .release_tag_prefix
        .as_deref()
        .and_then(|prefix| tag.strip_prefix(prefix))
        .filter(|v| is_version(v))
    else {
        return Ok(findings);
    };
    let has = |tag: &str| needs.tags.iter().any(|t| t == tag);
    if has("crates-io") {
        for name in published_crates(gh, &format!("{owner}/{}", repo.name))? {
            crates_io(gh, &name, version, &mut findings)?;
        }
    }
    if has("homebrew") {
        homebrew(gh, owner, &repo.name, version, &mut findings)?;
    }
    if has("winget") {
        winget(gh, owner, &repo.name, version, &mut findings)?;
    }
    Ok(findings)
}

/// The latest release, if one is published. Most repos have none, which the
/// list says in an answer that can be cached, unlike `latest`'s 404.
fn latest(gh: &Gh, base: &str) -> Result<Option<Value>> {
    let any = gh.get(&format!("{base}/releases?per_page=1"))?;
    if any.as_array().is_some_and(Vec::is_empty) {
        return Ok(None);
    }
    match gh.get(&format!("{base}/releases/latest")) {
        // The list has drafts too.
        Err(err) if not_found(&err) => Ok(None),
        release => release.map(Some),
    }
}

/// The crates the repo publishes: its package and workspace members, minus
/// those with `publish = false`.
fn published_crates(gh: &Gh, repo: &str) -> Result<Vec<String>> {
    let published = |table: &toml::Table| -> Option<String> {
        let package = table.get("package")?;
        let publish = package.get("publish");
        let off = publish
            .is_some_and(|p| p.as_bool() == Some(false) || p.as_array().is_some_and(Vec::is_empty));
        if off {
            return None;
        }
        package.get("name")?.as_str().map(str::to_owned)
    };

    let mut names: Vec<String> = Vec::new();
    for (_, package) in Workspace::read(gh, repo)?.map_or_default(|w| w.packages) {
        if let Some(name) = published(&package)
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    Ok(names)
}

fn crates_io(gh: &Gh, name: &str, version: &str, findings: &mut Findings) -> Result<()> {
    let url = format!("https://crates.io/api/v1/crates/{name}");
    let info = match gh.get(&url) {
        Err(err) if not_found(&err) => Value::Null,
        info => info?,
    };
    match info["crate"]["max_version"].as_str() {
        None => findings
            .problems
            .push(format!("crates.io {name}: not published")),
        Some(v) if v != version => findings.problems.push(format!(
            "crates.io {name}: has {v}, latest release is {version}"
        )),
        Some(_) => {}
    }
    Ok(())
}

/// Every URL in the formula (one per platform, for some) has to mention the
/// version; the release opens a PR bumping them.
fn homebrew(
    gh: &Gh,
    owner: &str,
    name: &str,
    version: &str,
    findings: &mut Findings,
) -> Result<()> {
    let tap = format!("{owner}/{TAP}");
    let Some(formula) = gh.file(&tap, &format!("Formula/{name}.rb"), None)? else {
        findings
            .problems
            .push(format!("homebrew: no Formula/{name}.rb in {tap}"));
        return Ok(());
    };
    let mut urls = formula
        .lines()
        .filter_map(|l| l.trim().strip_prefix("url \""))
        .peekable();
    if urls.peek().is_some() && urls.all(|url| url.contains(version)) {
        return Ok(());
    }
    let title = format!("chore({name}): update to {version}");
    let pr = gh
        .get(&format!("repos/{tap}/pulls?state=open&per_page=100"))?
        .as_array()
        .into_iter()
        .flatten()
        .find(|pr| pr["title"] == title.as_str())
        .and_then(|pr| pr["number"].as_u64());
    match pr {
        Some(n) => findings
            .pending
            .push(format!("homebrew: {version} waiting in {tap}#{n}")),
        None => findings.problems.push(format!(
            "homebrew: formula isn't at {version}, and no PR bumps it"
        )),
    }
    Ok(())
}

/// The package is `{owner}.{name}`; versions show up in winget-pkgs once a
/// moderator merges their PR. One that's the owner's to look into is a problem.
fn winget(gh: &Gh, owner: &str, name: &str, version: &str, findings: &mut Findings) -> Result<()> {
    let id = format!("{owner}.{name}");
    let initial = owner
        .chars()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let dir = format!("repos/microsoft/winget-pkgs/contents/manifests/{initial}/{owner}/{name}");
    let versions: Vec<String> = match gh.get(&dir) {
        Ok(entries) => entries
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["name"].as_str().map(str::to_owned))
            .collect(),
        Err(err) if not_found(&err) => Vec::new(),
        Err(err) => return Err(err),
    };
    if versions.iter().any(|v| v == version) {
        return Ok(());
    }

    let query = format!("repo:microsoft/winget-pkgs+is:pr+is:open+in:title+{id}+{version}");
    let found = gh.get(&format!("search/issues?q={query}"))?;
    let pr = found["items"].as_array().into_iter().flatten().find(|pr| {
        pr["title"]
            .as_str()
            .is_some_and(|t| t.contains(&id) && t.ends_with(&format!("version {version}")))
    });
    match (pr, versions.is_empty()) {
        (Some(pr), _) => {
            let status = winget::status(pr, days::today());
            let line = format!(
                "winget: {version} in {}#{}: {}",
                winget::REPO,
                pr["number"],
                status.text
            );
            if status.yours {
                findings.problems.push(line);
            } else {
                findings.pending.push(line);
            }
        }
        (None, true) => findings.problems.push(format!(
            "winget: {id} isn't in winget-pkgs; submit the first version with komac"
        )),
        (None, false) => findings.problems.push(format!(
            "winget: has {}, latest release is {version}, and no PR adds it",
            versions.last().map_or("nothing", String::as_str)
        )),
    }
    Ok(())
}

/// `X.Y.Z` with numeric parts, optionally followed by a `-prerelease` suffix.
fn is_version(s: &str) -> bool {
    let core = s.split_once('-').map_or(s, |(core, _)| core);
    let parts: Vec<_> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Matches `text` against `pattern`, where `*` matches any run of characters.
fn glob_match(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, rest)) => {
            let Some(text) = text.strip_prefix(head) else {
                return false;
            };
            (0..=text.len())
                .filter(|&i| text.is_char_boundary(i))
                .any(|i| glob_match(rest, &text[i..]))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::http::fake::Fake;

    const FORMULA: &str = "Formula/app.rb";

    /// What `check` finds after `f`: problems, then what's pending.
    fn found(f: impl FnOnce(&mut Findings) -> Result<()>) -> (Vec<String>, Vec<String>) {
        let mut findings = Findings::default();
        f(&mut findings).unwrap();
        (findings.problems, findings.pending)
    }

    const NOTHING: (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());

    #[test]
    fn the_latest_release_is_tagged_built_and_on_the_default_branch() {
        let dir = std::env::temp_dir().join(format!("forge-release-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("forge.toml");
        let text = "owner = \"me\"\nrelease_tag_prefix = \"v\"\n[repos.app]\n";
        std::fs::write(&path, text).unwrap();
        let manifest = crate::manifest::Manifest::load(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let needs = Needs {
            release_targets: vec!["x86_64-*".to_owned(), "aarch64-apple-darwin".to_owned()],
            tags: vec!["crates-io".to_owned()],
            ..Needs::default()
        };

        let fake = Fake::new(&[("repos/me/app/releases?per_page=1", json!([]))]);
        let problems = || {
            check(&fake.gh(), "me", &manifest.repos[0], &needs)
                .unwrap()
                .problems
        };
        let none = ["release: none published yet"];
        assert_eq!(problems(), none);
        assert_eq!(fake.asked(), ["GET repos/me/app/releases?per_page=1"]);
        // A draft is listed, but isn't the latest.
        let some = json!([{ "tag_name": "v1.2.0" }]);
        fake.answer("GET", "repos/me/app/releases?per_page=1", 200, &some);
        assert_eq!(problems(), none);

        let release = |tag: &str, status: &str, assets: &[&str]| {
            let assets: Vec<Value> = assets.iter().map(|a| json!({ "name": a })).collect();
            let latest = json!({ "tag_name": tag, "assets": assets });
            fake.answer("GET", "repos/me/app/releases/latest", 200, &latest);
            let compare = format!("repos/me/app/compare/HEAD...{tag}?per_page=1");
            fake.answer("GET", &compare, 200, &json!({ "status": status }));
        };
        release("1.2.0", "diverged", &["app-1.2.0-x86_64-linux.tar.gz"]);
        assert_eq!(
            problems(),
            [
                "release 1.2.0: tag should look like vX.Y.Z",
                "release 1.2.0: tag isn't on the default branch",
                "release 1.2.0: no archive for aarch64-apple-darwin",
            ]
        );

        // Then the crates it publishes, but the one that says it doesn't.
        fake.files(
            "me/app",
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]"),
                ("crates/a/Cargo.toml", "[package]\nname = \"a\""),
                (
                    "crates/b/Cargo.toml",
                    "[package]\nname = \"b\"\npublish = false",
                ),
            ],
        );
        let archives = [
            "app-v1.2.0-x86_64-pc-windows-msvc.zip",
            "app-v1.2.0-aarch64-apple-darwin.tar.gz",
        ];
        release("v1.2.0", "behind", &archives);
        assert_eq!(problems(), ["crates.io a: not published"]);
    }

    #[test]
    fn crates_io_has_the_release() {
        let url = "https://crates.io/api/v1/crates/app";
        let fake = Fake::new(&[(url, json!({ "crate": { "max_version": "1.2.0" } }))]);
        let check = |name: &str, version: &str| {
            found(|findings| crates_io(&fake.gh(), name, version, findings))
        };
        assert_eq!(check("app", "1.2.0"), NOTHING);
        assert_eq!(
            check("app", "1.3.0").0,
            ["crates.io app: has 1.2.0, latest release is 1.3.0"]
        );
        assert_eq!(
            check("other", "1.3.0").0,
            ["crates.io other: not published"]
        );
    }

    #[test]
    fn every_url_of_the_formula_names_the_release() {
        let fake = Fake::new(&[]);
        let check = || found(|findings| homebrew(&fake.gh(), "me", "app", "1.2.0", findings));
        assert_eq!(
            check().0,
            ["homebrew: no Formula/app.rb in me/homebrew-tap"]
        );

        let formula = |mac: &str, linux: &str| {
            let text =
                format!("  url \"https://x/{mac}/mac\"\n    url \"https://x/{linux}/linux\"\n");
            fake.files("me/homebrew-tap", &[(FORMULA, &text)]);
        };
        formula("v1.2.0", "v1.2.0");
        assert_eq!(check(), NOTHING);
        formula("v1.2.0", "v1.1.10");
        let pulls = "repos/me/homebrew-tap/pulls?state=open&per_page=100";
        fake.answer("GET", pulls, 200, &json!([]));
        assert_eq!(
            check().0,
            ["homebrew: formula isn't at 1.2.0, and no PR bumps it"]
        );
        let pr = json!([{ "number": 7, "title": "chore(app): update to 1.2.0" }]);
        fake.answer("GET", pulls, 200, &pr);
        assert_eq!(check().1, ["homebrew: 1.2.0 waiting in me/homebrew-tap#7"]);
    }

    #[test]
    fn winget_has_the_release_or_a_pr_for_it() {
        let fake = Fake::new(&[]);
        let search =
            "search/issues?q=repo:microsoft/winget-pkgs+is:pr+is:open+in:title+me.app+1.2.0";
        fake.answer("GET", search, 200, &json!({ "items": [] }));
        let check = || found(|findings| winget(&fake.gh(), "me", "app", "1.2.0", findings));
        assert_eq!(
            check().0,
            ["winget: me.app isn't in winget-pkgs; submit the first version with komac"]
        );
        let dir = "repos/microsoft/winget-pkgs/contents/manifests/m/me/app";
        fake.answer("GET", dir, 200, &json!([{ "name": "1.1.0" }]));
        assert_eq!(
            check().0,
            ["winget: has 1.1.0, latest release is 1.2.0, and no PR adds it"]
        );
        // A title that only starts like it is another release's.
        let pr = |title: &str| json!({ "items": [{ "number": 9, "title": title }] });
        fake.answer(
            "GET",
            search,
            200,
            &pr("New version: me.app version 1.2.0-rc1"),
        );
        assert_eq!(check().0.len(), 1);
        fake.answer("GET", search, 200, &pr("New version: me.app version 1.2.0"));
        assert_eq!(
            check().1,
            ["winget: 1.2.0 in microsoft/winget-pkgs#9: waiting for winget's validation"]
        );
        let mut asks = pr("New version: me.app version 1.2.0");
        asks["items"][0]["labels"] = json!([{ "name": "Changes-Requested" }]);
        fake.answer("GET", search, 200, &asks);
        assert_eq!(
            check(),
            (
                vec![
                    "winget: 1.2.0 in microsoft/winget-pkgs#9: look into Changes-Requested"
                        .to_owned()
                ],
                Vec::new()
            )
        );
        fake.answer(
            "GET",
            dir,
            200,
            &json!([{ "name": "1.1.0" }, { "name": "1.2.0" }]),
        );
        assert_eq!(check(), NOTHING);
    }

    #[test]
    fn versions() {
        assert!(is_version("1.2.3"));
        assert!(is_version("0.1.0-rc.1"));
        assert!(!is_version("1.2"));
        assert!(!is_version("1.2.x"));
        assert!(!is_version(""));
    }

    #[test]
    fn globs() {
        assert!(glob_match(
            "ocalc-v1-x86_64-pc-windows-*",
            "ocalc-v1-x86_64-pc-windows-gnu"
        ));
        assert!(glob_match("a*c*e", "abcde"));
        assert!(!glob_match(
            "ocalc-v1-x86_64-pc-windows-*",
            "ocalc-v1-aarch64-pc-windows-gnu"
        ));
        assert!(glob_match("exact", "exact"));
        assert!(!glob_match("exact", "exactly"));
    }
}
