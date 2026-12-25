//! A Rust repository's Cargo manifests, read through the API.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use toml::{Table, Value};

use crate::gh::Gh;

/// Lint group (`rust`, `clippy`, …) to lint name to level, as in `[lints]`.
pub type Lints = BTreeMap<String, BTreeMap<String, String>>;

pub struct Workspace {
    /// The root `Cargo.toml`.
    root: Table,
    /// Every package's manifest path and contents: the root's, if it is a
    /// package, then the workspace members'.
    pub packages: Vec<(String, Table)>,
}

impl Workspace {
    /// Reads the default branch's manifests, or `None` without a root
    /// `Cargo.toml`. Members may end in `/*`.
    pub fn read(gh: &Gh, repo: &str) -> Result<Option<Self>> {
        let manifest = |path: &str| -> Result<Option<Table>> {
            gh.file(repo, path, None)?
                .map(|text| {
                    text.parse()
                        .with_context(|| format!("parsing {repo}'s {path}"))
                })
                .transpose()
        };

        let Some(root) = manifest("Cargo.toml")? else {
            return Ok(None);
        };
        let mut packages = Vec::new();
        if root.contains_key("package") {
            packages.push(("Cargo.toml".to_owned(), root.clone()));
        }
        let members = root
            .get("workspace")
            .and_then(|w| w.get("members"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        for member in members {
            let dirs = match member.strip_suffix("/*") {
                Some(parent) => {
                    let parent = parent.trim_start_matches("./");
                    gh.subdirs(repo, parent)?
                        .with_context(|| format!("{repo} has no {parent}, named in Cargo.toml"))?
                        .iter()
                        .map(|name| format!("{parent}/{name}"))
                        .collect()
                }
                None => vec![member.to_owned()],
            };
            for dir in dirs {
                // Members like "." or "./crates/a" name the same files as "" and "crates/a".
                let dir = dir.trim_start_matches("./").trim_end_matches('/');
                let path = match dir {
                    "" | "." => "Cargo.toml".to_owned(),
                    dir => format!("{dir}/Cargo.toml"),
                };
                if packages.iter().any(|(p, _)| *p == path) {
                    continue;
                }
                if let Some(table) = manifest(&path)? {
                    packages.push((path, table));
                }
            }
        }
        Ok(Some(Self { root, packages }))
    }

    /// Where each package's lints don't set `expected`, or set it laxer.
    /// Packages inheriting `[workspace.lints]` are checked there, once.
    pub fn lint_problems(&self, expected: &Lints) -> Vec<String> {
        let mut checked: Vec<(String, Option<&Table>)> = Vec::new();
        for (path, package) in &self.packages {
            let lints = package.get("lints").and_then(Value::as_table);
            let source = if lints.and_then(|l| l.get("workspace")) == Some(&Value::Boolean(true)) {
                let lints = self
                    .root
                    .get("workspace")
                    .and_then(|w| w.get("lints"))
                    .and_then(Value::as_table);
                ("Cargo.toml [workspace.lints]".to_owned(), lints)
            } else {
                (format!("{path} [lints]"), lints)
            };
            if !checked.iter().any(|(label, _)| *label == source.0) {
                checked.push(source);
            }
        }

        let mut problems = Vec::new();
        for (label, lints) in checked {
            for (group, names) in expected {
                for (name, level) in names {
                    let actual = lints
                        .and_then(|l| l.get(group))
                        .and_then(|g| g.get(name))
                        .and_then(|l| l.as_str().or_else(|| l.get("level")?.as_str()));
                    if actual.is_some_and(|actual| strictness(actual) >= strictness(level)) {
                        continue;
                    }
                    problems.push(format!(
                        "{label}: {group}.{name} should be {level}, is {}",
                        actual.unwrap_or("unset")
                    ));
                }
            }
        }
        problems
    }

    /// The `src/lib.rs` of each package that isn't published where nothing
    /// but the package's own `src/main.rs` can use it. rustc takes a
    /// library's `pub` items to be for other crates and never calls them
    /// dead, so code there that nothing runs goes unnoticed.
    ///
    /// Tests, examples, benches, further binaries and the workspace's other
    /// packages are users, and a target the manifest sets up itself is one
    /// as far as forge can tell.
    pub fn lone_libs(&self, gh: &Gh, repo: &str) -> Result<Vec<String>> {
        const TARGETS: [&str; 5] = ["lib", "bin", "test", "example", "bench"];
        const USERS: [&str; 4] = ["src/bin", "tests", "examples", "benches"];
        let dir = |path: &str| path.trim_end_matches("Cargo.toml").to_owned();
        let mut depended_on: Vec<PathBuf> = Vec::new();
        for (path, manifest) in self
            .packages
            .iter()
            .map(|(path, manifest)| (path.as_str(), manifest))
            .chain([("Cargo.toml", &self.root)])
        {
            let paths = dependency_paths(manifest).into_iter();
            depended_on.extend(paths.map(|p| normalize(&Path::new(&dir(path)).join(p))));
        }

        let mut found = Vec::new();
        for (path, manifest) in &self.packages {
            let dir = dir(path);
            let publish = manifest.get("package").and_then(|p| p.get("publish"));
            let published = publish != Some(&Value::Boolean(false));
            if published
                || TARGETS.iter().any(|t| manifest.contains_key(*t))
                || depended_on.iter().any(|d| d == Path::new(&dir))
            {
                continue;
            }
            let src = gh.dir(repo, &format!("{dir}src"))?.unwrap_or_default();
            if !["lib.rs", "main.rs"]
                .iter()
                .all(|f| src.iter().any(|s| s == f))
            {
                continue;
            }
            let mut used = false;
            for user in USERS {
                used |= gh.dir(repo, &format!("{dir}{user}"))?.is_some();
            }
            if !used {
                found.push(format!("{dir}src/lib.rs"));
            }
        }
        Ok(found)
    }
}

/// The `path` of every dependency a manifest declares: for any target, in
/// `[workspace.dependencies]`, or patching another source.
pub fn dependency_paths(manifest: &Table) -> Vec<&str> {
    const KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    fn table(value: Option<&toml::Value>) -> Option<&Table> {
        value.and_then(toml::Value::as_table)
    }
    let mut tables: Vec<&Table> = KINDS
        .iter()
        .filter_map(|k| table(manifest.get(*k)))
        .collect();
    for target in table(manifest.get("target"))
        .into_iter()
        .flat_map(Table::values)
    {
        tables.extend(KINDS.iter().filter_map(|k| table(target.get(*k))));
    }
    tables.extend(table(
        manifest
            .get("workspace")
            .and_then(|w| w.get("dependencies")),
    ));
    for patches in table(manifest.get("patch"))
        .into_iter()
        .flat_map(Table::values)
    {
        tables.extend(patches.as_table());
    }
    tables
        .iter()
        .flat_map(|t| t.values())
        .filter_map(|dep| dep.get("path")?.as_str())
        .collect()
}

/// `path` with `.` and `..` resolved without asking the file system, since
/// it may not exist yet.
pub fn normalize(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normal.pop();
            }
            Component::CurDir => {}
            component => normal.push(component),
        }
    }
    normal
}

/// Orders lint levels, so a lint denied where a warning is asked for passes.
fn strictness(level: &str) -> u8 {
    match level {
        "warn" => 1,
        "deny" => 2,
        "forbid" => 3,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::fake::Fake;

    fn workspace(manifests: &[(&str, &str)]) -> Workspace {
        let mut tables = manifests
            .iter()
            .map(|(path, text)| ((*path).to_owned(), text.parse::<Table>().unwrap()));
        let (_, root) = tables.next().unwrap();
        let mut packages: Vec<_> = tables.collect();
        if root.contains_key("package") {
            packages.insert(0, ("Cargo.toml".to_owned(), root.clone()));
        }
        Workspace { root, packages }
    }

    fn expected() -> Lints {
        toml::from_str("clippy.mod_module_files = 'warn'").unwrap()
    }

    #[test]
    fn package_lints() {
        let set = "[package]\nname = 'a'\n[lints.clippy]\nmod_module_files = 'warn'";
        assert_eq!(
            workspace(&[("", set)]).lint_problems(&expected()),
            Vec::<String>::new()
        );

        let stricter = "[package]\nname = 'a'\n[lints.clippy]\nmod_module_files = { level = 'deny', priority = 1 }";
        assert_eq!(
            workspace(&[("", stricter)]).lint_problems(&expected()),
            Vec::<String>::new()
        );

        let laxer = "[package]\nname = 'a'\n[lints.clippy]\nmod_module_files = 'allow'";
        assert_eq!(
            workspace(&[("", laxer)]).lint_problems(&expected()),
            ["Cargo.toml [lints]: clippy.mod_module_files should be warn, is allow"]
        );

        let unset = "[package]\nname = 'a'";
        assert_eq!(
            workspace(&[("", unset)]).lint_problems(&expected()),
            ["Cargo.toml [lints]: clippy.mod_module_files should be warn, is unset"]
        );
    }

    #[test]
    fn workspace_lints_are_checked_once() {
        let root = "[workspace]\nmembers = ['a', 'b']\n[workspace.lints.clippy]\nmod_module_files = 'warn'";
        let inherits = "[package]\nname = 'x'\n[lints]\nworkspace = true";
        let own = "[package]\nname = 'y'";
        assert_eq!(
            workspace(&[
                ("", root),
                ("a/Cargo.toml", inherits),
                ("b/Cargo.toml", own)
            ])
            .lint_problems(&expected()),
            ["b/Cargo.toml [lints]: clippy.mod_module_files should be warn, is unset"]
        );

        let root = "[workspace]\nmembers = ['a', 'b']";
        assert_eq!(
            workspace(&[
                ("", root),
                ("a/Cargo.toml", inherits),
                ("b/Cargo.toml", inherits)
            ])
            .lint_problems(&expected()),
            ["Cargo.toml [workspace.lints]: clippy.mod_module_files should be warn, is unset"]
        );
    }
    #[test]
    fn finds_dependency_paths() {
        let manifest: Table = r#"
[dependencies]
a = { path = "../a" }
serde = "1"
[dev-dependencies]
b = { path = "b", version = "1" }
[target.'cfg(unix)'.build-dependencies]
c = { path = "../../c" }
[workspace.dependencies]
d = { path = "crates/d" }
[patch.crates-io]
e = { path = "../e" }
"#
        .parse()
        .unwrap();
        let mut paths = dependency_paths(&manifest);
        paths.sort_unstable();
        assert_eq!(paths, ["../../c", "../a", "../e", "b", "crates/d"]);
    }

    #[test]
    fn a_library_only_its_own_binary_can_use_is_found() {
        let both: &[(&str, &str)] = &[("src/lib.rs", ""), ("src/main.rs", "")];
        let found = |manifest: &str, files: &[(&str, &str)]| {
            let fake = Fake::new(&[]);
            fake.files("me/app", &[&[("Cargo.toml", manifest)], files].concat());
            let gh = fake.gh();
            let workspace = Workspace::read(&gh, "me/app").unwrap().unwrap();
            workspace.lone_libs(&gh, "me/app").unwrap()
        };
        let none = Vec::<String>::new();
        let private = "[package]\nname = 'a'\npublish = false\n";
        assert_eq!(found(private, both), ["src/lib.rs"]);
        // Published, for others to use.
        assert_eq!(found("[package]\nname = 'a'\n", both), none);
        // A library or a binary alone.
        assert_eq!(found(private, &both[..1]), none);
        assert_eq!(found(private, &both[1..]), none);
        // Something else of the package's that uses it, found by cargo or
        // named in the manifest.
        for user in [
            "tests/a.rs",
            "examples/a/main.rs",
            "benches/a.rs",
            "src/bin/b.rs",
        ] {
            assert_eq!(
                found(private, &[both, &[(user, "")]].concat()),
                none,
                "{user}"
            );
        }
        for target in ["[lib]\ncrate-type = ['cdylib']", "[[bin]]\nname = 'b'"] {
            assert_eq!(found(&format!("{private}{target}"), both), none, "{target}");
        }
    }

    #[test]
    fn a_library_the_workspace_uses_is_not_found() {
        let found = |root: &str, b: &str| {
            let fake = Fake::new(&[]);
            let a = "[package]\nname = 'a'\npublish = false";
            let root = format!("[workspace]\nmembers = ['crates/*']\n{root}");
            fake.files(
                "me/app",
                &[
                    ("Cargo.toml", root.as_str()),
                    ("crates/a/Cargo.toml", a),
                    ("crates/a/src/lib.rs", ""),
                    ("crates/a/src/main.rs", ""),
                    (
                        "crates/b/Cargo.toml",
                        &format!("[package]\nname = 'b'\n{b}"),
                    ),
                    ("crates/b/src/lib.rs", ""),
                ],
            );
            let gh = fake.gh();
            let workspace = Workspace::read(&gh, "me/app").unwrap().unwrap();
            workspace.lone_libs(&gh, "me/app").unwrap()
        };
        assert_eq!(found("", ""), ["crates/a/src/lib.rs"]);
        let none = Vec::<String>::new();
        assert_eq!(found("", "[dependencies]\na = { path = '../a' }"), none);
        let shared = "[workspace.dependencies]\na = { path = 'crates/a' }";
        assert_eq!(found(shared, "[dependencies]\na.workspace = true"), none);
    }
}
