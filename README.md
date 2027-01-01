# forge

Keeps a GitHub account's repositories in line with one manifest. It sets what
the API can set: repo settings, Actions permissions, rulesets, variables,
secrets and deployment environments. It checks and reports what needs a
commit or a person to fix: shared CI workflows, Cargo lints, Dockerfiles,
releases that didn't reach crates.io, Homebrew or winget, open Dependabot
alerts, and deployed sites without icons, an app manifest or a health check.

## Install

```sh
cargo install forgectl            # installs the `forge` command
brew install lkurcak/tap/forge
```

Binaries for Linux, macOS and Windows are on the
[releases page](https://github.com/lkurcak/forge/releases). forge calls the
API through the [GitHub CLI](https://cli.github.com/), so `gh` must be
installed and signed in.

## Getting started

```sh
forge init     # write forge.toml, listing every repo you own
forge check    # report where repos differ from it; exits 1 if any do
forge apply    # fix what forge can, and list the rest
```

`forge init` tags each repo by language and visibility, under a starter set
of settings and tags. Remove repos forge shouldn't manage and adjust the rest
before the first `forge apply`. Only keys in the manifest are checked, so
anything it leaves out stays as it is.

The manifest is the first of:

1. `--manifest PATH`, or `$FORGE_MANIFEST`;
2. `forge.toml` in the current directory;
3. `forge/forge.toml` in the config directory: `$XDG_CONFIG_HOME`, else
   `~/.config` (`%APPDATA%` on Windows).

A repo of its own gives the manifest history and review. Symlink it into the
config directory to run forge from anywhere.

## Commands

```sh
forge check [REPO…]         # report drift; exits 1 if anything differs
forge apply [REPO…]         # fix drift
forge list                  # managed repos, and owned ones the manifest doesn't cover
forge stale [--days 90]     # open issues and PRs nobody has touched in that long
forge bump [--dry-run] [REPO…]  # open PRs moving [pins] to the latest release
forge deps [--dry-run] [REPO…]  # a PR per Rust repo updating Cargo.lock, tested here first
forge leaks [--public] [--full] [REPO…]  # secrets committed to private repos
forge winget [REPO…]        # your open winget-pkgs PRs, and whose turn each is
forge web [REPO…]           # deployed sites' icons, app manifest and health check
forge land [PR]             # wait for a PR's checks, merge it, pull its base
forge init [--owner NAME]   # write a starter manifest
```

`forge stale` covers every repo the owner has, managed or not, leaving out
issues with a label in `[stale] ignore_labels` (a backlog of feature ideas,
say). It only lists them.

`forge land` needs no manifest: run it in a clone, and it lands the current
branch's PR (or the one named by number, URL or branch). It waits for the
PR's checks to start and then to pass, squash merges it, or sees auto-merge
do it, and brings the clone up to date: from the PR's branch it switches to
the base, pulls it and deletes the branch. In a worktree whose base another
worktree has checked out, it pulls the base there and detaches at it. It
prints one line once the PR is merged; otherwise the failed jobs, or after
`--timeout` minutes (45) the unfinished ones, each with its link, and exits
with 1. The checks are the head commit's workflow runs and commit statuses,
which it looks at every 30 seconds. If none has started within a minute, or
every run was skipped, it merges the PR all the same, and the line says that
nothing checked it: `merged as 1234567, with no checks`.

## Manifest

```toml
owner = "you"
release_tag_prefix = "v"

[settings]
allow_merge_commit = false

[tags.rust]
calls = ["rust-ci"]

[repos.tool]
tags = ["rust", "security"]
rulesets = ["protect-default-branch"]
```

- Top-level `settings`, `actions` and `rulesets` apply to every repo. A
  repo's own table overrides them: `settings` and `actions` key by key,
  `rulesets` wholesale.
- `[settings]` goes to `PATCH /repos/{owner}/{repo}`, so any key that
  endpoint takes works. `vulnerability_alerts = true` also turns on
  Dependabot alerts, and
  `security_and_analysis.dependabot_security_updates = { status = "enabled" }`
  its PRs fixing them. Both are read and set through endpoints of their
  own, and unlike secret scanning they're free on private repos too
  (though the PRs' CI isn't).
- `[actions]` goes to `/actions/permissions` (whether Actions run and which
  actions may), `[actions.workflow]` to `/actions/permissions/workflow` (the
  `GITHUB_TOKEN`'s defaults), and `[actions.selected-actions]` to the
  allowlist, checked while `allowed_actions` is `selected`.
  `[actions.fork-pr-contributor-approval]` says whose pull requests from
  forks run no workflow until someone with write access approves it, on
  public repos: `approval_policy = "all_external_contributors"` is everyone's
  from outside, where GitHub's default is `first_time_contributors`.
- `rulesets = [...]` names rulesets, applied as repository rulesets. Private
  repos only get theirs with `private_protection = true` at the top level,
  since rulesets there need GitHub Pro (or Team, for an organization): the
  plan can lapse without the manifest changing. Built in:
  - `protect-default-branch`: no deleting or force-pushing the default branch
  - `require-pr`: changes to the default branch go through a PR
  - `require-pr-title`: the shared PR title check must pass
  - `protect-release-tags`: no deleting or moving `vX.Y.Z` tags

  `forge check` reports a public repo none of whose rulesets is for a branch,
  as its default branch can then be force-pushed.

  A `rulesets/NAME.json` next to the manifest adds a ruleset, or replaces a
  built-in one, with a body in the
  [REST API shape](https://docs.github.com/en/rest/repos/rules).
- `private_ci = "INPUT"` names an input of the shared workflows that
  private repos' calls must turn on and public ones' leave off, like
  `rust-ci.yml`'s `light`: only private repos' Actions minutes are billed.
  Off by default, so every repo runs full CI. Calls of a workflow without
  that input aren't affected.
- `[runner]` runs private repos' Linux jobs on self-hosted runners, whose
  minutes GitHub doesn't bill:

  ```toml
  [runner]
  label = "home"
  # Optional: for runners without a Docker daemon, the buildkitd they
  # build container images on.
  buildkit = "tcp://buildkitd:1234"
  ```

  forge sets each private repo's `FORGE_RUNNER` variable to `label` (and
  `FORGE_BUILDKIT` to `buildkit`), and the shared workflows' Linux jobs run
  on `${{ vars.FORGE_RUNNER || 'ubuntu-latest' }}`; macOS, Windows and
  arm64 jobs stay on GitHub's. A personal account's runners each belong to
  one repo, so every private repo whose workflows run there (a call of a
  shared workflow that doesn't skip private repos, or `own_workflows`)
  must have one online with that label, or forge reports it. Its own
  workflows' Linux jobs take the same `runs-on` expression: forge reports
  one that names GitHub's `ubuntu-…` instead, itself or through its matrix,
  and so bills minutes while the runner sits idle. Public repos must have
  neither the variables nor any self-hosted runner: anyone can open a pull
  request there, and its jobs would run on your machine.
- `release_tag_prefix`: the latest GitHub release of each repo must be
  tagged this plus `X.Y.Z`. A repo can set its own, or `releases = false` for
  releases that aren't versions of it (a Homebrew tap's bottles, say).
- A repo's `own_workflows = ["build.yml"]` lists the files in its
  `.github/workflows` that aren't calls of a shared workflow. Any other file
  there is reported, so a repo can't grow a workflow of its own without the
  manifest saying so; a comment next to the list is the place to say why.
- `[max_bytes]` maps a file's path to the bytes it may hold, in every repo
  that has it: `"CLAUDE.md" = 40_000`, for notes every agent's session reads
  whole before it starts, and which grow by themselves. One that's longer is
  only reported.

### Tags

A repo's `tags = [...]` bring the requirements under `[tags.NAME]`. A tag
without a table is just a label. A tag can carry:

- `settings`, applied over the top-level ones and under the repo's own;
- `rulesets`, added to the repo's own;
- `variables = { NAME = "value" }`, Actions variables;
- `secrets = { NAME = "~/path" }`, Actions secrets, read from local files.
  They're only set when missing, since GitHub never reveals their values;
  `forge apply --update-secrets` overwrites them, after renewing a token, say.
  `forbidden_secrets = [...]` must not exist;
- `[tags.NAME.environments.ENV]`, a deployment environment that must exist.
  `deploy_tags = [...]` lets only those tag patterns deploy to it, and no
  branch. Like rulesets, private repos only get theirs with
  `private_protection = true`, since that rule needs GitHub Pro there too;
- `calls = [...]`, shared workflows the repo must call (see below). A repo
  declines one with the `no-WORKFLOW` tag;
- `needs_public = true`, for features GitHub only offers public repos. Every
  public repo then has to carry the tag or decline it with `no-NAME`, and a
  private one carrying it is reported, so a visibility change shows up;
- `[tags.NAME.lints]`, lints every Cargo package must set (or inherit from
  `[workspace.lints]`), at least this strictly, in Cargo's `[lints]` shape;
- `forbid_lone_lib = true`: no package with `publish = false` has a
  `src/lib.rs` that only its own `src/main.rs` can use. rustc never calls a
  library's `pub` items dead, as another crate may use them, so code there
  that nothing runs passes CI; with the modules declared in `main.rs`, it
  fails. A package with tests, examples, benches or more binaries, that the
  workspace's others depend on, or with a `[lib]` table, isn't reported;
- `dockerfile_runs = [...]`, commands some `RUN` of the root Dockerfile must
  run;
- `scripts_need = "deno"`: a repo with JavaScript or TypeScript of its own has
  that tag too, which `deno: true` brings in its call of `rust-ci.yml`, or
  declines it with `no-deno`. Otherwise a page whose script doesn't even parse
  passes CI. A script isn't the repo's own if it's minified, in a `vendor`,
  `third_party` or `node_modules` directory, or anywhere under a directory with
  a `package.json`, whose own build is there to check it.

Lints, libraries, Dockerfiles, scripts and workflow calls are only reported, since
fixing them means committing to the repo.

### Shared workflows

`[workflows]` maps the file a repo calls a shared workflow from to the
workflow's `uses:` reference:

```toml
[workflows]
"ci.yml" = "lkurcak/forge/.github/workflows/rust-ci.yml@v1"
```

forge reads each shared workflow at that ref, and checks that callers use the
same ref and only inputs it has, and grant every permission its jobs ask for:
GitHub won't start a shared workflow when one of its jobs asks for more than
the call grants, even a job that would be skipped. Calling one tags the repo with the
workflow's name (`rust-ci`) and with each input it turns on
(`container: true` tags it `container`), so those tags' requirements apply.

A caller's file holds the call alone: another job in it is reported (move it
to a file of its own, listed in `own_workflows`). Its triggers are checked
against `callers/NAME.yml`, an example caller kept next to the shared
workflow, at the same ref: a caller may leave triggers out, but add none,
like a tag push to a workflow that only expects the default branch.
`$default-branch` there stands for each repo's default branch. A shared
workflow without that file takes any triggers.

This repo's workflows are public, and anyone can call them at `@v1`, which
moves along with compatible changes:

- [`rust-ci.yml`](.github/workflows/rust-ci.yml): fmt, clippy, tests on
  Linux, macOS and Windows, docs and packaging. clippy's job also fails on
  what cargo itself warns of, like a dependency nothing uses. `msrv: true`
  tests the oldest Rust Cargo.toml's `rust-version` claims too, for
  libraries, whose users build them with their own Rust; an application
  built on recent stable is better off without that second Linux test run. With
  `container: true` it builds and publishes a multi-arch image to ghcr.io
  instead of testing on macOS and Windows. Pushes to the default branch
  that change it publish it as `latest`, and while the registry lacks
  Cargo.toml's version, as `X.Y.Z` and `X.Y` too: merging a version bump
  releases the image, once, and tags build nothing. The build gets the
  commit as the build arg `GIT_COMMIT`: a Dockerfile can declare
  `ARG GIT_COMMIT` in its last stage and pass it on as an `ENV`, so the
  app's health check can report it without making earlier layers miss the
  cache. With `light: true`, for repos whose Actions minutes are billed
  (private ones), it's a sanity check: one Linux job on pull requests (fmt,
  clippy and, unless `tests: false`, the tests), and on pushes only the
  image, for linux/amd64 unless `arm64: true`. Pull requests from `forge deps`
  skip even that one job.
  A pull request or push that changes nothing but `BACKLOG.md`, `backlog/`,
  `CLAUDE.md` and `PROJECT.md`, which no check reads, skips the checks, and
  `ci / ok` passes: a backlog edit merges in about a minute. A push that
  changes nothing else since the commit `latest` was built from publishes no
  image, so what follows `latest` doesn't restart for nothing, and the
  `GIT_COMMIT` an app reports is the last commit that changed it. `untested`
  adds paths of the repo's own to that list, ones the image doesn't hold
  either; anything else, or anything it can't tell, runs everything.
  `slow-tests` names integration tests that take long: on Linux each runs
  in a job of its own beside the test job, which
  runs everything else, so a pull request waits for the longest of them
  rather than their sum (cargo runs test binaries one after another).
  `macos-slow-tests` does the same on macOS, for a test that's long there
  too. `slow-unit-tests` gives a Linux job of its own to a library's unit
  test that takes long, one that sees what the library doesn't export, by a
  filter as `cargo test --lib -- NAME` takes it: the test job passes the
  tests it matches by, with `--skip NAME`. `unit-tests: linux` runs a
  library's unit tests, the library compiled again with `cfg(test)`, in a
  Linux job of their own, `test (unit)`, so that no test job builds the
  library twice; for a repo whose unit tests are the same on every
  platform. `macos: releases` keeps macOS's
  runners, GitHub's scarcest, to the weekly run, manual runs and the pull
  requests that change the version `rust-release.yml` releases: other pull
  requests and pushes test on Linux and Windows. `test-cache: true`
  gives each slow test's job a directory, `FORGE_TEST_CACHE`, kept from the
  default branch's last run of it, for what a test can take from there
  rather than make again. `deno: true` checks the scripts a repo has beside
  its Rust, a page's say, with [Deno](https://deno.com)'s `fmt --check`, `lint`
  and `test`; the repo's `deno.json` says which files each takes.
- [`rust-release.yml`](.github/workflows/rust-release.yml): on a `vX.Y.Z`
  tag, publishes to crates.io through trusted publishing, attaches binaries
  to the GitHub release, and bumps the formula in `{owner}/homebrew-tap` and
  the package in winget-pkgs. forge then checks the latest release reached
  each of them. The release's notes, which winget shows too, are the
  version's entry in `CHANGELOG.md`, under a heading that starts with
  `## [1.2.3]` or `## 1.2.3`; without one, they're GitHub's list of the pull
  requests since the last release.
- [`pr-title.yml`](.github/workflows/pr-title.yml): PR titles follow
  [Conventional Commits](https://www.conventionalcommits.org/). Private
  repos skip it, since their minutes are billed. A skipped check counts as
  passed, so forge leaves the `require-pr-title` ruleset out on private
  repos, even with `private_protection = true`.
- [`t-ci.yml`](.github/workflows/t-ci.yml): checks repos written in
  [T](https://github.com/lkurcak/t-lang), and skips the same changes as
  `rust-ci.yml`.
- [`node-ci.yml`](.github/workflows/node-ci.yml): checks apps built with
  npm, by the scripts in their package.json: `npm run knip`, for what
  nothing uses ([knip](https://knip.dev), a dev dependency), `npm run build`,
  `npm test` and, with `e2e: true`, `npm run test:e2e`, Playwright's tests in
  its Chromium. It skips the same changes as `rust-ci.yml`. The scripts say
  what is checked, so `build` should type-check too. Chromium's libraries
  come from apt: a self-hosted runner needs Ubuntu or Debian, and `sudo`
  without a password.

[`callers/`](callers) has an example call of each, and each workflow's
inputs say what they do.

### Pins

A shared workflow's inputs can pin a release of another repo, like a T
repo's `t-version` and the sha256 of its archive. `[pins]` says which, by
the file the call is in:

```toml
[pins."t.yml"]
release = "lkurcak/t-lang"   # whose latest release the inputs should name
version = "t-version"        # the input holding its tag
sha256 = "t-sha256"          # the input holding an asset's sha256, if any,
asset = "t-lang-{tag}-x86_64-unknown-linux-gnu.tar.gz"   # of this asset
```

`forge check` reports a repo whose pin is behind that repo's latest release.
`forge bump` opens a PR in each such repo moving the inputs there (the
sha256 from the digest GitHub keeps of the asset), and turns on auto-merge,
so it merges itself once the repo's required checks pass: give those repos
the `require-ci` ruleset and `allow_auto_merge`.

### Updating dependencies

`forge deps` moves each Rust repo's Cargo.lock to the newest versions its
Cargo.toml allows (`cargo update`), runs clippy and the tests on this
machine the way `rust-ci.yml` does, and if they pass opens one PR,
`chore(deps): update dependencies`, listing each crate it moved. Where the
repo allows auto-merge, it's turned on. Newer versions Cargo.toml doesn't
allow are listed too, since taking them means editing it. `--dry-run` stops
before the PR. A repo whose PR from an earlier run is still open is left
alone.

With `[deps] wait_days`, a version has to have been out for that many days.
What's new gets built and tested here, and then merged, and by a week after
it's out, a version from a hijacked account has mostly been found. The builds
don't get forge's token either, but they run as your user, so the wait is what
counts. It takes cargo 1.100 (its `min-publish-age`), and a repo whose
toolchain is older is an error. A younger version that's locked already, like
Dependabot's fix for an alert, stays. A repo whose Cargo.toml asks for a
younger one is left alone until that's old enough. Git dependencies don't
wait.

It also names the crates each Cargo.lock holds that nobody maintains any
more, by [RustSec's advisories](https://rustsec.org/advisories/), and what
brings each in. GitHub's advisory database leaves these out, so Dependabot
never alerts on them:

```
✓ shop: up to date
    chrono 0.4.46 is unmaintained, in Cargo.toml and through sqlx: https://rustsec.org/advisories/RUSTSEC-2026-0543
```

The advisory often says what to use instead. The lines don't change the
exit code. A repo that's left alone gets them too, unless it's archived, but
from its Cargo.lock by itself, which may hold an optional crate no feature
turns on. In a repo forge updates, `cargo tree` rules those out.

The PR's commit carries a `forge/deps` status saying what passed. Since the
PR changes nothing but Cargo.lock, `rust-ci.yml` with `light: true` doesn't
run its checks again on it (unless `no-std: true`, whose build forge
doesn't run), so on a private repo the PR costs no Actions minutes. Its
`ci / ok` shows as skipped, so a ruleset requiring that check would block
the PR; private repos have none unless `private_protection` is set.

It takes the place of Dependabot's version updates, which open a PR per
crate, each running CI on minutes a private repo pays for. Dependabot's
security updates still cover vulnerabilities between runs.

Repos are cloned into `forge/repos/OWNER/REPO` in the cache directory
(`$XDG_CACHE_HOME`, else `~/.cache`; `%LOCALAPPDATA%` on Windows) and kept
there, build cache and all, so later runs build incrementally. The checks'
output goes to `forge/logs/REPO.log`.

```toml
[deps]
alerts_only = ["maintenance"]
wait_days = 7   # none by default
```

Repos with a tag in `alerts_only` are only updated while they have open
Dependabot alerts about Rust crates, unless named on the command line.

`wait_days` is for Dependabot's version updates too: `forge check` reports
each entry of a repo's `.github/dependabot.yml`, of any ecosystem, that
doesn't have a `cooldown` with a `default-days` of at least that. Dependabot
waits 3 days by itself, and never for a security fix, so an entry that opens
nothing else (`open-pull-requests-limit: 0`) needs none.

### Committed secrets

GitHub's secret scanning and push protection cover public repos, but not a
user's private ones. `forge leaks` scans those with
[gitleaks](https://github.com/gitleaks/gitleaks#installing), which has to be
installed: every private repo the owner has, managed or not (forks and
archived ones aside), or the repos named, and with `--public` the public
ones too. It reports where each possible secret is (the rule it matched,
when it was committed, and a link to the line) but never the secret, and
exits 1 if it found any. It changes nothing: a secret that made it into a
repo's history is in every clone, so revoke it where it was issued.

Every commit a branch, tag or PR reaches is scanned, since a PR's commits
stay on GitHub after its branch is gone. Repos are fetched into bare clones
under `forge/leaks/OWNER` in the cache directory; the first run scans all
their history, later ones only new commits, and what was found is reported
again on every run. `--full` forgets that and scans all history again.

Each finding has an id. Once its secret is revoked, or if it isn't one,
list the id to stop reporting it:

```toml
[leaks]
ignore = ["home-server:2f1c…:docker/.env:generic-api-key:12"]
```

### Pull requests in winget-pkgs

A release reaches winget by a pull request in
[microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs), whose
pipeline and moderators say through labels what they found. `forge check`
reads those of the latest release's: one that waits for winget's reviewers is
pending, and one for you to look into is reported to fix by hand. That's one
with a label that asks something of you, or that forge doesn't know, or that
has had no news for two weeks.

`forge winget` lists every open one for a package named `{owner}.…`, older
versions' too, each with its link, what its labels say and what a person other
than its author wrote there last, and exits 1 if one is yours to look into:

```
✓ New version: you.tool version 1.2.0
    https://github.com/microsoft/winget-pkgs/pull/12345
    waiting for winget's reviewers: Policy-Test-1.2 (A potential product security policy issue requires manual review)
```

It doesn't read the pipeline's logs on Azure DevOps, nor see one that was
closed: `forge check` says when no open pull request adds the latest release.

### Deployed sites

A repo deployed as a website can give the address of its page:

```toml
[repos.shop]
url = "https://shop.example.com/"
health = "https://shop.example.com/health"   # default: /healthz on the url's host
```

`forge web` fetches each such page the way a browser or phone meets it,
from this machine and without cookies, and reports:

- a missing `<title>`, `<meta name="theme-color">`, or
  `<meta name="viewport">` with `width=device-width` (without it, phones
  show a zoomed-out desktop page);
- an icon that isn't an image: each `<link rel="icon">`, or else
  `/favicon.ico`. A single-page app's page, answering for any path, doesn't
  count;
- no icon for iOS's home screen: `<link rel="apple-touch-icon">`, or else
  `/apple-touch-icon.png`, a square PNG at least 180 pixels wide. Transparent
  pixels get a warning, since iOS shows them as black;
- no web app manifest (`<link rel="manifest">`), which lets browsers install
  the site as an app, or one lacking `name`, `short_name`, `start_url`,
  `display` (`standalone`, `fullscreen` or `minimal-ui`), `theme_color`,
  `background_color`, or icons at 192x192 and 512x512 and a maskable one,
  each there and the size it says. A Content-Type other than
  `application/manifest+json` (or `application/json`) gets a warning;
- a health check that doesn't answer 2xx to anyone, or answers with a
  redirect (to a login, say) or an HTML page. If it answers JSON with a
  `version`, and maybe a `commit`, forge prints them next to the repo, which
  tells you whether a merge has been deployed; if not, that's a warning.

A health check is also where a site can say that work of its own is late: a
sync, a backup, a digest. Have it answer JSON with a `late` list, naming what
hasn't been done for too long and empty when all is well, and point an uptime
monitor at it (in Gatus, `len([BODY].late) == 0`). Keep the status at 200, as
the site still serves, and let the site decide when something is late: it
knows how often the work runs, and one failed run isn't late yet. Leave the
errors in the logs, since anyone can read a health check.

`health = false` leaves the health check out, for a static site. Only repos
with a `url` are checked, and forge exits 1 if a check fails; warnings
don't. Uptime and certificate expiry are better left to an uptime monitor,
which checks every minute rather than when you run forge.

Plain page loads are fine. Firefox with vertical tabs shows its default
icon in the tab while any page loads, so a fast site's icon flickers on
every click however well it's cached
([bug 1918068](https://bugzilla.mozilla.org/show_bug.cgi?id=1918068);
horizontal tabs don't), and Wikipedia's does too. That's for Firefox to fix,
so sites don't work around it: same-document navigation (`pushState` and a
background fetch) costs a few hundred lines of script per site. Use it only
where the design wants it anyway, such as an image opened over its gallery
in image-viewer.

### Merging on green

The `require-ci` ruleset requires the check `ci / ok`. `rust-ci.yml` ends
with it: it passes only if every other job passed or was skipped, whichever
ones a repo's inputs turn on. `t-ci.yml` and `node-ci.yml` are that one job.
So call them from a job named `ci`. With it, and the `allow_auto_merge`
setting, `gh pr merge --auto` merges a PR once all of CI is green. On private
repos it needs `private_protection = true`, and so GitHub Pro.

### Releasing a version bump

`rust-release.yml` releases on a `vX.Y.Z` tag push. A repo that also calls
it on pushes to its default branch (see the file's header) has every
version bump released when it lands: if Cargo.toml's version has no tag
yet, the workflow tags the pushed commit and runs again on the tag. Only a
tag may deploy to the `release` environment, so crates.io and Homebrew are
still only published from tags. On a private repo, that rule needs
`private_protection = true`.

### Also reported

- A `[pins]` input behind the release it pins (`forge bump` opens PRs).
- A latest release whose tag doesn't match `release_tag_prefix`, that lacks
  one of the archives its release workflow builds, or that hasn't reached
  crates.io, the Homebrew formula or winget-pkgs. An open PR delivering it
  shows as pending.
- Open Dependabot alerts, as pending while a bot PR fixing one is under a
  week old. Bot PRs open longer than a week are reported too.
- With `private_ci` set, a private repo's workflow that built the same
  commit more than once in the last week: a branch and a tag pushed
  together each start a run of a workflow both trigger, and both are billed.
- A repo that's been archived. It's read-only, so there's nothing to keep
  in line: take it out of the manifest. `forge apply`, `forge deps` and
  `forge bump` leave it alone, and if it's unarchived, `forge list` shows it
  among the repos the manifest doesn't cover.

## Credentials

forge uses the token gh holds for the manifest's `owner`
(`gh auth token --user OWNER`), so the active gh account doesn't matter.
When gh isn't signed in as the owner, as for an organization, it uses the
active account's token instead, which needs admin access to the owner's
repos. `GH_TOKEN` overrides both.

A token that's allowed less still checks what it may read. `forge check`
ends with what it may not, once for all the repos, and exits 1:

```text
! the token may not read what follows, so it went unchecked
    actions/permissions, actions/runners, security_and_analysis (needs administration=read)
    actions/variables (needs actions_variables=read)
    dependabot/alerts (needs vulnerability_alerts=read) in notes, dotfiles alone
```

Each is what a repo's API path is after its name, or the part of an answer
GitHub left out, with the permissions GitHub says it takes. Repos are named
where the others' was read: a fine-grained token for some repos is answered
by the public ones it isn't for, with what anyone may read.

## API requests

GitHub allows an account 5,000 API requests an hour, whoever makes them.
forge keeps the answers in `forge/api` in the cache directory
(`$XDG_CACHE_HOME`, else `~/.cache`; `%LOCALAPPDATA%` on Windows) and asks
GitHub only whether each still holds, which doesn't count while it does.
Files are read once per version, not once per run. So the first `forge
check` costs about 17 requests per repo, and later ones what changed since,
plus whatever GitHub refuses. An answer nothing has asked for in a month is
deleted, and so can all of them be, at any time.

A refusal can't be kept, and counts each time. So what a token isn't allowed
is asked of as few repos as tell. In a user's repos a token is allowed the
same in every one it's for, and a private repo that answers at all is one of
those: once one refuses a read as beyond the token, the other private repos
aren't asked for it, nor the public ones once one of them has refused it
too. Until then a public repo's refusal may be its own. An organization's
repos are each asked, since what a member's token may do there goes by their
role in each.

GitHub also limits how much is asked for in a short time, without saying how
close one is, and may ban whoever goes on asking once it has refused. So
forge asks for one thing at a time, as GitHub's docs say to: a check of 46
repos takes three minutes, and one of a repo you name, seconds. Once GitHub refuses
for either limit, forge asks for nothing more. The repo it was at is marked
`!`, those after it are left, and the run ends with when GitHub takes requests
again, and exits 1:

```text
! notes
    error: not done, nor the 12 repos after it
error: GitHub takes no more requests until 10:32 UTC: You have exceeded a secondary rate limit
```

`forge land` waits until then and goes on, unless its `--timeout` comes first.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).
