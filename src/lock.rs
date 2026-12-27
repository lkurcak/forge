//! The packages a Cargo.lock holds.

use anyhow::{Context, Result};
use semver::Version;
use serde::Deserialize;

#[derive(Deserialize)]
struct Lock {
    #[serde(default, rename = "package")]
    packages: Vec<Package>,
}

#[derive(Deserialize)]
pub struct Package {
    pub name: String,
    pub version: Version,
    /// None for the repo's own packages, and those it takes by path.
    pub source: Option<String>,
    /// Each a name, with the version, and then the source, where the lock
    /// has more than one it could be.
    #[serde(default)]
    pub dependencies: Vec<String>,
}

/// The packages in `lock`, a Cargo.lock's text, in its order.
pub fn packages(lock: &str) -> Result<Vec<Package>> {
    let Lock { packages } = toml::from_str(lock).context("parsing Cargo.lock")?;
    Ok(packages)
}

/// What to name to `cargo update` so that it leaves alone what a plain one,
/// which made `after` of `before`, moved back to an older version: other
/// packages that have a source, as `name@version`. `None` if it moved none.
///
/// A package that's gone from `after` isn't named either, as it may have gone
/// with a newer version that needs it. If nothing does, cargo drops it all
/// the same.
pub fn all_but_moved_back(before: &str, after: &str) -> Result<Option<Vec<String>>> {
    let before = packages(before)?;
    let after = packages(after)?;
    // Whether `is` is what a lockfile with `was` moves to, going forward.
    let follows = |is: &Package, was: &Package| {
        is.name == was.name && compatible(&is.version, &was.version) && is.version >= was.version
    };
    let sourced = before.iter().filter(|p| p.source.is_some());
    let (forward, gone): (Vec<&Package>, Vec<&Package>) =
        sourced.partition(|was| after.iter().any(|is| follows(is, was)));
    // A requirement may span versions that aren't compatible, so what's gone
    // may also have moved to one of those, newer or older.
    let moved_back = gone.iter().any(|was| {
        after.iter().any(|is| {
            is.name == was.name
                && is.version < was.version
                && !before.iter().any(|other| follows(is, other))
        })
    });
    Ok(moved_back.then(|| {
        forward
            .iter()
            .map(|p| format!("{}@{}", p.name, p.version))
            .collect()
    }))
}

/// Whether cargo takes two versions for ones of the same API, of which a
/// lockfile holds one: the first number that isn't 0 is the same.
const fn compatible(a: &Version, b: &Version) -> bool {
    a.major == b.major
        && (a.major > 0 || (a.minor == b.minor && (a.minor > 0 || a.patch == b.patch)))
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    /// A lockfile of crates from a registry, each a name and version, and the
    /// repo's own package.
    fn lock(crates: &[&str]) -> String {
        let mut lock =
            String::from("version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n");
        for package in crates {
            let (name, version) = package.split_once(' ').unwrap();
            write!(
                lock,
                "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"registry+x\"\n"
            )
            .unwrap();
        }
        lock
    }

    fn named(before: &[&str], after: &[&str]) -> Option<Vec<String>> {
        all_but_moved_back(&lock(before), &lock(after)).unwrap()
    }

    #[test]
    fn an_update_that_only_moves_forward_stands() {
        assert_eq!(
            named(
                &["a 1.0.0", "b 0.3.1", "c 0.0.4", "d 1.1.7+x"],
                &["a 1.2.0", "b 0.3.1", "c 0.0.4", "d 1.1.7+x", "new 1.0.0"],
            ),
            None
        );
    }

    #[test]
    fn names_all_but_what_moved_back() {
        assert_eq!(
            named(
                &["a 1.0.0", "tokio 1.55.0", "toml 1.1.7+spec-1.1.0"],
                &["a 1.2.0", "tokio 1.54.2", "toml 1.1.7+spec-1.1.0"],
            ),
            Some(vec![
                "a@1.0.0".to_owned(),
                "toml@1.1.7+spec-1.1.0".to_owned()
            ])
        );
    }

    #[test]
    fn a_crate_locked_in_two_versions_is_two_crates() {
        assert_eq!(
            named(
                &["sys 0.59.5", "sys 0.60.0", "tokio 1.55.0"],
                &["sys 0.59.4", "sys 0.60.2", "tokio 1.55.0"],
            ),
            Some(vec!["sys@0.60.0".to_owned(), "tokio@1.55.0".to_owned()])
        );
    }

    #[test]
    fn a_crate_gone_with_one_that_moved_back_is_not_named() {
        // tokio 1.55.0 needs link 0.101, and the older one needs 0.100.
        assert_eq!(
            named(
                &["a 1.0.0", "link 0.101.0", "new 0.1.0", "tokio 1.55.0"],
                &["a 1.0.0", "link 0.100.0", "tokio 1.54.2"],
            ),
            Some(vec!["a@1.0.0".to_owned()])
        );
    }

    #[test]
    fn a_crate_gone_by_itself_did_not_move_back() {
        // a's requirement on sys takes 0.59 to 0.101. b needed hash 0.15, and
        // no longer does, where c needs 0.14 still.
        assert_eq!(
            named(
                &[
                    "a 1.0.0",
                    "b 1.0.0",
                    "hash 0.14.5",
                    "hash 0.15.2",
                    "sys 0.59.0"
                ],
                &["a 1.0.0", "b 1.0.1", "hash 0.14.6", "sys 0.101.0"],
            ),
            None
        );
    }
}
