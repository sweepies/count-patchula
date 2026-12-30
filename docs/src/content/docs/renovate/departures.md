---
title: "Departures from Renovate"
description: "Where Count Patchula differs from Renovate in ways a Renovate user would trip over: config, defaults, missing features and PR behavior."
---
Check these differences before switching from Renovate. The
[compatibility matrix](/renovate/compatibility/) maps managers, sources and
version schemes. The [migration guide](/renovate/migrating/#option-by-option)
translates options from `renovate.json`.

## Configuration

### Typed Pkl configuration {#pkl-configuration}

Configs are typed Pkl instead of JSON or JSON5, and unknown fields are errors.
Share them with `amends` and `import` of local files. Named presets, `local>`
references, remote imports and config migration have no equivalent.

### Explicit defaults {#explicit-defaults}

The schema supplies [defaults](/guide/configuration/#defaults) without a preset.
These have the biggest effect on your pull requests.

- [Version policies](/guide/versioning/#the-default-depends-on-the-ecosystem)
  keep ranges in npm, Bun, Cargo, `pyproject.toml`, Bundler and Composer.
  In-range updates move only the committed lockfile.
- Actions and images get digest pins.
- Most updates get their own PR and wait for manual merge.
- PRs include release notes, a dependency label and a semantic commit prefix.

### Pkl packages group with their repository {#pkl-repository-groups}

Without a rule, a Pkl package shares a PR with the other dependencies its
GitHub repository ships, such as the `hk` mise tool, because the two usually
have to move together. `group = ""` keeps them apart. See
[Pkl groups](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies).

### Default excluded paths {#default-exclude}

`exclude` covers `node_modules`, `bower_components`, `vendor`, `.git`, `test`,
`tests`, `__tests__`, `__fixtures__`, `fixtures` and `examples` at any depth.
Renovate only adds most of these with `config:recommended`. Amending adds to the
list and a `!` entry re-includes a path, while assigning a new Listing replaces
it.

### Prefixed patterns {#match-syntax}

A pattern is a path-aware glob unless it starts with `regex:`. Prefix `!` to
negate it. Slash-delimited Renovate regexes need rewriting.

### Rules replace lists {#rules}

A later rule replaces values from an earlier one, lists included, where
`packageRules` would merge them. An empty `group` means separate PRs.

### One extractor model {#custom-extractors}

Regex custom managers become Pkl [`extractors`](/guide/extractors/) with
`current`, `source` and `dependency` captures and plain `{capture}`
substitution. There are no Handlebars templates, and Rust regex syntax has no
lookaround.

### Schedules are cron windows {#release-timing}

Use `waitHours` and cron `windows` with a named time zone. A window is due on
the first run after it opens, and empty windows mean any time. Natural-language
schedules and duration strings are not accepted.

### Zero is not unlimited {#limits}

`concurrent` is 10 by default and `perHour` is unlimited. Set `null` to lift a
limit. Zero is rejected, where Renovate reads it as unlimited.

### Branch and commit names {#branch-names}

Branches start with `patchula/` and commits with `chore(deps):`, or `fix(deps):`
for updates with [security priority](/guide/security/#which-fixes-get-priority). Both are configurable. Update
branch protection and automation that match `renovate/`.

## How the Count runs

### No onboarding pull requests {#no-onboarding}

The Count skips repositories without a config, so add one to opt in. In a local
checkout the CLI offers its defaults or a starter `patchula.pkl`, and
`--default-config` uses the defaults without asking.

### Composer VCS repositories are not read {#composer-vcs-repositories}

A package Composer would take from a VCS or artifact repository fails its
lookup. It still works when `composer.lock` records a Composer registry for it,
or an `only` or `exclude` filter keeps that repository away from it. See
[package registries](/guide/sources/#package-registries).

### One other Maven repository fails every lookup {#maven-repositories}

Maven and Gradle lookups use Maven Central, Google's Maven repository and the
Gradle Plugin Portal. An extra repository can serve a different artifact
under the same name and version. If the Count can't tell which one the build
would use, he stops all lookups for that build system. Check the warning for
the [repository declaration](/ecosystems/java/#registry) that caused it.

### Registry credentials are operator settings {#registry-credentials}

Move `hostRules` credentials to [`registries`](/guide/private-registries/) in
the operator settings, keyed by URL prefix. A repository config can't name a
credential. A committed registry credential stops all lookups and branch
updates for the repository. Examples include a literal `_authToken` in
`.npmrc` and a literal `npmAuthToken` in `.yarnrc.yml`.
Lockfile tools get an entry's credentials only with
`tools = true`, and any repository given them can fetch through them by naming
that registry.

### Packages come from their lockfile {#lockfile-registries}

Python package indexes come from `uv.lock`, `poetry.lock` or `pylock.toml`, and
gem sources from `Gemfile.lock` or a plain Gemfile. With a non-public registry or
settings the Count can't parse, commit a lockfile or unrecorded packages fail
their lookup. PHP also prefers the registry `composer.lock` records. This guards
against dependency confusion. See
[package registries](/guide/sources/#package-registries).

### pip requirements files are not maintained {#pip-requirements}

`requirements.txt` and `pip-compile` inputs are listed as skipped, because the
index a package comes from can't be settled from the repository. Move to uv with
`uv init --bare`, then `uv add -r requirements.txt`.

### PDM, Rye, Pixi and Hatch are not read {#python-project-managers}

Only uv's and Poetry's settings are read from `pyproject.toml`. An index named
only in PDM, Rye, Pixi or Hatch settings is ignored, so its packages are looked
up on PyPI. `pdm.lock` is left unchanged. See
[Python registry selection](/ecosystems/python/#registry).

### A run that lost a race exits 5 {#stale-runs}

If a repository changes mid-run, `patchula run` exits 5, which fails a scheduled
[GitHub Actions](/guide/github-actions/) step. The repository is reported
`stale` and the server retries a minute later.

## What gets updated

### Indirect Go requirements {#indirect-go-requirements}

Every explicit `go.mod` requirement is updated, indirect ones included.

### Go modules are tidied {#go-mod-tidy}

`go mod tidy` always runs after `go get`, without `gomodTidy`, so `go.mod` may
change beyond the update. See [go.sum](/ecosystems/go/#gosum) for the fallback.

### Template and test POMs are not build POMs {#maven-template-poms}

A `pom.xml` under test sources or `src/<set>/resources/` is ignored unless a
module or parent path names it. See [Maven and Gradle](/ecosystems/java/).

### mise tools {#mise-backends}

Tools are listed with `mise ls-remote` under the source `mise`. Rules and branch
names use the tool's name, such as `jq` and `patchula/jq-1.x` rather than
`jqlang/jq`, so update package selectors. Options appear in brackets, as in
`rust[profile="minimal"]`, and a rule can still select `rust`. `asdf:`, `vfox:`
and plugin-only registry tools are refused because plugins are repository code.

As a GitHub App, mise gets a read-only token scoped to the repository being
read. A tool released from another private repository, such as
`github:your-org/internal-cli`, is not found. See
[mise lookups](/guide/mise/#mise-lookups).

### mise releases outside a partial version {#mise-partial-versions}

A tool declared as `3.0` moves `mise.lock` within 3.0, and the Count also
proposes changing `3.0` to `3.1`. See
[partial versions and `latest`](/guide/mise/#partial-versions-and-latest).

### mise tools sent to another registry fail {#mise-redirected-tools}

When a mise `[env]` or `[settings]` value may redirect a tool's installer to
another registry, index or proxy, that tool's lookup fails and it is never
relocked. Other tools still update. See
[package backends](/guide/mise/#package-backends-and-the-projects-settings).

### Local mise configurations are not read {#mise-local-configs}

Files with `.local.` in their name are not read. An environment config such as
`mise.ci.toml` locks into `mise.ci.lock`.

### Nix flake inputs {#nix-flake-inputs}

`nix` is on by default, so expect `flake.lock` PRs. See [Nix](/ecosystems/nix/).

### Generated Flux bundles move as one piece {#flux-bundles}

Images inside a generated `gotk-components.yaml` never update on their own,
security fixes included. A new Flux release regenerates the whole bundle. If the
current bundle can't be reproduced from its header, for example because it was
installed with `--registry`, the update is blocked and you regenerate by hand.
See [generated Flux bundles](/ecosystems/containers/#flux-bundles).

### Copier templates are reported, not applied {#copier-templates}

New template tags are reported and get no PR, because applying one runs the
template author's code. Run it yourself from the TUI or with
`patchula apply --copier`, which never passes `--trust`. The Count never edits
`_commit` alone. See [Copier](/ecosystems/developer-tools/#copier).

### A 24-hour release-age wait {#minimum-release-age}

`waitHours` is 24 by default for dated releases. Newer releases show as held
back. [Undated releases](/guide/lookup-policy/#releases-without-a-date), such as
Docker tags, have no wait. See
[the release-age wait](/guide/lookup-policy/#the-release-age-wait).

### Lockfile maintenance is an update type {#lockfile-updates}

`lockFileMaintenance` becomes the `lockfile` update type, configured by rules
for automerge, labels, schedule and wait. It is off by default and weekly when
on. See [lockfile maintenance](/guide/lockfile-maintenance/).

### The wait binds what a lockfile refresh locks {#lockfile-refresh-wait}

A refresh also applies the wait to transitive releases, and its PR is held while
a newly locked release is too new. See
[the refresh wait](/guide/lockfile-maintenance/#the-release-age-wait).

### The wait binds what Cargo locks {#cargo-transitive-wait}

The wait also applies to every crate a Cargo run newly locks, except that a
`security.apply` fix inside the window can bypass it. Rust older than 1.100
can't enforce this and the run warns. See
[Cargo's cooldown](/guide/lookup-policy/#cargos-cooldown).

### A separate patch track {#patch-track}

A patch update is offered alongside the minor one, so expect more PRs than
Renovate's highest non-major proposal.

### Prerelease image tags {#docker-prereleases}

Suffixes starting `-rc`, `-alpha`, `-beta`, `-pre` or `-preview` are
prereleases, so `0.12.0-rc.1` can move to `0.12.0-rc.2` and then `0.12.0`, and
`1.0.0-rc.1-alpine` to `1.0.0-alpine`. Renovate keeps the whole suffix. Stable
tags stay stable unless a
[`permitted` filter](/guide/lookup-policy/#prereleases) allows prereleases.

### Stable releases, not LTS {#release-channels}

Node targets the newest eligible stable release, so it can leave the LTS line.
Add an [LTS rule](/guide/lookup-policy/#release-channels) to stay on it.

### Warnings when auto-merge has nothing behind it {#tooling-warnings}

PRs set to merge and the dashboard warn when there is evidence that no CI, no
required check or no delivery follows the merge. See
[tooling warnings](/guide/auto-merge/#tooling-warnings).

### Tool versions in action inputs are not updated {#version-inputs}

Inputs such as `node-version` on `actions/setup-node` are
[listed as skipped](/ecosystems/github-actions/#version-inputs), where Renovate
updates them for known actions. Move the version to `.tool-versions` or the
tool's version file and point the action at it.

### No new step-level SHA pins in locked workflows {#actions-lock-pinning}

In a workflow listed in `.github/workflows/actions.lock`, `pinDigests` behavior
adds no new SHA pin to a step's `uses:`, since the lockfile records the commit.
Existing pins still update, reusable workflows at `jobs.<id>.uses` still pin,
and unlisted workflows pin as usual. See
[actions.lock](/ecosystems/github-actions/#actions-lock).

### Commit pins are named by their commit's tag {#action-pin-names}

A SHA pin is named by the tag its commit carries. If the version comment
disagrees, the comment is treated as stale and rewritten, so the pin is not
moved back to the commented tag. See
[GitHub Actions](/ecosystems/github-actions/).

### Monorepo action tags {#monorepo-action-tags}

An action in a subdirectory follows its own prefixed tags, such as
`deploy/v1.3.1`, when its pinned commit carries one. Per-repository `versioning`
regex rules for this are unnecessary. See
[GitHub Actions](/ecosystems/github-actions/).

### Reference data merges itself {#reference-data}

CA root bundles, time zone data and the public suffix list skip the wait and
windows, get their own PR and merge once checks pass. Change this if you want to
review them. See [reference data](/guide/configuration/#reference-data).

### Security advisories {#advisories}

The Count checks OSV.dev and image publishers' GitHub advisories, with no
Dependabot alerts or `vulnerability_alerts` permission. Fixes appear on the
normal update PR instead of a separate alert PR. See
[security advisories](/guide/security/).

### Image rebuild advisories {#image-advisories}

A new digest for a pinned image can get security priority when the SBOMs show
high or critical package fixes. See
[container image rebuilds](/guide/security/#container-image-rebuilds).

## Lockfiles

### aube for npm, pnpm and Yarn Classic {#node-lockfile-engine}

aube regenerates `aube-lock.yaml`, `pnpm-lock.yaml`, `package-lock.json`,
`npm-shrinkwrap.json` and Yarn Classic `yarn.lock`, so output can differ
slightly from the native tools. Set `lockfiles.npmEngine = "npm"` for native npm.
Berry stays with Yarn. Format v1 npm locks are refused until you run
`npm install --package-lock-only`. See
[why aube](/ecosystems/javascript/#why-aube-for-npm-pnpm-and-yarn-classic).

### Lockfiles that need repository or package code are refused {#refused-lockfiles}

The Count runs as one user with access to shared caches and credentials.
Build scripts and plugins would inherit that access, so he skips updates
that require running code from a repository or its packages.

- `packages.lock.json`, `Pipfile.lock` and `poetry.lock` are never regenerated.
- Native npm and Yarn Berry locks are refused when they involve git, forge or
  `exec:` sources.
- uv locks that need a build, `pylock.toml` files uv didn't export and Gemfiles
  using `gemspec`, `path:`, `git:` and similar forms are refused.

See [what is refused](/troubleshooting/lockfiles/#what-is-refused) and the
[threat model](/internals/threat-model/).

### Binary lockfiles and chart archives {#binary-lockfiles}

An update beside a binary `bun.lockb`, or a chart that commits its archives, is
held. Switch to text `bun.lock` and stop committing chart archives.
`helm dependency build` fetches them from `Chart.lock`.

### actions.lock {#actions-lock}

Updates relock only the edited workflows the lockfile already lists. Lockfile
maintenance relocks the whole directory with no release-age wait, so expect
moved refs in that PR. An action the run's token can't read holds the update.
See [actions.lock](/ecosystems/github-actions/#actions-lock) for coverage,
composites and verification.
