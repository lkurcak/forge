# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.26.0] - 2027-01-01

### Changed

- `forge land` says `merged as 1234567, with no checks` of a pull request that
  nothing checked: no run started within a minute, or every one was skipped,
  and there was no commit status.

### Removed

- `forge deps` no longer clones a path dependency that leads out of its repo,
  like `../../libs/x`, from the owner's repo `x`. No repo had one. One that
  does now fails `cargo update`, which finds nothing at the path.

## [0.25.0] - 2026-12-28

### Added

- `rust-ci.yml` takes `deno: true`, for a repo with scripts of its own beside
  the Rust, a page's say: `deno fmt --check`, `deno lint` and `deno test`, on
  the files its `deno.json` names.
- `scripts_need = "deno"` on a tag in the manifest: `forge check` reports a
  repo with JavaScript or TypeScript of its own that CI doesn't check.

## [0.24.0] - 2026-12-28

### Added

- `forge check` reports a public repo that no ruleset keeps a branch of: what
  others install from it could be force-pushed. Give it
  `protect-default-branch`.

## [0.23.0] - 2026-12-28

### Added

- `forge winget` lists your open pull requests in microsoft/winget-pkgs, and
  whose turn each is by its labels: winget's reviewers', or yours to look
  into. A label forge doesn't know, or two weeks without news, makes it yours.
  It shows what a reviewer wrote last, too.

### Changed

- `forge check` says the same of the latest release's pull request there, and
  reports one that's yours to look into. Before, any open one was pending.

## [0.22.0] - 2026-12-27

### Changed

- forge asks GitHub for one thing at a time, where it asked for up to 16, as
  GitHub's docs say to. A check of 46 repos now takes three minutes, where it
  took 14 seconds: name the repos you're after.
- `forge land` looks at a pull request every 30 seconds from the start, not
  every 10 for the first two minutes.

### Fixed

- Once GitHub refuses a request for one of its limits, forge asks for nothing
  more: going on may get an account banned. Before, every repo left was asked
  about, and got an error for each request. Now the run ends with one line
  that says when GitHub takes requests again, and exits 1. `forge land` waits
  until then, unless its `--timeout` comes first.

## [0.21.0] - 2026-12-27

### Added

- `[deps] wait_days` in the manifest: `forge deps` only moves a Cargo.lock to
  versions that have been out for that many days, by when one from a hijacked
  account has mostly been found. It takes cargo 1.100. `forge check` reports
  the version updates in a repo's `dependabot.yml` that wait for less.

### Changed

- `forge deps` runs cargo without `GH_TOKEN` and `GITHUB_TOKEN`, which every
  build script and test could read there.
- `node-ci.yml` runs the repo's `knip` script too, before the build, and fails
  on a file, dependency or export nothing uses. A repo that calls it needs
  [knip](https://knip.dev) as a dev dependency and `"knip": "knip"` among its
  scripts.
- `rust-release.yml` closes the formula bumps still open for the repo's older
  versions when it opens a new one. Landing first, an older one would leave the
  new one in conflict.

### Fixed

- `forge deps` listed a crate that moved, but not to the newest version there
  is, as moved to `1.15.0 (available: v1.16.0)`. If it's its Cargo.toml that
  holds it back, it's now among those too.

## [0.20.0] - 2026-12-25

### Added

- `forbid_lone_lib = true` in a tag: `forge check` reports a `src/lib.rs`
  that only its own `src/main.rs` can use, in a package that isn't
  published. rustc never calls a library's `pub` items dead, so CI can't see
  code there that nothing runs any more.

## [0.19.0] - 2026-12-25

### Added

- `[max_bytes]` in the manifest: `forge check` reports a file longer than
  that in any repo, like a `CLAUDE.md` that has grown past what a session
  should read before it starts.

### Changed

- `rust-ci.yml` with `macos: releases` no longer tests macOS on pushes, only
  on the weekly run, manual runs and the pull requests that release. GitHub
  had no macOS runner for 19 of 40 pushes to t-lang, forge and auburn, and
  their runs failed for that alone. The next push's run cancels a push's
  again, as without the input.
- In every repo that calls `rust-ci.yml`, a push no longer cancels the weekly
  run or a manual one, nor they a push's: a run is canceled only by a newer
  one of the same event.
- A workflow file that gives a key twice is an error, as it is to GitHub.
  forge took the last one.
- `rust-ci.yml`'s clippy job fails on cargo's own lints, and `forge deps`
  checks them too. cargo 1.100 warns of a dependency nothing uses
  (`unused_dependencies`), which `-D warnings` didn't reach. One that's there
  for a feature it turns on in another crate says so with `use NAME as _;`.

## [0.18.0] - 2026-12-25

### Added

- `forge deps` names the unmaintained crates each repo's Cargo.lock holds,
  by RustSec's advisories, and what brings each in: Cargo.toml itself, or
  which of the crates it names. Dependabot never alerts on these.
- `node-ci.yml`, a shared workflow for the apps built with npm: it installs
  the lockfile's packages and runs the repo's `build` and `test` scripts
  and, with `e2e: true`, `test:e2e`, Playwright's tests, for which it
  installs Chromium. `node-version` says which Node.

### Changed

- The notes of a release `rust-release.yml` makes are the version's entry in
  the repo's `CHANGELOG.md`, and a link to all that changed since the last
  release. A version without an entry keeps GitHub's list of the pull
  requests.

## [0.17.0] - 2026-12-24

### Added

- `[actions.fork-pr-contributor-approval]` keeps a public repo's policy on
  whose pull requests from forks run workflows only once approved: with
  `approval_policy = "all_external_contributors"`, everyone's from outside.
  GitHub starts a repo on `first_time_contributors`.
- With `[runner]`, `forge check` reports a private repo's own workflow
  (`own_workflows`) with a Linux job on GitHub's runners, which bills
  minutes the repo's own runner wouldn't: `runs-on: ubuntu-latest` where it
  should be `${{ vars.FORGE_RUNNER || 'ubuntu-latest' }}`. Labels in an
  expression or the job's matrix count too; macOS, Windows and arm64 jobs
  don't, nor one whose `if` skips private repos.

### Changed

- A table under `[actions]` that forge doesn't know is an error. It was sent
  to `/actions/permissions` with the keys beside it.
- A rerun of `rust-release.yml` finishes what an earlier attempt began: it
  publishes the crates crates.io doesn't have at the version yet, and adds
  the archives a release lacks to it. Before, it failed on the first crate
  that was there. An archive the release has stays as it is.

### Fixed

- `rust-release.yml` still published a release without the archive of a
  target GitHub found no runner to build, as 0.16.0's macOS one, and
  `rust-ci.yml` would have published an image without such a test: the
  result of that job is `abandoned`, which GitHub doesn't document, not
  `cancelled`, which 0.16.0 looks for. What publishes now asks that the jobs
  before it succeeded. Rerun the failed jobs, and the release goes on.

## [0.16.0] - 2026-12-23

### Changed

- `forge check` and `forge apply` say what the token may not read once, at
  the end, with the permissions GitHub says it takes, and ask it of as few
  of a user's repos as tell: there a token is allowed the same in every repo
  it's for. Before, each refused read was an error line under its repo and a
  request that counted, since a refusal can't be cached: for 43 repos and a
  fine-grained token that can't administer them, 220 error lines, every repo
  marked `!`, and 179 requests that counted. Now it's four lines and 24. The
  run still exits 1. A repo is named where the refusal is its own, as a
  public repo's is that the token isn't for.

- `rust-ci.yml` publishes no image for a push that changes nothing but
  `BACKLOG.md`, `backlog/`, `CLAUDE.md`, `PROJECT.md` and the `untested`
  paths since the commit `latest` was built from: it was the same image
  under a new digest, and what follows `latest` restarted for nothing. The
  commit an app reports (`GIT_COMMIT`) is then the last one that changed it,
  not always the default branch's last. With a container, `untested` can't
  name a path the image holds.

### Fixed

- A setting that can't be read no longer hides the others: each of a repo's
  settings, its Dependabot alerts and security updates and the rest of
  `security_and_analysis` is recorded on its own. And a public repo's
  `security_and_analysis`, which GitHub leaves out of its answer to a token
  that may not administer the repo, is among what went unread, not drift.

- `rust-release.yml` published a release without the archive of a target
  GitHub found no runner to build, as 0.15.0's macOS one, and `rust-ci.yml`
  would have published an image without a test it found none for: such a job
  is cancelled, not failed. Now nothing is published; rerun the job.

## [0.15.0] - 2026-12-22

### Added

- `rust-ci.yml`'s `unit-tests` input, `everywhere` by default: with
  `linux`, a library's unit tests run in a Linux job of their own,
  `test (unit)`, the rest of them where `slow-unit-tests` has some, and
  each test job builds and runs the binaries' tests, the integration tests
  and the doc tests alone. A library's unit tests are the library compiled
  again with `cfg(test)`: t-lang's were 95 of the 240 seconds Windows's
  test job took to build, and 44 of Linux's 117.

- `rust-ci.yml`'s `test-cache` input: each job of a slow test gets a
  directory, which `FORGE_TEST_CACHE` names, that starts as the default
  branch's last run of the job left it, on the same image of the runner,
  and that a run other than a pull request's saves with what the tests
  touched in it. For t-lang's `compiled`, which has the C compiler make a program
  of each of about 1,400 programs' C, most of it the same as the run
  before: the C compiler was half of its time.

### Changed

- forge makes its API requests itself, where it started a `gh` for each,
  and keeps the answers in its cache directory, so that GitHub only has to
  say whether they still hold, which doesn't count against the rate limit.
  Files are read through one listing per repo, and none is asked for that
  isn't there. For 43 repos, `forge check` took 49 seconds and 871
  requests that counted; now a second run takes 14 seconds, and only what
  changed or GitHub refuses counts. `gh` is still needed, for its token,
  secrets and auto-merge.
- `forge check` no longer runs `curl` to look at crates.io.
- Whether Dependabot alerts are on is read by asking for them, so it no
  longer takes a token that can administer the repo.

### Removed

- A Homebrew formula PR titled `NAME VERSION`, as they were until October,
  no longer counts as a release on its way: only `chore(NAME): update to
  VERSION` does.

### Security

- The shared workflows pin every action to a commit, which Dependabot moves,
  not to a tag or a branch its owner can point at other code. The Rust
  toolchain's is `dtolnay/rust-toolchain`'s `v1` with `toolchain: stable`.
- `rust-release.yml` submits to winget-pkgs with one version of komac,
  checked by its hash, in place of `vedantmgoyal9/winget-releaser`, which
  installed the newest komac at each release and gave it `WINGET_PAT`, a
  token that can write to every public repo of its owner's.

## [0.14.0] - 2026-12-18

### Added

- `rust-ci.yml`'s `macos` input, `always` by default: with `releases`, a
  pull request tests macOS only if it changes the version
  `rust-release.yml` releases (the first published crate's), as
  `cargo metadata` reads it before the pull request and after. Pushes,
  scheduled and manual runs test macOS as before, and a push's run is no
  longer cancelled by the next push's, so each commit on the default
  branch has macOS's tests. For t-lang, whose pull requests waited up to
  25 minutes for macOS's runners from 15 Dec, GitHub being short of them,
  where their longest other job took about 7.

- `rust-ci.yml`'s `slow-unit-tests` input does for a library's unit
  tests what `slow-tests` does for integration tests: each filter it
  names, as `cargo test --lib -- NAME` takes it, runs in a Linux job of
  its own, `test (NAME)`, and the test job starts the library's test
  binary with `--skip NAME`, so each test runs in one job or the other.
  For a test that sees what the library doesn't export, so can't move to
  `tests/`: three of t-lang's took 6 to 8 minutes of Ubuntu's test job,
  the longest of its pull requests.

- `rust-ci.yml`'s `macos-slow-tests` input does on macOS what
  `slow-tests` does on Linux: each integration test it names runs in a
  macOS job of its own, `test (NAME, macos-latest)`, and macOS's test job
  runs everything else. For a test that's long on macOS too, as t-lang's
  `compiled` is (its C compiler is clang there): 5 to 6 minutes of the
  macOS job's 14 on a slow runner, the longest job of its pull requests.
  GitHub runs five macOS jobs at once, so a few at most.

### Fixed

- `forge land` in a worktree whose base branch another worktree of the
  clone has checked out, as a session's worktree has the clone's `main`:
  it merged, and then couldn't switch to the base or fetch into it. It
  now fast-forwards the base where it's checked out and, from the PR's
  branch, detaches the worktree at it and deletes the branch.

## [0.13.0] - 2026-12-10

### Added

- `forge land [PR]` lands a pull request: it waits for its checks to
  start and then to pass, squash merges it (or sees auto-merge do it), and
  brings the clone it's run from up to date, switching from the PR's
  branch to the base and deleting the branch. It prints one line once it's
  merged, and otherwise only the failed or unfinished jobs with their
  links, exiting with 1. One call does what took a loop of `sleep` and
  `gh pr checks`, and it gives up after `--timeout` minutes (45). The PR
  is the current branch's by default, or a number, URL or branch. It
  needs no manifest, so it works in any repo.
- `rust-ci.yml`'s `slow-tests` input names integration tests that take
  long, as `cargo test --test` names them. On Linux each runs in a job of
  its own, `test (NAME)`, and the test job runs everything else, so a pull
  request waits for the longest of them rather than their sum: cargo runs
  a package's test binaries one after another. macOS, Windows, the MSRV
  job and `light` run every test in one job, as before.

### Fixed

- `pr-title.yml` no longer cancels a run when another starts. Editing a
  pull request just after pushing to it started two runs on one commit,
  one cancelling the other, and when GitHub counted the cancelled one, the
  required `pr-title / PR title` check blocked auto-merge until it was run
  again.

## [0.12.0] - 2026-11-29

### Added

- The shared Rust and T CI skip their checks on a pull request or push
  that changes nothing but the backlog (`BACKLOG.md` and `backlog/`),
  `CLAUDE.md` and `PROJECT.md`, which no check reads, and `ci / ok` still
  passes, so a backlog edit merges in about a minute instead of waiting
  for every test. The `untested` input adds
  paths of the repo's own. Anything else runs everything: a path off the
  list, a rename's old path, a push of several commits, scheduled and
  manual runs, or a failure to tell. It isn't `paths-ignore` in the
  caller because a workflow that doesn't start never reports `ci / ok`,
  which the ruleset requires.

### Changed

- An archived repo in the manifest gets one line from `forge check` and
  `forge apply`, "archived: take it out of the manifest", instead of an
  error from each setting they tried to read or change. `forge deps` and
  `forge bump` leave it alone. Archived repos are read-only, and forge
  already left them out of the repos it lists and scans.
- The shared Rust CI tests the MSRV only when the call sets `msrv: true`,
  meant for libraries. It used to whenever Cargo.toml set `rust-version`:
  a second full Linux test run, often the slowest job, that an application
  built on recent stable gains little from. With `msrv: true` and no
  `rust-version`, the job fails rather than checking nothing.

### Fixed

- The shared Rust CI no longer breaks runners of your own (`[runner]`).
  Saving its build cache deleted rustup and cargo from the runner, so the
  runner's next job failed with `rustup: command not found`.

## [0.11.1] - 2026-11-18

### Fixed

- `forge stale` no longer fails with HTTP 422. GitHub's search refuses a
  query that doesn't say whether it wants issues or pull requests, so it
  asks for each in turn.

## [0.11.0] - 2026-11-18

### Added

- `[runner]` runs private repos' Linux jobs on runners of your own, whose
  minutes GitHub doesn't bill. forge points each private repo's shared
  workflows at the runners' label, through the repo variable
  `FORGE_RUNNER`, and reports a private repo running workflows without an
  online runner. A public repo must have no runner at all: anyone's pull
  request would run code on it. Runners without a Docker daemon build
  images on the buildkitd that `buildkit` names. macOS, Windows and arm64
  jobs stay on GitHub's runners.

## [0.10.0] - 2026-11-14

### Added

- `forge web` checks each deployed site from outside, the way a browser or
  phone meets it: its title, viewport and theme color, its icons (the one
  iOS puts on the home screen too), a web app manifest that lets it install
  as an app, and a health check that answers without a login. It prints the
  version the health check says is deployed. Give a repo a `url` in the
  manifest, and a `health` if it isn't `/healthz`.

## [0.9.2] - 2026-11-12

### Added

- A call of a shared workflow must grant every permission the workflow's
  jobs ask for, or forge reports it: GitHub won't start the workflow at
  all, even for jobs that would be skipped. `rust-release.yml` has asked
  for `actions: write` since it began releasing version bumps, so a
  `release.yml` without it silently released nothing.

## [0.9.1] - 2026-11-12

### Fixed

- Duplicate builds are no longer reported for a workflow file the repo has
  since deleted, such as one replaced by a shared workflow.

## [0.9.0] - 2026-11-12

### Added

- Every file in a repo's `.github/workflows` must now be a call of a shared
  workflow, or be listed in the repo's `own_workflows` in the manifest;
  forge reports any other. List your repos' own workflow files when you
  upgrade.
- A caller's triggers are checked against `callers/NAME.yml`, an example
  caller next to the shared workflow: a caller may leave triggers out, but
  add none. A job next to the call in a caller's file is reported too.
- With `private_ci` set, forge reports a private repo's workflow that built
  the same commit more than once in the last week, like a release whose
  branch and tag pushes each started a build.

### Changed

- `rust-ci.yml` with `container: true` releases an image from the push to
  the default branch: when the registry lacks Cargo.toml's version, that
  push tags the image `X.Y.Z` and `X.Y` as well as `latest`. Tag pushes no
  longer build an image, so a release builds once instead of twice. Drop
  the `tags:` trigger from callers' ci.yml; forge reports it.

## [0.8.0] - 2026-11-10

### Changed

- `private_rulesets` is now `private_protection`, and covers environments
  too: like rulesets, their deployment rules need GitHub Pro on private
  repos, so without the key forge skips a private repo's environments
  instead of reporting a tag-only rule as in place when the plan may have
  lapsed. Rename the key in your manifest if you set it.

## [0.7.0] - 2026-11-10

### Added

- `forge leaks` scans every private repo you own for secrets committed to
  it, with gitleaks: what GitHub's secret scanning does for public repos
  but not for a user's private ones. It reports where each one is, never the
  secret itself, and exits 1 if anything is found. The first run scans all
  history, including PRs' commits; later runs only new commits. `[leaks]
  ignore` in the manifest silences findings that are revoked or aren't
  secrets.

## [0.6.0] - 2026-11-10

### Added

- `forge deps` marks its PR's commit with a `forge/deps` status saying
  clippy and the tests passed locally, and `rust-ci.yml` with `light: true`
  skips CI on that PR instead of running the same checks again, so the
  update costs a private repo no Actions minutes.

## [0.5.1] - 2026-11-09

### Fixed

- `security_and_analysis.dependabot_security_updates` works on private
  repos: forge reads it from `/automated-security-fixes`, since private repos
  don't report `security_and_analysis`. It used to show as drift there
  forever, even after `forge apply` turned the updates on.

## [0.5.0] - 2026-11-09

### Added

- `vulnerability_alerts = true` in `[settings]` turns on Dependabot alerts,
  and `forge check` reports a repo where they're off. They're free on
  private repos too, and `forge deps` needs them for `alerts_only` tags.

### Fixed

- `forge check` counts an open `forge deps` PR as the fix for the Dependabot
  alerts it resolves, as it does Dependabot's own PRs, instead of reporting
  that no PR bumps them.

## [0.4.0] - 2026-11-09

### Added

- `private_ci = "light"` in the manifest has `forge check` report a private
  repo calling `rust-ci.yml` without `light: true`, and a public one calling
  it with it. Any input of the shared workflows can be named that way.
- `forge deps`: one PR per Rust repo moving Cargo.lock to the newest
  versions its Cargo.toml allows, opened only after clippy and the tests
  pass on your machine, with auto-merge where the repo allows it. It also
  lists the newer versions Cargo.toml holds back. Tags in
  `[deps] alerts_only` leave quiet repos alone until Dependabot raises an
  alert.

### Changed

- `rust-ci.yml` with `light` keeps the Rust build cache from the default
  branch only, so pull requests no longer spend time uploading caches that
  nothing reads again.
- `t-ci.yml` is a single job, `ok`, instead of a test job and a separate
  `ok` job waiting on it: one billed job a run instead of two.
- `pr-title.yml` skips private repos, whose minutes are billed: a minute
  for every PR event. With `private_rulesets = true`, forge no longer applies
  `require-pr-title` to private repos, where the skipped check would always
  pass.

## [0.3.0] - 2026-11-09

### Added

- `rust-ci.yml`'s `light` input, for repos whose Actions minutes are
  billed: pull requests, scheduled and manual runs get one Linux job, `ok`,
  running fmt, clippy and the tests (`tests: false` leaves them out), and a
  push only builds and publishes the container image, for linux/amd64
  unless `arm64: true`. That's two or three billed minutes a pull request
  instead of a dozen or more, and none for a push without an image.

### Changed

- Private repos only get rulesets with the manifest's new
  `private_rulesets = true`: they need GitHub Pro, which can lapse without
  the manifest changing. forge used to try, and skip them when GitHub
  refused.
- `rust-ci.yml` checks a `vX.Y.Z` tag against Cargo.toml's version in a job
  of its own, `version`, before building any image, instead of after.

### Fixed

- `rust-release.yml` on a default-branch push with nothing to release ran
  the jobs that also run after a skipped one (`crates-io`, the GitHub
  release, Homebrew, winget), which the release environment then rejected:
  a failed run, though nothing was published. They need `verify` to have
  succeeded now.

## [0.2.0] - 2026-11-09

### Added

- `[pins]`: shared-workflow inputs that pin another repo's release (a T
  repo's `t-version` and `t-sha256`). `forge check` reports one that's
  behind; `forge bump` opens a PR moving it, with auto-merge on.
- The `require-ci` ruleset, requiring the `ci / ok` check that `rust-ci.yml`
  and `t-ci.yml` now end with: it passes when every job of theirs passed or
  was skipped. With it, a PR's auto-merge waits for all of CI.
- `rust-release.yml` can be called on pushes to the default branch too: a
  version in Cargo.toml with no tag yet is tagged, and released from the tag
  (callers add the trigger, `workflow_dispatch` and `actions: write`).

## [0.1.1] - 2026-11-08

### Fixed

- Organizations' repositories can be managed: when gh isn't signed in as the
  manifest's `owner`, forge uses the active gh account instead of failing.

## [0.1.0] - 2026-11-08

### Added

- First release, as the `forgectl` crate; the command is `forge`.
- `forge check`, `apply`, `list` and `stale`, driven by a manifest found at
  `--manifest`, `$FORGE_MANIFEST`, `./forge.toml` or the config directory.
- `forge init` writes a starter manifest listing every repo an account owns.
- Built-in rulesets: `protect-default-branch`, `require-pr`,
  `require-pr-title` and `protect-release-tags`.
- Prebuilt binaries for Windows, macOS and Linux are attached to each
  [GitHub release](https://github.com/lkurcak/forge/releases).

[Unreleased]: https://github.com/lkurcak/forge/compare/v0.24.0...HEAD
[0.24.0]: https://github.com/lkurcak/forge/compare/v0.23.0...v0.24.0
[0.23.0]: https://github.com/lkurcak/forge/compare/v0.22.0...v0.23.0
[0.22.0]: https://github.com/lkurcak/forge/compare/v0.21.0...v0.22.0
[0.21.0]: https://github.com/lkurcak/forge/compare/v0.20.0...v0.21.0
[0.20.0]: https://github.com/lkurcak/forge/compare/v0.19.0...v0.20.0
[0.19.0]: https://github.com/lkurcak/forge/compare/v0.18.0...v0.19.0
[0.18.0]: https://github.com/lkurcak/forge/compare/v0.17.0...v0.18.0
[0.17.0]: https://github.com/lkurcak/forge/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/lkurcak/forge/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/lkurcak/forge/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/lkurcak/forge/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/lkurcak/forge/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/lkurcak/forge/compare/v0.11.1...v0.12.0
[0.11.1]: https://github.com/lkurcak/forge/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/lkurcak/forge/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/lkurcak/forge/compare/v0.9.2...v0.10.0
[0.9.2]: https://github.com/lkurcak/forge/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/lkurcak/forge/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/lkurcak/forge/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/lkurcak/forge/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/lkurcak/forge/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/lkurcak/forge/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/lkurcak/forge/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/lkurcak/forge/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/lkurcak/forge/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/lkurcak/forge/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/lkurcak/forge/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/lkurcak/forge/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/lkurcak/forge/releases/tag/v0.1.0
