---
title: "Lockfiles"
description: "How the Count regenerates lockfiles with each ecosystem's real tool, which tools cover which lockfiles, and what happens when one fails."
---
When a manifest changes, the Count regenerates its supported committed
lockfiles and publishes the changes together. If a required tool fails,
the branch stays unpublished. See [what is refused](#what-is-refused) for
unsupported formats and [maintenance](#lockfile-maintenance) for refreshes
without a manifest edit.

## Tools by lockfile

| Lockfile | Tool | Command |
|---|---|---|
| `aube-lock.yaml`, `pnpm-lock.yaml` | aube | `aube install --lockfile-only --ignore-scripts`, once per lockfile, with aube's `default-lockfile` set to that file's name |
| `package-lock.json`, `npm-shrinkwrap.json` | aube, or npm | `npm install --package-lock-only --ignore-scripts`; format v1 locks are [refused](#what-is-refused) |
| `yarn.lock` (Classic, v1) | aube | `aube install --lockfile-only --ignore-scripts`, with `default-lockfile` set to `yarn.lock` |
| `yarn.lock` (Berry) | Yarn | `yarn install --mode=update-lockfile` |
| `bun.lock` | Bun | `bun install --lockfile-only --ignore-scripts` |
| `Cargo.lock` | Cargo | `cargo update -p <crate>@<old> --precise <target>` |
| `go.sum` | Go | `go get <module>@<target>`, then `go mod download` or `go mod tidy` |
| `.terraform.lock.hcl` | Terraform | `terraform providers lock` |
| `uv.lock` | uv | `uv lock --no-build --upgrade-package <package>`, or `<package>==<target>` for a [lockfile-only update](#in-range-updates) |
| `poetry.lock` | none | not regenerated; see [what is refused](#what-is-refused) |
| `pylock.toml` | uv | the `uv export` its header records, again with `--no-build`, after `uv.lock`; see [pylock.toml](#pylocktoml) |
| `Pipfile.lock` | none | not regenerated; see [what is refused](#what-is-refused) |
| `Chart.lock`, `requirements.lock` | Helm | `helm dependency update`; see [Helm](#helm) |
| `PklProject.deps.json` | Pkl | `pkl project resolve --no-cache`, on a `PklProject` the Count renders; see [Pkl](#pkl) |
| `packages.lock.json` | none | not regenerated; see [what is refused](#what-is-refused) |
| `Gemfile.lock` | Bundler | `bundle lock --update <gems>`, on a Gemfile the Count [renders](#uv-and-bundler-run-no-repository-or-package-code) |
| `composer.lock` | Composer | `composer update <packages> --with-all-dependencies --minimal-changes --no-install --no-scripts --no-plugins`, plus `--with <package>:<target>` for a lockfile-only update |
| `mise.lock`, `mise.<env>.lock` | mise | `mise lock` with the lockfile's recorded platforms, under `MISE_ENV=<env>` for an environment's |
| `flake.lock` | nix | `nix flake update <input>`, or `nix flake update` for maintenance |
| `apm.lock.yaml` | APM | `apm lock`, or `apm lock --update` for maintenance |
| `.github/workflows/actions.lock` | gh-actions-lock | `gh-actions-lock --no-interactive --no-onboard --no-narrow --ignore-local-actions --json=valid,findings <workflows>`, or the same with `--relock` and no workflows for maintenance; then the tool's offline `--verify-local` and online `--no-fix` checks over the same workflows |

### mise

The Count regenerates each committed lock that uses the declaration.
See [Updating mise tools](/guide/mise/) to find the lock for a configuration,
included file, task or template. Updates preserve unrelated entries and
replace the changed tool’s sidecars. The [mise runner](/internals/mise/)
describes the reduced configuration and verification checks.

### Cargo

A Cargo update across a semver-incompatible boundary, such as `0.22` to `0.23`
or `1.x` to `2.x`, adds a second entry beside the old one, because other crates
may still require it. The Count runs `cargo update --workspace` for it, which
locks what the edited manifests need and moves no other package, then pins the
entry to the target with `--precise` if Cargo locked a newer release.

### Checking the result

A successful tool exit alone cannot confirm an update. If a change affects
recorded dependencies, an unchanged lock blocks the branch. An unrelated
edit such as a description can leave the lock alone.

The Count checks the requested version in npm, aube, Bun, Cargo, uv,
`pylock.toml`, Bundler, Composer, Terraform provider, Helm chart and Pkl
locks. [Pkl](#pkl) allows a newer release in the same major line.
`pnpm-lock.yaml` and `yarn.lock` have no version read-back check.
[Isolation](#isolation) explains how tools run without install scripts.

## Lockfile-only packages {#lockfile-only-packages}

For a [vulnerable transitive package](/guide/security/#lockfile-only-packages),
the Count can change the lock alone in two formats.

- **Cargo** runs `cargo update -p <crate>@<current> --precise <fix>`.
- **npm** runs twice for `package-lock.json` regardless of `lockfiles.npmEngine`.
  A temporary root override moves every copy at the vulnerable version.
  The second pass restores the original manifest and lets npm check every
  dependent’s range.

Every vulnerable copy must move to the fix and other versions must stay
in place. If a dependent blocks the fix, update that dependent first.
An existing override can also prevent the move. The temporary override
never enters the PR. Other locks in the directory regenerate normally,
with `yarn.lock` set aside while npm runs.

:::caution[Not supported]
Binary `bun.lockb` and `gradle.lockfile` are not regenerated. Bun 1.4
rewrites a committed `bun.lockb` in place, but the Count writes text files
only. An update to a manifest with one of those beside it holds as
lockfile-pending, with the lockfile named in the reason, rather than opening a
PR whose lock disagrees with the manifest. `Pipfile.lock` holds its updates
too, for the reason under [what is refused](#what-is-refused).
:::

aube keeps its own `aube-lock.yaml`, in pnpm's v9 format, beside the manifest.
The Count regenerates a committed one in place. When it sits beside another
lockfile he regenerates both, each by name, and never lets aube start a new
one. Where aube reads several, `aube-lock.yaml` wins over `pnpm-lock.yaml`.

## In-range updates {#in-range-updates}

A release that a manifest's range already allows needs no manifest edit. For
Cargo, `pyproject.toml` (uv), Bundler and Composer the default
[version policy](/guide/versioning/#version-policies) is `preserve`, so such a
release becomes a lockfile-only update: the PR changes the lockfile and no
manifest, and moves that package to the chosen version. The lock may also
contain the transitive changes the new version needs, which Composer resolves
with `--with-all-dependencies --minimal-changes`.

- Cargo, uv and Composer are told the exact version on the command line.
- Bundler cannot be. For it the Count pins the declaration to the
  target for one resolution, restores the manifest, and resolves again, which
  keeps the locked version and writes the original constraint back into the
  lock. The manifest in the PR is untouched.
- The version the update starts from is the one the lockfile records for the
  manifest's own dependency (for Cargo, the crates.io edge of the manifest's
  package, or of every member for a workspace root; not another version of the
  same crate locked for a dependent, a path dependency outside the workspace or
  a git dependency), and the
  new lock must record the target or nothing is published. A workspace root's
  members are read from the manifests in the scan. A virtual root (a
  `[workspace]` with no `[package]`) with none of them there has no locked
  version for its dependencies and gets no lock-only update; a root with its own
  `[package]` always counts that package's dependencies, members or not.
- Without a committed lockfile there is nothing to change, so the release is
  not an update. npm and Bun have no such command, so they only get this when
  the scheduled refresh below runs.

## Why aube for npm, pnpm and Yarn Classic

The Count uses [aube](https://aube.sh) for faster lockfile updates.
The trade-offs depend on the format.

| Format | What to expect |
|---|---|
| npm | The lock works with `npm ci`. A later `npm install` may adjust hoisting or funding metadata. Set `lockfiles.npmEngine = "npm"` for native npm. Trees with local `file:` dependencies [stay with aube](https://github.com/aubepkg/aube/issues/1796). |
| pnpm | Large graphs can contain an extra copy of a package pnpm would deduplicate. |
| Yarn Classic | Unchanged locks [keep their bytes](https://github.com/aubepkg/aube/issues/1885). Some new `resolved` URLs omit the optional `#sha1` suffix. |
| Yarn Berry | Yarn regenerates its own lock because it [rejects aube’s output](https://github.com/aubepkg/aube/issues/1794). The version comes from `packageManager`, then a Yarn 2+ mise pin, then the default below. |
| Bun | Bun regenerates `bun.lock`. |

## Which tool version

Tools run through `mise exec` with an explicit version. A repository's own pins
win: `mise.toml` and `.tool-versions` entries for the relevant tool,
`.python-version`, `.ruby-version`, `packageManager`, and the
highest of the pin and `go.mod`'s `go`/`toolchain` lines for Go. Repository
tasks, environment blocks and hooks are never loaded. A run reads and checks
only the pins of the tools it runs, so a malformed pin for another tool fails
only the lockfiles that tool regenerates. Otherwise the runner's pinned
defaults apply:

| Tool | Default |
|---|---|
| Node | 26.13.0 |
| aube | 2.9.0 |
| Yarn | 4.18.1 (Berry) |
| Bun | 1.4.4 |
| Rust | 1.100.0 |
| Go | 1.27.3 |
| Terraform | 1.17.1 |
| Python, uv | 3.15.2, 0.13.12 |
| Helm | 4.3.2 |
| Pkl | 0.33.1 |
| Ruby | 4.0.9 |
| PHP, Composer | 8.5.8, 2.10.3 |
| APM | 0.35.0 |
| gh-actions-lock | 0.5.1 |

### PHP

The Count downloads a prebuilt [static-php](https://static-php.dev) CLI
through mise's http backend: no compiler or system libraries, but it needs an
exact `x.y.z` version. mise's own `php` tool has only plugin backends, which
no mise of the Count runs.

### Nix

nix is not in mise's registry, so the Count installs a pinned static build of
nix 2.35.5 (Hydra's `buildStatic` binary for x86-64 and ARM64 Linux) through
mise's http backend, checked against its SHA-256. It needs no `/nix`, daemon
or root. There is no static nix for macOS, so on a Mac a `flake.lock` update
fails with a clear reason.

nix runs with a private chroot store (`--store local?root=…`) in the tool
store, its own HOME and configuration directory, and only these settings:
`experimental-features = nix-command flakes`, `accept-flake-config = false`
(a flake's `nixConfig` is ignored) and `max-jobs = 0` (nothing is built). The
system and user `nix.conf` are not read. The GitHub token reaches nix only as
`access-tokens = github.com=…`, for its GitHub API calls. Locking reads
`flake.nix` but does not evaluate the flake's outputs, so no repository code
runs.

nix fetches what `flake.nix` declares, so before it runs the Count reads the
declared inputs, nested input overrides included, under nix's restricted
evaluation, which fetches nothing and reads only the flake's directory. An
input `flake.nix` adds or points somewhere refused fails the branch before any
request. After nix runs, every node it added or changed in the lock is checked
the same way, and an update must lock exactly the revision that passed the
lookup and its release-age wait: if the branch moved in between, the update
fails and is retried with the newer revision. Inputs that an upstream flake
declares for itself are fetched by nix before the lock can be checked; a lock
that reaches outside is still never published.

### Helm

`helm dependency update` resolves every dependency in `Chart.yaml`, and in a
deprecated `requirements.yaml` beside it, against its chart repository,
downloads the chart archives into `charts/` and writes the chart's lock:
`Chart.lock`, or `requirements.lock` for a chart of `apiVersion: v1`. Only
the lock is kept; the archives are deleted after the run, and the run fails
if Helm changed or removed any other file in the chart. Helm resolves each dependency again on every run, so a dependency
declared as a range moves to its newest matching release along with the one
the update names. A run that resolves exactly what the lock records changes
only its `generated` timestamp, which is not published.

Helm runs nothing it downloads to do this: a chart's templates and hooks run
only when it is installed. It runs with its own configuration, data and
cache directories and an empty plugin directory, so no downloader plugin
handles a repository scheme. HTTP and OCI chart repositories work as Helm
reads them, without `helm repo add`; a dependency that names a repository
by alias (`@name` or `alias:name`) fails, since the run has no repository
list of the repository's own. A chart that commits its archives under
`charts/` holds the update: the archives would go stale beside the new
lock, and the Count writes text files only.

A `file://` dependency is followed only when it names a chart directory
inside the repository, resolved against the chart's directory the way Helm
resolves it, with no symbolic link on the way or inside. An absolute path,
one that climbs above the repository root, one with no `Chart.yaml`, or a
repository with anything but printable ASCII in it (whitespace or a control
character, which Helm rewrites or drops before it reads the path) holds the
update with the reason: Helm would read that chart, and record its name and
version in the lock, from wherever the path points on the Count's
server. These are Helm 4.3.2's rules, so a repository that pins another
Helm version is refused.

Helm still reads a chart's `requirements.yaml` whatever its `apiVersion`,
and decodes it over `Chart.yaml`: its dependencies, and its `apiVersion` if
it sets one. So the Count updates the dependencies of both files, checks the
`file://` repositories of both and finds credentials for the repositories of
both. A chart of `apiVersion: v1` (or with none) keeps `requirements.lock`;
any other keeps `Chart.lock`. Helm reads either lock, for a chart of any
`apiVersion`, to decide whether the one it resolved is new, so a chart that
holds the lock it does not keep beside the one it does holds the update. The
Count reads both files
the way Helm does, matching field names such as `repository` in any case,
and holds the update with the reason when either is one it cannot read
exactly as Helm does: a file that does not parse, or that holds more than
one YAML document, a duplicate key, a merge key (`<<`), an anchor, an alias
or a tag, or a key with anything but ASCII where Helm matches field names.
Helm reads such a file differently from a plain YAML reader (the first
document, the last of duplicate keys, merge keys merged), so a dependency
the Count missed could name a chart outside the repository.

After Helm runs, every `file://` repository the new lock records is
checked again the same way, and a lock that records a chart outside the
repository is discarded and the update held. That check keeps such a chart
out of a commit; Helm has already read it by then. The check before the run
is what keeps Helm from reading it.

### Pkl

`pkl project resolve` evaluates the project it resolves, and a `PklProject`
is a Pkl module the repository wrote, so Pkl never sees the repository's.
The Count reads the project's dependencies without evaluating it (see
[Pkl](/guide/managers/#pklproject)), writes a `PklProject` that declares
exactly those, each with its name, URI and `checksums` block, and runs
`pkl project resolve` on it in a scratch directory outside the checkout.
Only `PklProject.deps.json` comes back. The lock Pkl writes depends only on
those names, URIs and checksums, not on how the project is written or what
else it sets, and `pkl project resolve` reads no `evaluatorSettings` of the
project, so the lock is byte for byte the one the repository's own project
gets.

Pkl reads `~/.pkl/settings.pkl` from the home directory its user account
names, whatever `HOME` says, and keeps its package cache there. The run
passes a settings module of the Count's own and `--no-cache`, so neither
your settings nor a cache another run filled is read; resolving reads only
package metadata, never a package's archive.

Pkl locks each package at the newest version of its major version that any
package in the graph asks for. So the new lock may record a newer version
than the update names, which counts as moving it, and raising a version
that the graph already asks past leaves the lock as it was, which is not a
failure. Lockfile maintenance leaves `PklProject.deps.json` alone: Pkl
resolves exact versions from each package's own metadata, which a published
version never changes, so a refresh would move nothing.

A project with a local dependency (`import("…")`) is refused: its lock
records the other project's own package and dependencies, which the Count
does not read. So is a project that another project's committed
`PklProject.deps.json` records as a local dependency: that lock would go
stale beside the new one, and Pkl refuses to evaluate a project whose lock
is older than what its dependencies declare.

### pylock.toml

A `pylock.toml` is regenerated only when uv wrote it with `uv export`. Its
`created-by` must be `uv`, and its header must record the command, which uv
writes unless `--no-header` was given. The run repeats that command after
`uv.lock` is regenerated, with `--no-build`, keeping only `--format
pylock.toml`, `-o pylock.toml` and the options that choose what the export
includes: `--extra`, `--no-extra`, `--all-extras`, `--group`, `--no-group`,
`--only-group`, `--all-groups`, `--no-default-groups`, `--dev`, `--no-dev`,
`--only-dev`, `--package`, `--all-packages`, `--prune`, `--no-emit-package`,
`--no-emit-project`, `--no-emit-workspace`, `--no-hashes`, `--no-annotate`
and `--no-editable`. Any other option, another command such as `uv pip
compile`, or a missing header holds the update with the reason. With no
committed `uv.lock`, uv locks from scratch as the command would, and the
`uv.lock` it writes is not kept. A `pylock.toml` pip wrote is refused: pip
records neither the requirements nor the options it locked, and `pip lock`
builds a project directory to read its metadata. Only `pylock.toml` itself
is read, not a named `pylock.<name>.toml`.

### APM

`apm lock` is APM's lock-only mode. It resolves every package and downloads it
into `apm_modules/` to record its commit and content hashes, but it deploys
nothing to agent directories such as `.github/` or `.claude/`, and runs no
package content: no scripts, hooks or MCP servers. Only `apm.lock.yaml` is
kept; `apm_modules/` never enters the commit. Git may use the `file`
protocol as well as `https` in this run, because APM clones each package from
its own local cache. APM reads only `apm.yml`, so a manifest named
`apm.yaml` gets no lockfile refresh.

### gh-actions-lock

The Count keeps the existing coverage of `.github/workflows/actions.lock`.
`--no-onboard` prevents adding workflows and actions. `--no-narrow` preserves
the way refs are written, including SHA pins.

| What changed | What gets relocked |
|---|---|
| Workflow already in the lock | That workflow |
| Unlisted workflow or local `./` composite | No lock change |
| Same-repository `$/<dir>` composite | Every listed workflow that reaches it, including nested calls |
| Reusable workflow at `jobs.<id>.uses` | Outside the tool’s step-level coverage |

An unreadable workflow or composite can make the caller set unknown.
The Count holds the affected update. Symlinked workflow and action files
stay out of the tool’s checkout. A private action needs a token that can
read it. Rate limits and outages make the update wait.

The tool receives `GH_TOKEN`, `GH_HOST` and `GH_REPO` for github.com.
The App server supplies a scoped installation token. CLI and Action runs
use their run token. Neither `gh` nor `git` is on the tool’s `PATH`.

#### How verification works

1. Run the offline `--verify-local` check over the same workflows.
2. Check every covered step’s `uses:` under its workflow, using lowercase
   owner and repository without the subpath. A pinned SHA must match the
   recorded commit.
3. Run `--no-fix` online to check action manifests at their locked commits.
   An omitted composite dependency blocks publication. Only `actions.lock`
   may change.

#### Refreshing moved refs

[Maintenance](#lockfile-maintenance) runs `--relock` across the whole
workflow directory. Floating refs and moved tags advance only when the old
commit is in the new history. There’s no age cutoff. The PR lists the old
and new commits under each affected workflow.

A broken ref or invalid file can stop this pass even in an unlisted workflow.
If a listed workflow uses a new action, run `gh actions-lock` to add it
first. Maintenance removes deleted workflows and deletes the lock when
the last listed workflow disappears. The remaining coverage must match
the surviving listed workflows and pass both verification steps.

## The tool store

Persist `PATCHULA_TOOLS_DIR` or the default `tools/` under the cache
directory. On first use, mise on `PATH` bootstraps the Count’s pinned mise.
The Count records each installation and refreshes its timestamp after
successful runs. Failed runs keep installed tools. An interrupted install
without a record is rebuilt after a 30-minute allowance.

| Command | Effect |
|---|---|
| `patchula tools install` | Preinstall pinned defaults, for example during an image build |
| `patchula tools prune --days 30` | Remove unused versions after 30 days, keeping pinned defaults. Also clear the private Nix store and fetcher cache regardless of age. |

Pruning means Nix downloads its inputs again. Schedule it if large inputs
such as `nixpkgs` accumulate. Each tool command has a 180-second limit.

Plugin backends `asdf` and `vfox` are disabled. Yarn uses
`aqua:yarnpkg/berry` and Poetry uses `pypi:poetry`. If a tool came from
a plugin, the Count removes its stored versions before reinstalling.

Local runs can hard-link Node, Go, Bun, aube, Yarn, uv and Terraform from
your mise data directory on the same filesystem. Pruning leaves the
originals alone. Failed links, escaping symlinks, plugins, APM and
location-dependent installs such as Python, Ruby and PHP require a fresh
install. The server always installs its own tools.

## Isolation

Lockfile jobs use separate temporary trees from a persistent partial clone.
Checkout operations take turns. Regeneration runs in parallel up to one
branch per CPU core, capped at four.

Each process receives an explicit environment with isolated home and
package-manager paths. Parent tokens, cloud credentials, Git helpers and
personal tool settings stay out. Git receives a temporary credential
header for checkout. See [registry credentials](#private-registries-in-lockfile-tools)
for package access.

| Input | What the tool sees |
|---|---|
| `.yarnrc.yml` | A temporary copy without `yarnPath`, plugins, `networkSettings` or general variable substitutions. A registry that needs an unavailable variable stops Yarn. |
| `.npmrc` | Only `registry=` and `@scope:registry=` for npm, pnpm, aube and Bun |
| `bunfig.toml` | Registry and scope URLs. Credentials come from the operator. Security scanners and other settings stay disabled. Unreadable files and variable-based registry URLs block regeneration. |

npm, aube, Bun, Yarn and Composer skip install scripts. Composer also
disables plugins. The checkout retains the original configuration files.

### uv and Bundler run no repository or package code

If resolving dependencies requires executing a build or evaluating project
code, the Count holds the update or maintenance run. The dashboard and
report explain why.

**uv** runs with `--no-build`, `UV_NO_BUILD=1` and an explicit interpreter
version. Workspace members can still require a build for dynamic metadata.
The Count checks every workspace `pyproject.toml` and refuses dynamic
fields, including a dynamic version, and members outside the workspace.
Source distributions and path dependencies that require a build also fail.

**Bundler** receives a generated Gemfile in a temporary directory beside
a copy of `Gemfile.lock`. Only the lock returns. The generated file contains
literal `source`, `gem`, `group`, `platforms` and `ruby` entries. Bundler
uses `BUNDLE_VERSION=system` with no project `.bundle/config` or Git transport.

Remove unsupported Gemfile constructs such as `gemspec`, Git or path gems,
`git_source`, `plugin`, `eval_gemfile` and `install_if` before retrying.
`GIT`, `PATH` and `PLUGIN SOURCE` lock sections also prevent regeneration.

### Process lifetime and output

Each tool leads a process group. On exit, timeout or cancellation the
runner kills remaining members. A helper that deliberately leaves the
group with `setsid` can outlive it. On failure the runner retains up to
4 KiB from each output stream. See the
[tool-specific safeguards](/internals/threat-model/#how-each-tool-keeps-to-it).

## What is refused

Some locks cannot be regenerated without running code a dependency chose.
The update that needs one is skipped, with the reason on the dashboard and in
the run report, and lockfile maintenance is held the same way. The reason
stands until the repository changes; no pull request is opened or updated
with a stale lock.

- **npm and Yarn Berry git dependencies.** npm (with `npmEngine = "npm"`) and
  Yarn pack a git dependency to prepare it, which runs its `prepare` and pack
  scripts whatever `--ignore-scripts` or `enableScripts` say. The update is
  refused when any `package.json` in the repository, its `overrides` or
  `resolutions`, a Yarn catalog or `packageExtensions` entry, or the lock
  names a source other than a registry version, range or tag, an `npm:` alias,
  `jsr:`, `workspace:`, `catalog:`, a local path (`file:`, `link:`, `portal:`,
  `./`), a Yarn `patch:` of one of those, or an http(s) `.tgz` or `.tar.gz`
  that is not on a git forge. That refuses git URLs, `github:` and other forge
  shorthands, `owner/repo`, forge archive URLs and Yarn's `exec:`. Their runs
  also have no Git transport, a guard in npm's runs stops the process npm
  starts to prepare a git dependency, and Yarn's runs cannot reach the GitHub
  hosts its GitHub fetcher downloads from, so a git dependency of a registry
  package fails the run instead; a regenerated lock that records one is thrown
  away and the update refused. aube and Bun lock git dependencies without
  running their scripts, so pnpm, aube, Bun and (through aube) npm and Yarn
  Classic locks are not refused for them.
- **npm format v1 locks.** A `package-lock.json` or `npm-shrinkwrap.json`
  whose `lockfileVersion` is below 2 is npm 6's legacy format, which aube
  cannot read and npm 7 and newer rewrite in a newer format. An update or
  maintenance that would move one is skipped before any tool runs, whatever
  `npmEngine` says. `npm install --package-lock-only` with npm 7 or newer
  upgrades the lock to `lockfileVersion` 2 or 3.
- **`packages.lock.json`.** `dotnet restore` evaluates MSBuild projects,
  props and targets, the repository's and those of every package it
  restores, so no NuGet lock is regenerated. An update to a project with a
  `packages.lock.json` is skipped.
- **`Pipfile.lock`.** `pipenv lock` builds every path, editable and VCS
  dependency, the project itself included, to read its metadata, which
  runs its build backend. `PIP_ONLY_BINARY` keeps it from building index
  packages, but not those, and pipenv has no setting that stops it, so no
  `Pipfile.lock` is regenerated. An update to a project with a
  `Pipfile.lock` beside it holds as lockfile-pending.
- **`poetry.lock`.** Poetry builds a package whose metadata is not static
  to read it, which runs its build backend, and loads plugins while it
  locks. It has no setting that stops every build, so `poetry.lock` is not
  regenerated. An update or lockfile maintenance that would move one is
  skipped with the reason, before any tool runs, even for a `uv.lock`
  beside it. uv locks without building, so a project that wants its Python
  lock kept current can move to `uv.lock`.
- **Links the run would read.** The Count checks a lockfile run's files out
  of the base commit, and a symbolic link or submodule among them is never
  followed: it stays out of the tool's tree. One no tool of the run reads
  changes nothing, such as another project's lockfile or a file of another
  ecosystem. One a tool does read holds that directory's lockfiles, with a
  reason that names the link. A tool reads its own ecosystem's manifests
  and settings anywhere in the repository, since a workspace or path
  dependency can reach them, the mise configurations its version comes
  from at and above its directory, and its lockfile at or above its
  directory; a Go `go.sum`, a Nix `flake.lock`, a Helm, mise or APM lock
  and an npm `package-lock.json` or `npm-shrinkwrap.json` count anywhere. A
  mise run also reads every tool list and task file the mise file selection
  takes, so one that is a link holds the repository's mise locks. An
  update whose directory is held is skipped. Lockfile maintenance skips
  only the held directories, names them in its warnings, and is held whole
  when nothing else changed.
- **uv and Bundler** projects whose lock needs a build or a
  Gemfile form the Count does not render: uv metadata it would have to
  build, a `pylock.toml` uv's header does not
  describe or pip wrote, and a Gemfile with
  `gemspec`, `path:`, `git:`, `github:` and other forge keys, `git_source`,
  `plugin`, `eval_gemfile`, `install_if` or a line the Count does not read, or
  a `Gemfile.lock` with `GIT`, `PATH` or `PLUGIN SOURCE` sections.
- **`PklProject.deps.json`** for a project whose dependencies the Count
  cannot read without evaluating it, one with a local dependency, or one
  another project's lock records as a local dependency (see [Pkl](#pkl)).

## Tool caches

Lockfile tools keep the package data they download in `tool-caches/` under
the cache directory, split into partitions so a run never shares a cache
with something it should not reach. A run chooses its partition like this:

- **`public`** — shared by every installation and the CLI. A run may use
  it only when the extraction decided every file it can read is
  public-only: every registry, index or fetch source its manifests,
  settings and lockfiles name is the ecosystem's well-known public
  registry, a well-known public forge, or a local source that fetches
  nothing. Anything uncertain, unreadable or undecided fails closed, and
  so does a run with no such file to decide on.
- **`installation-<hash>`** — one partition per installation
  (`installation-<sha256 of the GitHub credentials scope>`, or
  `installation-local` for the CLI), for every run that is not provably
  public-only and holds no operator credentials: a private or unreadable
  `.npmrc`, a Gemfury-style index URL, a lockfile `resolved` URL on a
  non-public host — and equally two installations that happen to name the
  same private registry, which never share a partition.
- **`private-<hash>`** — for runs given operator credentials, named by a
  hash of the credentials' scopes.

There is no read-only lower layer: a run never reads a partition it did
not choose, since a public package of the same name could then satisfy it
without the private feed, and a partition warms after its first run.
Credential files still live only in the run's own directory and are
deleted when it finishes.

Go needs no file verdicts: in `public` it runs with
`GOPROXY=https://proxy.golang.org` — no `direct`, which could fetch
anonymously from a host only the server's network reaches — so what it
can fetch is public by construction. A Go run that fails there, on an
internal module the proxy cannot serve, is rerun in the installation
partition with Go's default environment, so repositories with internal
modules keep working.

`mise lock` downloads some tools' archives to checksum or verify them, for
every platform the lockfile records, and keeps only mise's download store
(`downloads-cas`) in its partition. mise keys a stored download by its URL
and request headers, asking the server whether it changed before reusing it,
or by a checksum together with the URL that served it, and hashes it again
before use, so a download one repository caused cannot stand in for another
URL's. The rest of mise's cache — version listings and release metadata,
which mise keys by tool name and not by every option that steers them —
stays in the run. The store is `public` when every tool the run locks fetches
from the source its name picks: a core tool, an `aqua:` package, a `github:`
repository, or a shorthand whose every backend in mise's registry is one of
those, with no option but the ones that change only how mise installs it
(`os`, `depends`, `postinstall`, `lazy`, `lazy_bins`, and Rust's toolchain
options). A URL or a checksum in the committed `mise.lock` does not count:
mise resolves an entry it has to complete from the tool's own source. Any
other tool — an `http:` URL, an `api_url`, an npm or PyPI package — puts the
run in its installation's partition.

Partitions keep each repository's private packages apart. No lockfile tool
runs repository or package code, so what a run can reach is what its tool
fetches: a run reads only the partition it chose, and a package it caches
there is never served to a run that could not have fetched it.

A partition a run uses is held shared, so eviction never removes one in use,
and tools whose caches are not documented for concurrent use — aube, Bun,
Yarn, Composer, Bundler, Helm and mise — run one at a time in it.
Partitions unused for 14 days are pruned, and `lockfiles.cacheGiB` (default
20, minimum 1) caps their size: the least recently used private partitions
go first, `public` last.

## Private registries in lockfile tools

Lockfile tools get a [registry entry's](/guide/sources/#private-registries)
credentials only when the entry sets `tools = true`; APM, Nix and the Gradle
wrapper read no private registries and get none, and neither does `mise
lock`, which relocks every tool from the source its name picks. In the server,
`allowedInstallations` decides which installations' tools are given them,
and the CLI gives them to every repository it runs on. Any repository given
an entry's credentials can fetch through them by naming that registry, so
these settings decide which repositories may read it.

Each tool gets the credentials in the form it reads, only for its own run:

| Tool | Form | Credentials | Matched by |
| --- | --- | --- | --- |
| aube (npm, pnpm and Yarn Classic locks), npm, Bun | `//host/path/:_authToken` or `:_auth` in its user configuration | bearer, basic | prefix |
| Yarn (Berry locks) | `npmRegistries` in its user configuration | bearer, basic | the registry URL, exactly |
| Cargo | `CARGO_REGISTRIES_<NAME>_INDEX` and `_TOKEN` | bearer, basic | the sparse index URL of each registry `.cargo/config.toml` or `.cargo/config` names |
| Helm | `repositories.yaml` for an https chart repository, the registry `config.json` for an OCI registry (`auth`, or `registrytoken` for a bearer token) | basic; bearer for OCI | host and port; Docker Hub (`docker.io`, `registry-1.docker.io`) by Docker's own key, as Helm looks it up |
| Pkl | an `Authorization` header under `http.headers` in the settings module the run passes | bearer, basic | prefix, as the glob `<prefix>/**` |
| Bundler | `BUNDLE_<HOST>` | basic | host |
| Composer | `COMPOSER_AUTH` | bearer, basic | host |
| Go | `~/.netrc`, with the host in `GOPRIVATE` | basic | host |
| uv | `~/.netrc` | basic | host |
| Terraform | `TF_TOKEN_<host>` | bearer | host |

Files are written with owner-only permissions and removed when the tool
finishes. Cargo sends the token as the `Authorization` header, so it gets the
header a lookup sends: `Bearer <token>` or `Basic <base64>`. Cargo runs
outside the repository and reads none of its configuration; it gets each
registry that the `.cargo/config.toml` and `.cargo/config` files at or above
the project define under a `tools` entry, by name, index and token, and
the directory's committed [publish-age
cooldown](/guide/lookup-policy/#cargos-cooldown) — or the job's `waitHours`
when that is longer — by environment, so crates a resolve newly locks wait
as long as the ones an update names. A configuration that is a symlink to a
file inside the repository is read from that file, as extraction reads
it; one whose link leaves the repository or ends anywhere else, that sits
in a linked `.cargo` folder, or that is not text fails the directory's
Cargo jobs with the reason, rather than running Cargo without its
registries. Cargo resolves a lockfile in one
pass, so the job's one wait covers everything that resolve newly locks —
the crate the update names and transitive crates alike. A semver-crossing
update runs `cargo update --workspace`, and when the age check leaves a
release it needs out of reach the failure reads as Cargo's ordinary
refusal, "did not resolve … to requested version", not its publish-age
line. Naming the age explicitly on every
invocation also means a `.cargo/config.toml` above the runner's own
directories cannot impose one the repository never committed. A
`security.apply` fix that lands inside the window is the one job that runs
`resolver.incompatible-publish-age = "allow"`. Rust older than 1.100
ignores the variables: the cooldown still binds the direct targets lookup
picks, but the run warns that transitive crates in that directory do not
wait. A name defined more than one way, or that the tool would fold onto another
name, gets nothing, and so does a URL not written in its normal form (lowercase host, no
user, escapes or backslashes). Go fetches the modules under a credentialed
host from the host itself, never through the public module proxy or checksum
database.

Bundler, Composer, Go, uv and Terraform send credentials to every URL
on the host, so they only get an entry whose prefix is a bare host, with no
path or port, and that is the only entry on its host, for any installation.
Helm sends them to every URL on the repository's host and port, and to no
other port, so it gets an entry whose prefix is a bare host, with its port
when it names one (`https://harbor.example:5000`), and that is the only
entry on that host and port. An entry with a port reaches only a repository
written with that exact host and port (`oci://harbor.example:5000/charts`);
an entry without one reaches only a repository on https's own port, written
without a port or with `:443`. Helm gets an https repository's credentials
over https only. Pkl adds a header to every request whose URL its glob
matches, so it gets no entry whose prefix holds a character its glob does
not match literally (`* ? [ ] { } \`, and `@ + ! ( )`, which it reads as
extglob syntax), and none
that encloses another entry, for any installation: the Count's own requests
under the inner entry take its credentials or none, while Pkl would send the
outer one's. A
credential a tool cannot take is left out without a warning, and the tool
then fails on the registry: a bearer entry for Bundler, Go or
uv, a basic one for Terraform, a `.netrc` user or password with whitespace,
quotes, a backslash or `#`, a Cargo
registry name outside ASCII letters, digits, `-` and `_`,
a Bundler or Terraform host with `_`, a Bundler host without a
dot, a Bundler user or password with characters other than letters, digits
and `-._~!$&'()*,;=` (and `:` in a password),
and a Cargo registry whose index is not `sparse+`. Composer puts basic credentials in the URL of the Git
commands it runs for a VCS repository on that host, where other processes on
the host can see them. No other entry may sit under a `tools` entry's prefix,
because npm, aube and Bun would send the broader entry's credentials there,
and the prefix cannot hold `=` or `;`, which `.npmrc` keys cannot. Lockfile
tools read the registries the repository names, never a
[mirror](/guide/sources/#mirrors).

When a tool fails while it holds credentials, the failure shows none of its
output, which may quote what the private registry answered, only how it
failed: a timeout or its exit status. The repository's
own registry, proxy and TLS settings apply as each tool reads them. npm,
aube and Bun match credentials by host and path whatever the scheme, and
Bundler, Composer and uv by host whatever the scheme or port: a
repository that names the host over plain HTTP or on another port, or turns
TLS checks off, or a registry that serves plain-HTTP download URLs, sends the
credential unencrypted or to another service on the host.

## Lockfile maintenance

```pkl
lockfiles {
  refresh = true
  waitHours = 168
}
```

The Count uses one `patchula/lock-file-maintenance` branch to refresh
committed locks within the manifests’ ranges.

| Setting | Effect |
|---|---|
| `refresh = true` | Enable at most one refresh per ISO week |
| `waitHours` | Minimum time since the last successful refresh |
| Update windows | Replace the default Monday 00:00–04:00 UTC window |

The first run after a scheduled time picks up the refresh. Failed attempts
don’t count as completed refreshes. Closing the PR allows another next week.
An [unsupported lock](#what-is-refused) can hold maintenance.

- **Cargo** uses the strictest active release wait across update classes
  for the repository’s crates.io dependencies. If a rule cannot be evaluated,
  the error names the dependency and holds the job.
- **GitHub Actions** [relocks moved refs](#refreshing-moved-refs) without
  a release-age wait. If this fails while other locks change, the PR keeps
  those changes and reports a warning. Otherwise the branch fails.
- **mise** refreshes [declared entries](/guide/mise/#lockfile-maintenance)
  and preserves entries it cannot reproduce.

For Go updates, `tidyGo = true` substitutes `go mod tidy` for `go mod download`.
