---
title: "Departures from Renovate"
description: "Where Count Patchula differs from Renovate in ways a Renovate user would trip over: config, defaults, missing features and PR behavior."
---
The Count is an independent project, not a Renovate clone, and he does many
things his own way. This page lists only the differences a Renovate user is
likely to trip over: defaults that differ, features they would expect that are
missing, and behavior that changes their pull requests. The
[compatibility matrix](/renovate/compatibility/) maps managers and options, and
[migrating a config](/renovate/migrating/) translates a `renovate.json`.

## Configuration

### Pkl, not JSON {#pkl-configuration}

- **Renovate:** JSON or JSON5, with named presets, `local>` references and config migration
- **The Count:** Pkl only, with a typed schema; unknown fields are errors. Configs are shared with ordinary Pkl `amends` and `import` of local files, with no remote imports
- **Why:** Typed, composable config that is validated when it loads, without network access

### No presets; explicit defaults {#explicit-defaults}

- **Renovate:** Most of a typical config comes from presets such as `config:recommended`
- **The Count:** No presets. The schema's defaults are exact versions, except that Cargo, `pyproject.toml`, Bundler and Composer default to `preserve` (a release a range already allows leaves the manifest alone, and one daily PR moves the committed lockfiles), digest pins for actions and images, manual merges, one PR per update (a Pkl package [shares one](#pkl-repository-groups) with its repository's other dependencies), release notes, a dependency label and a semantic commit prefix
- **Why:** Every default is visible in the schema, so a config says exactly what it changes

### Pkl packages group with their repository {#pkl-repository-groups}

- **Renovate:** Nothing is grouped without a rule or preset
- **The Count:** A Pkl package and the other dependencies its GitHub repository ships, such as the `hk` mise tool and hk's Pkl package, share the group `owner/repo` and the branch `patchula/jdx-hk`, unless something sets a group for them; `group = ""` keeps them apart
- **Why:** The package describes the tool's configuration at the tool's version, so moving one without the other breaks the build

See [Pkl](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies).

### Default excluded paths {#default-exclude}

- **Renovate:** `ignorePaths` defaults to `node_modules` and `bower_components`; `vendor`, test and example directories are ignored only by the `config:recommended` preset. A repository's `ignorePaths` replaces the list
- **The Count:** `exclude` defaults to `node_modules`, `bower_components`, `vendor`, `.git`, `test`, `tests`, `__tests__`, `__fixtures__`, `fixtures` and `examples` at any depth. Amending adds to the defaults and a `!` entry re-includes a path; assigning a new Listing replaces them
- **Why:** With no preset layer, the defaults carry what a recommended setup ignores; test data and examples hold manifests nobody deploys

### Prefixed patterns {#match-syntax}

- **Renovate:** Match fields accept either a slash-delimited regex or a glob
- **The Count:** A pattern is a glob unless it starts with `regex:` (`glob:` may be written too), optionally negated with `!`; globs are path-aware
- **Why:** No guessing from delimiters, and literal slashes in package names stay literal

### Rules replace lists {#rules}

- **Renovate:** `packageRules` merge, so a later rule adds to an earlier rule's lists
- **The Count:** `rules` apply in order and a later rule replaces whole values, lists included. An empty `group` means separate PRs
- **Why:** A smaller, explicit policy model: the last rule that sets a value wins

### One extractor model {#custom-extractors}

- **Renovate:** Regex custom managers with `currentValue` and `depName` captures and Handlebars templates
- **The Count:** Pkl `extractors` with `current`, `source` and `dependency` captures and plain `{capture}` substitution, in Rust regex syntax, which has no lookaround
- **Why:** One validated model with no executable template helpers

### Schedules are cron windows {#release-timing}

- **Renovate:** Natural-language or cron `schedule` with a `timezone`, and duration strings
- **The Count:** `waitHours` plus cron `windows` with a named time zone; a window is due on the first run after it opens. Empty windows mean any time
- **Why:** A mistyped schedule is an error when the config loads, instead of a window that never opens

### Zero is not unlimited {#limits}

- **Renovate:** `0` means unlimited for limits such as `prConcurrentLimit`
- **The Count:** `concurrent` is 10 by default and `perHour` is unlimited, `null` lifts a limit, and zero is rejected
- **Why:** Zero meaning "unlimited" is easy to set by accident

### Branch and commit names {#branch-names}

- **Renovate:** `renovate/` branch prefix; `semanticCommits` switches the commit style
- **The Count:** `patchula/` branch prefix and a `chore(deps):` commit prefix (`fix(deps):` for security fixes, so release tooling ships them), both overridable
- **Why:** His own identity and predictable messages

## How the Count runs

### No onboarding pull requests {#no-onboarding}

- **Renovate:** Opens an onboarding PR in a repository without a config
- **The Count:** Skips repositories without a config. In a local checkout with no config, the CLI offers its defaults or a starter `patchula.pkl` at a terminal, and `--default-config` uses the defaults without asking
- **Why:** Repositories opt in deliberately

### Composer VCS repositories are not read {#composer-vcs-repositories}

- **Renovate:** Looks a package from a `vcs` or forge repository up in its Git tags
- **The Count:** Reads Composer repositories, path and inline repositories itself, but not VCS or artifact repositories: a package Composer would look for in one fails its lookup, unless `composer.lock` records it from a Composer registry or an `only` or `exclude` filter keeps the repository away from it. See [package registries](/guide/sources/#package-registries)
- **Why:** A VCS repository serves whatever package its `composer.json` names, so the Count cannot tell which packages it shadows without reading its Git history, which he does not do yet

### One other Maven repository fails every lookup {#maven-repositories}

- **Renovate:** Queries every repository a POM, `settings.xml` or Gradle script names and merges what they list
- **The Count:** Looks artifacts up on Maven Central, Google's Maven repository and the Gradle Plugin Portal only when no build file in the repository names another repository. With one anywhere, every lookup of that build system fails, with a warning naming the file and repository once per build. See [package registries](/guide/sources/#package-registries)
- **Why:** Maven and Gradle take an artifact from the first repository that has it and record nothing about which, so merging lists can propose a public artifact that shadows a private one of the same coordinates

### Registry credentials are operator settings {#registry-credentials}

- **Renovate:** `hostRules` in the repository config, with secrets encrypted for the app or passed in by the self-hosted runner
- **The Count:** Uses [`registries`](/guide/private-registries/) in the operator settings file, keyed by URL prefix, with secrets from environment variables or files. A repository config cannot name a credential or a host to send one to. Repositories that commit explicit credential settings are refused outright (no lookups, no branches): auth keys in `.npmrc`, `.yarnrc.yml`, `bunfig.toml`, `pnpm-workspace.yaml`, `composer.json`, `nuget.config`, `poetry.toml`, `pyproject.toml` or `.cargo/config`, or a user **and** password in a field that names a registry URL. Credentials cover registry reads, version lookups and image manifest and SBOM reads for sources that take a registry URL. Lockfile tools get an entry's credentials only when `tools = true` is set, and any repository given them can fetch through them by naming that registry
- **Why:** One server serves many organizations, and a repository config can point a dependency at any URL

### Packages come from their lockfile {#lockfile-registries}

- **Renovate:** Looks a Python package up in every index the project names, `--extra-index-url` included, and a gem in the sources its Gemfile names
- **The Count:** Takes each Python package's index from `uv.lock`, `poetry.lock` or `pylock.toml`, and each gem's source from `Gemfile.lock` or a plain Gemfile. In a project that configures a non-public registry or uses settings the Count cannot parse (such as a Gemfile condition or `git_source`), any package not settled by the lockfile fails its lookup and asks for a committed lockfile. PHP packages also take their registry from `composer.lock` when recorded, before checking `composer.json` repositories. See [package registries](/guide/sources/#package-registries)
- **Why:** With several registries, the same name can be a private package in one and anyone's package on the public one. The lockfile is the tool's own answer; a Gemfile is Ruby, and uv and Poetry pick indexes by rules the Count has not reproduced, so a guess there is how dependency confusion happens

### pip requirements files are not maintained {#pip-requirements}

- **Renovate:** Updates `requirements.txt` and `pip-compile` inputs, looking packages up in the indexes their options name
- **The Count:** Does not read them. Each pip requirements file is listed as skipped with the reason, recommending a move to uv (`uv init --bare`, then `uv add -r requirements.txt`), whose `pyproject.toml` and `uv.lock` it maintains
- **Why:** pip takes each package from whatever index a file's options, the files it includes and the environment name, which cannot be settled for certain from the repository; a guess could propose someone else's package of the same name

### PDM, Rye, Pixi and Hatch are not read {#python-project-managers}

- **Renovate:** Updates `pdm.lock` with PDM, and reads the indexes PDM sources name
- **The Count:** Reads a `pyproject.toml`'s PEP 621 dependencies with uv's and Poetry's settings only. `[tool.pdm]`, `pdm.toml`, `[tool.rye]`, `[tool.pixi]`, `pixi.toml`, `[tool.hatch]` and `hatch.toml` are not read, so an index named only there is not followed and its packages are looked up on PyPI; `pdm.lock` is neither read nor regenerated, and an update leaves it as it was. See [package registries](/guide/sources/#package-registries)
- **Why:** uv covers what these tools do for a project's Python dependencies, locks without building, and keeps a `uv.lock` current; following each tool's index rules is more to reproduce, and to keep exact, for projects that can move to uv

### A run that lost a race exits 5 {#stale-runs}

- **Renovate:** A repository that changes during a run is retried on a later run, and the run itself succeeds
- **The Count:** The repository is reported `stale`, the server runs it again a minute later, and `patchula run` exits 5, so a scheduled GitHub Actions run fails its step
- **Why:** A run that wrote nothing should not look green; the next scheduled run retries it

See [GitHub Actions](/guide/github-actions/).

## What gets updated

### Indirect Go requirements {#indirect-go-requirements}

- **Renovate:** Indirect requirements are off by default
- **The Count:** Every explicit `go.mod` requirement is maintained, indirect ones included
- **Why:** A security fix should not wait for a direct dependency to move

### Go modules are tidied {#go-mod-tidy}

- **Renovate:** Runs `go mod tidy` only with `postUpdateOptions: ["gomodTidy"]`
- **The Count:** Always runs `go mod tidy` after `go get`, and falls back to `go mod download` with a warning when tidy fails or would drop the updated requirement
- **Why:** `go get` keeps the replaced version's `go.sum` lines, which fails CI that checks tidiness. See [go.sum](/ecosystems/go/#gosum)

### Template and test POMs are not build POMs {#maven-template-poms}

- **Renovate:** Reads every `pom.xml` its patterns match, including archetype templates under `src/main/resources/` and Maven Invoker tests under `src/it/`; `config:recommended` leaves out only paths with a `test` or `tests` folder
- **The Count:** A `pom.xml` under `src/<set>/resources/` or a test source set (`src/test/`, `src/it/`, any set named for tests) is neither updated nor read for repositories, unless a `<module>` or a parent's `<relativePath>` (by default `../pom.xml`) names it
- **Why:** Such a POM is a template or a fixture that Maven never builds, and a repository it declares would otherwise fail every Maven lookup of the real build. See [Maven and Gradle](/ecosystems/java/)

### mise tools {#mise-backends}

- **Renovate:** Looks each tool up through its backend's datasource, under the backend's package name
- **The Count:** Asks the mise on `PATH` to list each tool (`mise ls-remote --json --prerelease`) in a sandbox, and reports the tool's own name as its package with the source `mise`
- **Why:** Every backend mise can list works, with mise's own registry and version rules

Rules and branch names use the tool's name: `jq`, not `jqlang/jq`, and `patchula/jq-1.x`. A tool's options travel with it in brackets, so its package is `rust[profile="minimal"]` for `rust = { version = "1.100.0", profile = "minimal" }`; a rule's `packages` selects it by the bare name, `rust`. `asdf:` and `vfox:` tools, and registry names that only have a plugin backend, are refused with a warning, because their plugins are code from the repository being read. See [mise lookups](/guide/mise/#mise-lookups).

As a GitHub App, the Count hands mise a read-only token scoped to the repository being read, not the installation's token. A tool released from another private repository the App can read, such as `github:your-org/internal-cli`, is not found from a different repository, where Renovate's installation token would list it.

### mise releases outside a partial version {#mise-partial-versions}

- **Renovate:** Updates a tool declared as `3.0` only within 3.0, by moving `mise.lock`
- **The Count:** Moves the lockfile within 3.0 too, and also proposes later releases by changing `3.0` to `3.1`
- **Why:** A partial version would otherwise go stale with nothing on the dashboard to say so. See [partial versions and `latest`](/guide/mise/#partial-versions-and-latest)

### mise tools sent to another registry fail {#mise-redirected-tools}

- **Renovate:** Looks a mise tool up through its backend's datasource, which reads no mise `[env]` or `[settings]`
- **The Count:** A tool whose installer a mise configuration's `[env]` or `[settings]` may send to another registry, index or proxy (`NPM_CONFIG_REGISTRY`, `UV_INDEX_URL`, `pypi.registry_url`, `CARGO_REGISTRY_DEFAULT`, `GOPROXY` and the like) fails its lookup, and `mise lock` never relocks it; the configuration's other tools are updated as usual
- **Why:** Looking the tool up on the public registry could propose someone else's package of the same name (dependency confusion), and the Count does not read the sources a mise configuration names for its installers

See [package backends](/guide/mise/#package-backends-and-the-projects-settings).

### Local mise configurations are not read {#mise-local-configs}

- **Renovate:** Reads every `mise*.toml` its file patterns match, `mise.local.toml` and the other `.local` variants included, and knows only `mise.lock`
- **The Count:** Reads every configuration mise reads but the local ones, any name with `.local.`, and locks an environment configuration such as `mise.ci.toml` in its own `mise.ci.lock`
- **Why:** mise treats a local configuration as each checkout's own, not committed, so a pin there is no one's to move; and `mise lock` writes an environment configuration's tools to its environment's lockfile, never to `mise.lock`

### Nix flake inputs {#nix-flake-inputs}

- **Renovate:** The `nix` manager is beta and off by default
- **The Count:** `nix` is on by default; it reads `flake.lock` beside a `flake.nix` and resolves each input as nix would
- **Why:** Locking runs no repository code, so there is no reason to keep it opt-in

See [Nix](/ecosystems/nix/).

### Generated Flux bundles move as one piece {#flux-bundles}

- **Renovate:** Regenerates `gotk-components.yaml` for a new Flux release from the `# Components:` header; the controller images in it update on their own wherever a manager such as `kubernetes` is configured to read the file
- **The Count:** The images in a generated bundle never update on their own, security fixes included; only a new Flux release moves them, by regenerating the bundle. A bundle that `flux install --export` at its own release doesn't reproduce is blocked rather than regenerated
- **Why:** A controller from a newer release can need CRDs the old bundle doesn't serve, and the header doesn't record install options such as `--registry`, which a regeneration would silently drop

See [generated Flux bundles](/ecosystems/containers/#flux-bundles).

### Copier templates are reported, not applied {#copier-templates}

- **Renovate:** Runs `copier update` to move a template to its new tag, with `--trust` when allowed
- **The Count:** Reports the new tag and opens no PR. Copier runs only on your own working tree, with your own `copier`, when you ask for it in the TUI or with `patchula apply --copier`, and never with `--trust`
- **Why:** Applying a template runs the template author's code at a new, unreviewed version; on the server that code would run next to the installation token and other repositories

The Count never bumps `_commit` on its own either, since the next `copier update` would diff from the wrong base. See [Copier](/ecosystems/developer-tools/#copier).

### A 24-hour release-age wait {#minimum-release-age}

- **Renovate:** `minimumReleaseAge` is off by default
- **The Count:** `waitHours` is 24 by default for dated releases; the newest eligible release is proposed and newer ones are reported as held back
- **Why:** It follows mise's default `minimum_release_age`; [releases without a date](/guide/lookup-policy/#releases-without-a-date), such as Docker image tags, have no wait

See [the release-age wait](/guide/lookup-policy/#the-release-age-wait).

### Lockfiles are refreshed daily {#lockfile-updates}

- **Renovate:** `lockFileMaintenance` is off by default, weekly when on, and has its own settings
- **The Count:** a refresh is the `lockfile` update type: on by default, once a day or in your windows, and configured by rules like any other update
- **Why:** Without it, packages only a lockfile names never move until a security fix or a direct update pulls them along

See [lockfile updates](/guide/lockfile-maintenance/).

### The wait binds what a lockfile refresh locks {#lockfile-refresh-wait}

- **Renovate:** `minimumReleaseAge` cannot check what `lockFileMaintenance` locks; the package manager enforces its own setting, or nothing does
- **The Count:** gives each package manager the wait, then dates every release the refreshed locks newly record and holds the PR while one is too new
- **Why:** Most of what a refresh installs is transitive, so without this the wait would cover only the packages a manifest names

See [the release-age wait of a refresh](/guide/lockfile-maintenance/#the-release-age-wait).

### The wait binds what Cargo locks {#cargo-transitive-wait}

- **Renovate:** `minimumReleaseAge` checks only the dependency it updates; what the lockfile gains in the same run is not age-checked
- **The Count:** tells Cargo `registry.global-min-publish-age`, so every release a Cargo update or maintenance resolve newly locks (dependencies it names and transitive crates alike) has waited as long
- **Why:** Holding the named dependency while Cargo locks a newer release of something else quietly defeats the wait; a `security.apply` fix inside the window alone runs `resolver.incompatible-publish-age = "allow"`

See [Cargo's cooldown](/guide/lookup-policy/#cargos-cooldown). Rust older than 1.100 does not understand the keys; the run warns that transitive crates do not wait.

### Exact npm versions {#npm-range-edits}

- **Renovate:** `rangeStrategy` defaults to `auto`, which keeps a caret or tilde range and updates only the lockfile when the new version satisfies it
- **The Count:** `versions = "exact"` pins dependencies and devDependencies; peer ranges are widened, never pinned
- **Why:** Reproducible installs, while consumers keep the peer ranges they support

See [version policies](/guide/versioning/#version-policies).

### A separate patch track {#patch-track}

- **Renovate:** Proposes the highest non-major release
- **The Count:** Offers a patch update alongside the minor one
- **Why:** The smaller upgrade can be taken on its own

### Prerelease image tags {#docker-prereleases}

- **Renovate:** Docker versioning reads everything after the number as a compatibility suffix, so `0.12.0-rc.1` only moves to other `-rc.1` tags, such as `0.13.0-rc.1`, and never to `0.12.0`
- **The Count:** A suffix that starts with `-rc`, `-alpha`, `-beta`, `-pre` or `-preview` is a prerelease, and only the rest of the suffix is kept: `0.12.0-rc.1` moves to `0.12.0-rc.2` and then `0.12.0`, `1.0.0-rc.1-alpine` to `1.0.0-alpine`. A stable tag stays on stable releases unless a [`permitted` filter](/guide/lookup-policy/#prereleases) allows a prerelease
- **Why:** Someone running a release candidate wants the next candidate and then the release, the same as for any other prerelease

### Stable releases, not LTS {#release-channels}

- **Renovate:** Node targets follow the LTS line
- **The Count:** Proposes the newest eligible stable version the policy allows
- **Why:** A hidden LTS restriction should not be inferred from a package name

For an opt-in LTS rule, see [lookup policy](/guide/lookup-policy/#release-channels).

### Warnings when auto-merge has nothing behind it {#tooling-warnings}

- **Renovate:** Automerges as configured, whatever CI the repository has
- **The Count:** Warns on PRs set to merge, and on the dashboard, only on positive evidence: no CI runs on the PR and no checks reported on recent default-branch commits; GitHub's native auto-merge is on and no status check is required; or a security fix merges, nothing runs on the default branch for its files and no checks reported on recent commits. What he can't read is unknown and never warns
- **Why:** An update that merges untested, or merges and never ships, is worse than one left open

See [tooling warnings](/guide/auto-merge/#tooling-warnings).

### Tool versions in action inputs are not updated {#version-inputs}

- **Renovate:** Reads the version inputs of a built-in list of about 85 actions, such as `node-version` on `actions/setup-node` and `version` on `jdx/mise-action`, and updates them
- **The Count:** Reads no action's inputs. Each literal `version`, `*-version` or `*_version` input is [listed as skipped](/ecosystems/github-actions/#version-inputs) with what to do instead: keep the version in `.tool-versions` or the tool's own version file and pass that file to the action's version-file input
- **Why:** What an input means is up to each action, and a hard-coded list covers some actions and silently misses the rest. A version file is one place the Count already keeps current, shared with local development

### No new step-level SHA pins in locked workflows {#actions-lock-pinning}

- **Renovate:** `pinDigests` pins every action reference to a commit SHA
- **The Count:** In a workflow `.github/workflows/actions.lock` lists, he adds no *new* SHA pin to a step's `uses:`. Because the lockfile records the commit itself, `gh actions-lock` would treat the pin as something to unpin. Existing pins still move with updates, `jobs.<id>.uses` reusable workflows still pin, and unlisted workflows pin as before
- **Why:** Two tools writing the same line disagree about who owns the ref; the lockfile is the pin

See [actions.lock](/ecosystems/github-actions/).

### Commit pins are named by their commit's tag {#action-pin-names}

- **Renovate:** Takes a SHA pin's version comment as its current version, and moves the pin to the commit the comment's tag points at when the two differ
- **The Count:** Names the pin by the tag its commit carries in the tag catalog, matching the comment with or without its `v`. When the commit carries another release than the comment names, the comment is stale: the pin is that release, with a warning, and the next update rewrites the comment. Only when no version tag points at the pin's commit does a differing comment tag move the pin to that tag
- **Why:** The commit is what runs. Moving a pin back to an older comment's tag would downgrade what the workflow runs because a comment was not updated

See [GitHub Actions](/ecosystems/github-actions/).

### Monorepo action tags {#monorepo-action-tags}

- **Renovate:** Looks up an action in a subdirectory (`owner/repo/actions/deploy`) among the repository's plain version tags. Tags prefixed with the action's name (`deploy/v1.3.1`) need a `versioning` regex rule per repository, as monorepos such as `grafana/shared-workflows` document
- **The Count:** Follows the action's own prefixed tags when its pin's commit carries one, keeping updates within that prefix and the comment in the form it was written, `# v1.3.1` or `# deploy/v1.3.1`. Dependabot reads the prefix from the pinned commit's tag the same way
- **Why:** Each action in such a repository is released on its own, and the repository's other tags are not its versions

See [GitHub Actions](/ecosystems/github-actions/).

### Reference data merges itself {#reference-data}

- **Renovate:** No built-in category; release age, schedules and automerge apply as configured
- **The Count:** CA root bundles, time zone data and the public suffix list are `reference-data`; by default their updates skip the wait and windows, get their own PR and merge once checks pass
- **Why:** A stale trust store keeps trusting a distrusted CA, and these packages change data, not APIs

See [reference data](/guide/configuration/#reference-data).

### Advisories from OSV.dev {#advisories}

- **Renovate:** `vulnerabilityAlerts` reads the repository's Dependabot alerts and opens separate alert PRs
- **The Count:** OSV.dev only, on by default; updates that fix an advisory are marked and labeled, with no separate alert PRs
- **Why:** Works without Dependabot or the App's `vulnerability_alerts` permission, and fits one batched query per run

See [security advisories](/guide/security/).

### Image rebuild advisories {#image-advisories}

- **Renovate:** Vulnerability alerts cover package ecosystems, not the OS packages inside an image
- **The Count:** Compares a pinned image's old and new SBOMs through OSV.dev; a rebuild whose new digest no longer has an advisory the old digest had is a security update
- **Why:** Rebuilds of a pinned tag are mostly OS security fixes, which otherwise look like any other digest change

See [container image rebuilds](/guide/security/#container-image-rebuilds).

## Lockfiles

### aube for npm, pnpm and Yarn Classic {#node-lockfile-engine}

- **Renovate:** Regenerates npm, pnpm and Yarn locks with npm, pnpm and Yarn, using npm 6 for a format v1 `package-lock.json`
- **The Count:** Regenerates `aube-lock.yaml`, `pnpm-lock.yaml`, `package-lock.json`, `npm-shrinkwrap.json` and Yarn Classic `yarn.lock` with aube; `lockfiles.npmEngine = "npm"` restores native npm for npm lockfiles. Berry `yarn.lock` stays with Yarn. A format v1 npm lock (`lockfileVersion: 1`) is [refused](/troubleshooting/lockfiles/#what-is-refused); upgrade it with `npm install --package-lock-only`
- **Why:** Lockfile updates are 10 to 30 times faster across npm, pnpm and Yarn Classic (up to ~30× for Yarn Classic); [why aube](/ecosystems/javascript/#why-aube-for-npm-pnpm-and-yarn-classic) lists how its output differs from each tool's

### Lockfiles that need repository or package code are refused {#refused-lockfiles}

- **Renovate:** Runs each lockfile tool as the tool runs, so regenerating a lock may run code from the repository and its dependencies. `bundle lock` evaluates the Gemfile and gemspecs, `dotnet restore` evaluates MSBuild projects and package targets, uv, Poetry, PDM and pipenv build source distributions and path dependencies for their metadata, PDM runs lock hooks, and npm and Yarn pack git dependencies and run their scripts
- **The Count:** Never runs code a repository or one of its packages chose. Any update or maintenance run whose lock cannot be regenerated without executing such code is skipped with the reason. `packages.lock.json`, `Pipfile.lock` and `poetry.lock` are never regenerated (use uv for a Python lock that resolves without building). Native npm and Yarn Berry locks are refused when a manifest, override, catalog or lock names a git, forge or `exec:` source. uv locks without building, `pylock.toml` is updated only when exported by uv, and Bundler runs only from a Gemfile the Count renders (`gemspec`, `path:`, `git:` and other unrendered forms are refused). See [what is refused](/troubleshooting/lockfiles/#what-is-refused)
- **Why:** The Count runs as one user for every repository, with its credentials and cache; code one repository's dependency runs there reaches all of them. See the [threat model](/internals/threat-model/)

### Binary lockfiles and chart archives {#binary-lockfiles}

- **Renovate:** Regenerates a binary `bun.lockb`, and with `postUpdateOptions: ["helmUpdateSubChartArchives"]`, the chart archives a chart vendors under `charts/`
- **The Count:** Holds the update as lockfile-pending beside a `bun.lockb`, and holds a `Chart.lock` update when the chart commits its archives; `Chart.lock` itself is regenerated and the archives Helm downloads are not kept
- **Why:** The Count writes text files only. Switch to text `bun.lock`, and leave chart archives out of the repository (`helm dependency build` fetches them from `Chart.lock`)

### actions.lock {#actions-lock}

- **Renovate:** Runs `gh actions-lock` over the whole `.github/workflows` directory
- **The Count:** Runs it only over edited workflows the lockfile already lists, with `--no-onboard` and `--no-narrow` always set. He never adds a workflow or action to the lockfile and never rewrites a `uses:` ref he did not edit. Local `./` composites are never locked, so edits inside them skip the run; a `$/` composite is relocked under the listed workflows that call it
- **Why:** Someone else's broken or unpinned action in an unlisted workflow must not hold the Count's update, and a run that onboards would grow the lockfile he was never asked to write

Lockfile maintenance also runs the tool, with `--relock` over the whole
directory: refs that moved upstream, such as a floating `v7`, are advanced
to their new commits, listed workflows that no longer exist are dropped, and
the maintenance PR lists each moved ref. Renovate's documentation does not
describe a relock, so a Renovate user should expect `actions.lock` in the
maintenance PR. No release-age wait applies to what the relock picks up.

The run authenticates with the run's own GitHub token (a scoped installation
token on the App server, or the token given to the CLI or GitHub Action, as
Renovate hands its token to tools) and reaches github.com only. An action the
token cannot read, such as a private one, holds the update with the reason
rather than publishing a lock that drops it. See [actions.lock](/ecosystems/github-actions/).
