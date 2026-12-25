//! The crates a Cargo.lock holds whose maintainers have left them, as
//! `RustSec` marks them. GitHub's advisory database leaves those advisories
//! out, so Dependabot never alerts on one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use semver::{Version, VersionReq};
use serde::Deserialize;

/// The repo of `RustSec`'s advisories, and its default branch.
pub const DATABASE: (&str, &str) = ("rustsec/advisory-db", "main");

/// Where Cargo.lock says a crate from crates.io is from, the only ones the
/// advisories are about.
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// The advisories calling a crate unmaintained, by the crate's name.
#[derive(Default)]
pub struct Advisories(BTreeMap<String, Vec<Advisory>>);

struct Advisory {
    id: String,
    /// The versions it isn't about: `patched` and `unaffected`.
    spared: Vec<VersionReq>,
}

/// The TOML an advisory's file starts with.
#[derive(Deserialize)]
struct Front {
    advisory: Head,
    #[serde(default)]
    versions: Versions,
}

#[derive(Deserialize)]
struct Head {
    id: String,
    package: String,
    informational: Option<String>,
    withdrawn: Option<String>,
}

#[derive(Default, Deserialize)]
struct Versions {
    #[serde(default)]
    patched: Vec<String>,
    #[serde(default)]
    unaffected: Vec<String>,
}

impl Advisories {
    /// Reads them from a checkout of [`DATABASE`] in `dir`.
    pub fn read(dir: &Path) -> Result<Self> {
        let mut advisories = Self::default();
        let crates = dir.join("crates");
        let list =
            |dir: &Path| fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()));
        for entry in list(&crates)? {
            for file in list(&entry?.path())? {
                let path = file?.path();
                let from = || format!("reading {}", path.display());
                let text = fs::read_to_string(&path).with_context(from)?;
                advisories.add(&text).with_context(from)?;
            }
        }
        Ok(advisories)
    }

    /// Adds the advisory in `text`, if it's one calling a crate unmaintained
    /// and it still stands.
    fn add(&mut self, text: &str) -> Result<()> {
        let mut lines = text.lines();
        lines
            .next()
            .filter(|l| *l == "```toml")
            .context("no TOML at the top")?;
        let front: Vec<&str> = lines.take_while(|l| *l != "```").collect();
        let Front { advisory, versions } = toml::from_str(&front.join("\n"))?;
        if advisory.informational.as_deref() != Some("unmaintained") || advisory.withdrawn.is_some()
        {
            return Ok(());
        }
        let spared = versions
            .patched
            .iter()
            .chain(&versions.unaffected)
            .map(|req| VersionReq::parse(req).with_context(|| format!("the versions {req:?}")))
            .collect::<Result<_>>()?;
        self.0.entry(advisory.package).or_default().push(Advisory {
            id: advisory.id,
            spared,
        });
        Ok(())
    }

    /// The advisory calling `package` unmaintained, if one does.
    fn about(&self, package: &Package) -> Option<&Advisory> {
        if package.source.as_deref() != Some(CRATES_IO) {
            return None;
        }
        self.0
            .get(&package.name)?
            .iter()
            .find(|a| !a.spared.iter().any(|req| req.matches(&package.version)))
    }

    /// The unmaintained crates in `lock`, a Cargo.lock's text, in its order.
    pub fn find(&self, lock: &str) -> Result<Vec<Unmaintained>> {
        let Lock { packages } = toml::from_str(lock).context("parsing Cargo.lock")?;
        let dependents = dependents(&packages);
        Ok(packages
            .iter()
            .enumerate()
            .filter_map(|(i, package)| {
                let advisory = self.about(package)?;
                let mut roots = roots(&packages, &dependents, i);
                Some(Unmaintained {
                    name: package.name.clone(),
                    version: package.version.to_string(),
                    advisory: advisory.id.clone(),
                    direct: roots.remove(&i),
                    through: roots.iter().map(|&r| packages[r].name.clone()).collect(),
                })
            })
            .collect())
    }
}

#[derive(Deserialize)]
struct Lock {
    #[serde(default, rename = "package")]
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: Version,
    /// None for the repo's own packages, and those it takes by path.
    source: Option<String>,
    /// Each a name, with the version, and then the source, where the lock
    /// has more than one it could be.
    #[serde(default)]
    dependencies: Vec<String>,
}

/// For each package, the indices of those that depend on it.
fn dependents(packages: &[Package]) -> Vec<Vec<usize>> {
    let mut named: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, package) in packages.iter().enumerate() {
        named.entry(&package.name).or_default().push(i);
    }
    let mut dependents = vec![Vec::new(); packages.len()];
    for (i, package) in packages.iter().enumerate() {
        for dependency in &package.dependencies {
            let mut words = dependency.split(' ');
            let name = words.next().unwrap_or_default();
            let version = words.next();
            for &d in named.get(name).into_iter().flatten() {
                if version.is_none_or(|v| packages[d].version.to_string() == v) {
                    dependents[d].push(i);
                }
            }
        }
    }
    dependents
}

/// The packages leading to the one at `to`, itself among them, that one of
/// the repo's own depends on directly.
fn roots(packages: &[Package], dependents: &[Vec<usize>], to: usize) -> BTreeSet<usize> {
    let mut roots = BTreeSet::new();
    let mut seen = BTreeSet::from([to]);
    let mut queue = vec![to];
    while let Some(i) = queue.pop() {
        for &dependent in &dependents[i] {
            if packages[dependent].source.is_none() {
                roots.insert(i);
            } else if seen.insert(dependent) {
                queue.push(dependent);
            }
        }
    }
    roots
}

/// An unmaintained crate in a Cargo.lock, and what brings it in.
#[derive(Debug, PartialEq, Eq)]
pub struct Unmaintained {
    pub name: String,
    pub version: String,
    /// The advisory's id.
    advisory: String,
    /// Whether a Cargo.toml of the repo's own names it.
    direct: bool,
    /// The crates a Cargo.toml names that bring it in.
    through: BTreeSet<String>,
}

impl fmt::Display for Unmaintained {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} is unmaintained, ", self.name, self.version)?;
        if self.direct {
            f.write_str("in Cargo.toml")?;
        }
        if !self.through.is_empty() {
            let through: Vec<&str> = self.through.iter().map(String::as_str).collect();
            let and = if self.direct { " and " } else { "" };
            write!(f, "{and}through {}", through.join(", "))?;
        }
        write!(f, ": https://rustsec.org/advisories/{}", self.advisory)
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn advisories(files: &[&str]) -> Advisories {
        let mut advisories = Advisories::default();
        for file in files {
            advisories.add(file).unwrap();
        }
        advisories
    }

    fn advisory(package: &str, more: &str, versions: &str) -> String {
        format!(
            "```toml\n[advisory]\nid = \"RUSTSEC-{package}\"\npackage = \"{package}\"\n\
             date = \"2026-09-14\"\n{more}\n\n[versions]\n{versions}\n```\n\n# {package}\n"
        )
    }

    const UNMAINTAINED: &str = "informational = \"unmaintained\"";

    /// What `advisories` finds in a lock of `packages`: each a name and
    /// version, whether it's from crates.io, and its dependencies.
    fn find(advisories: &Advisories, packages: &[(&str, bool, &[&str])]) -> Vec<String> {
        let mut lock = String::from("version = 4\n");
        for (package, registry, dependencies) in packages {
            let (name, version) = package.split_once(' ').unwrap();
            write!(
                lock,
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n\
                 dependencies = {dependencies:?}\n"
            )
            .unwrap();
            if *registry {
                writeln!(lock, "source = \"{CRATES_IO}\"").unwrap();
            }
        }
        advisories
            .find(&lock)
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn says_what_brings_a_crate_in() {
        let advisories = advisories(&[
            &advisory("chrono", UNMAINTAINED, "patched = []"),
            &advisory("yaml", UNMAINTAINED, "patched = []\nunaffected = []"),
        ]);
        assert_eq!(
            find(
                &advisories,
                &[
                    ("app 0.1.0", false, &["chrono", "core", "log"]),
                    ("chrono 0.4.42+x", true, &[]),
                    ("core 0.1.0", false, &["cron", "serde_yaml"]),
                    ("cron 1.0.0", true, &["chrono"]),
                    ("log 0.4.0", true, &[]),
                    ("serde_yaml 0.9.0", true, &["yaml-sys"]),
                    ("yaml 0.2.11", true, &[]),
                    ("yaml-sys 0.1.0", true, &["yaml"]),
                ]
            ),
            [
                "chrono 0.4.42+x is unmaintained, in Cargo.toml and through cron: \
                 https://rustsec.org/advisories/RUSTSEC-chrono",
                "yaml 0.2.11 is unmaintained, through serde_yaml: \
                 https://rustsec.org/advisories/RUSTSEC-yaml",
            ]
        );
    }

    #[test]
    fn spares_versions_and_follows_the_one_named() {
        let advisories = advisories(&[&advisory(
            "ring",
            UNMAINTAINED,
            "patched = []\nunaffected = [\">= 0.17\"]",
        )]);
        assert_eq!(
            find(
                &advisories,
                &[
                    ("app 0.1.0", false, &["new", "old"]),
                    ("new 1.0.0", true, &["ring 0.17.12"]),
                    ("old 1.0.0", true, &["ring 0.16.20"]),
                    ("ring 0.16.20", true, &[]),
                    ("ring 0.17.12", true, &[]),
                ]
            ),
            ["ring 0.16.20 is unmaintained, through old: \
              https://rustsec.org/advisories/RUSTSEC-ring"]
        );
    }

    #[test]
    fn leaves_out_what_does_not_apply() {
        let advisories = advisories(&[
            // Withdrawn, a vulnerability, and unsound.
            &advisory(
                "a",
                &format!("{UNMAINTAINED}\nwithdrawn = \"2026-09-16\""),
                "patched = []",
            ),
            &advisory("b", "", "patched = []"),
            &advisory("c", "informational = \"unsound\"", "patched = []"),
            &advisory("d", UNMAINTAINED, "patched = []"),
        ]);
        assert_eq!(
            find(
                &advisories,
                &[
                    ("app 0.1.0", false, &["a", "b", "c", "d"]),
                    ("a 1.0.0", true, &[]),
                    ("b 1.0.0", true, &[]),
                    ("c 1.0.0", true, &[]),
                    // The repo's own crate, only named like one of crates.io's.
                    ("d 1.0.0", false, &[]),
                ]
            ),
            Vec::<String>::new()
        );
    }

    #[test]
    fn reads_advisories_with_windows_line_ends() {
        let text = advisory("chrono", UNMAINTAINED, "patched = []").replace('\n', "\r\n");
        assert_eq!(advisories(&[&text]).0["chrono"][0].id, "RUSTSEC-chrono");
        assert!(Advisories::default().add("# chrono\n").is_err());
    }
}
