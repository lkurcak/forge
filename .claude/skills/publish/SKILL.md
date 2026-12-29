---
name: publish
description: Publish one of lkurcak's Rust repos to a package manager (winget, Homebrew, crates.io) or give it prebuilt binaries, through forge's shared release workflow. Use for requests like "publish gud to winget", "add tend to homebrew", "ship binaries for X", or moving a repo onto the shared release workflow.
---

# Publishing a repo

A Rust repo releases through forge's shared workflow,
`.github/workflows/rust-release.yml` here. The repo's own
`.github/workflows/release.yml` calls it, and the inputs it passes are where the repo
says what it ships:

| Input | What it does |
| --- | --- |
| `crates-io` | `cargo publish` via trusted publishing |
| `binaries` | `{repo}-vX.Y.Z-{target}` archives for `BINARIES_TARGETS` on the GitHub release |
| `homebrew` | PR bumping `Formula/{repo}.rb` in `{owner}/homebrew-tap` |
| `winget` | Builds `WINGET_TARGETS` (x64 + arm64 Windows) and submits `{owner}.{repo}` to winget-pkgs |

forge reads that call. Each input set to true counts as a tag in the manifest
(`forge.toml` in lkurcak/forge-config, cloned at `~/repos/forge-config` on the server and
`~/repos/tooling/forge-config` on the PC), so `forge apply` sets up what it needs (the tap
App secrets, `WINGET_PAT`, the `release` environment), and `forge check` reports what's
missing, including whether each channel has the latest release (open PRs show as
`pending`). Adding a channel means turning an input on, running `forge apply`, and cutting
a release.

## Steps

1. **Check the repo first.** Clone or open it (`~/repos/*/REPO`). It must build on every
   target in its tags (`cargo build --target …` problems show up only in CI otherwise):
   Windows-only or Unix-only code paths are the usual suspects. The archives ship the
   binary named like the repo, or else the workspace's only binary (t-lang ships `t`);
   anything else fails the release's verify job. `scripts/winget-new.sh` still assumes
   `{repo}.exe`, so fix its manifest by hand for a differently named binary. For winget,
   the binary must exit 0 when run without arguments (winget's validation does exactly
   that, and verify checks it): with clap, make the subcommand an `Option` and print help
   when it's missing, like tend does.
2. **Turn the inputs on** in the repo's `.github/workflows/release.yml`. If it doesn't
   call the shared workflow yet, replace the file with the call (copy gud's). The repo
   must be in the manifest (any tags; channels don't go there). Commit it with the rest
   of the change.
3. **One-time prerequisites per channel**, if the repo is new to it:
   - `crates-io`: the crate needs a trusted publisher on crates.io (repo, workflow
     `release.yml`, environment `release`). Only the owner can set it up, in the crate's
     settings, and forge can't check it; ask them. A crate moving from an older
     workflow already has a publisher: both its workflow and environment must change, for
     every crate in the workspace. forge creates the `release`
     environment itself. A crate that's never been published needs a first manual
     `cargo publish` by the owner.
   - `homebrew`: `Formula/{repo}.rb` must exist in homebrew-tap (copy `gud.rb`). The tap
     App needs no change.
   - `winget`: nothing until after the first release (step 6).
4. **Run `forge apply REPO`** once the `release.yml` change is on the default branch. It
   sets the secrets, variables and environment the inputs need. `forge check REPO` then
   shows only release-side problems.
5. **Release.** The default branch takes pull requests only, so a release starts as one: bump
   the version in `Cargo.toml` (and `Cargo.lock`), and add a CHANGELOG entry only for
   user-visible changes (new binaries or platforms count; CI changes don't): it's the
   release's notes, on GitHub and in winget, or without one the list of pull requests is.
   Title it `chore: release X.Y.Z`, and land it with `forge land`, run in the background.
   Then, by the triggers in the repo's `release.yml`:
   - Pushes to the default branch too (forge's, tend's): landing it was the release. The
     shared workflow tags the merge commit and starts a run on the tag.
   - Tags alone (gud's): tag the merge commit, `git tag vX.Y.Z COMMIT`, and
     `git push origin vX.Y.Z`. Not before it's merged: verify refuses a tag that isn't on
     the default branch.

   Wait for the run on the tag in the background too:
   `timeout 3600 gh run watch ID -R lkurcak/REPO --interval 30 --exit-status`. Binaries are
   built before anything is published, so a failed build leaves nothing half-released. Its
   tag stays, as `protect-release-tags` lets nobody move or delete one: fix the build, and
   release the next patch version. If GitHub found no runner for a build (its page says
   cancelled), nothing needs fixing: `gh run rerun ID --failed` goes on from there.
6. **First winget version only:** the release's winget job skips with a warning, because
   the action can only update existing packages. Run `scripts/winget-new.sh REPO`, review
   the manifests it prints, then `scripts/winget-new.sh REPO --submit`. A moderator reviews
   the PR, usually within a day; every later release goes through on its own. On
   microsoft/winget-pkgs, commits and comments leave out the `Co-Authored-By: Claude` and
   `Claude-Session` lines, and prose there says "git" in lower case. Add
   `winget install lkurcak.REPO` to the repo's README once it's merged.
7. **Confirm** with `forge check REPO`: only `pending` lines (PRs under review) may remain.

## Changing the shared workflow

Callers use `@v1`, a moving tag. A compatible change lands by pull request, like any other,
and then `v1` moves to its merge commit, which every caller's next run takes:

```sh
git fetch origin
git ls-remote origin refs/tags/v1   # OLD: keep it, to go back to
git tag -f v1 COMMIT
git push --force-with-lease=refs/tags/v1:OLD origin refs/tags/v1
```

A pull request's own checks run at `@v1`, so they don't try the change. Once `v1` has moved,
try `rust-release.yml` where there's nothing left to publish, on auburn's latest release:
`gh workflow run release.yml -R lkurcak/auburn --ref vX.Y.Z`. It has no binaries; a whole
`gh run rerun ID` of forge's latest release builds them too, and should fail only at
`homebrew`, as the formula is bumped already. A whole rerun takes `v1` as it is now, but
`--failed` keeps the commit the run started with.

For an incompatible change (renamed or removed input), point the workflow's entry in the
manifest's `[workflows]` at `v2`; `forge check` then lists every repo still calling `v1`, to
migrate one by one. Do that before the change is merged here: while every entry is at `v1`, the
weekly tidy (forge-config's `merge.py`) moves `v1` to `main` whenever the workflows have changed.

Targets are the workflow's `{INPUT}_TARGETS` env lists, which forge reads too. Runners per
target are picked in its `verify` job; a new target may need a line there.
