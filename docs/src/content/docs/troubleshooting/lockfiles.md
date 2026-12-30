---
title: "Lockfile failures"
description: "Diagnose a failed tool run, missing registry access or a lockfile the Count cannot safely regenerate."
---

Expand the error on the [dashboard](/guide/dashboard/) and find the first failing command. The CLI log and [JSON report](/reference/report/#actions) include captured output. An update that needs a new lock stays unpublished until the lock can be regenerated.

## Identify the cause

| Symptom | Likely cause | Action |
|---|---|---|
| The reason begins `lockfile pending` | The update sits beside a lock the Count does not regenerate | Find the lock [below](#what-is-refused) |
| The tool or command is unexpected | Another committed lockfile, `lockfiles.npmEngine` or a repository pin | Check [the lockfile command](/guide/lockfiles/#tools-by-lockfile) and [pins and defaults](/guide/lockfiles/#which-tool-version) |
| Lookup worked, but the tool gets a 401 or 403 | The tool has no registry credentials | Check the operator's [`tools` setting and allowed installations](/guide/private-registries/#private-registries-in-lockfile-tools) |
| The tool finished, but the result was rejected | The new lock does not record the requested update | Check [result verification](/guide/lockfiles/#checking-the-result) and the [ecosystem's lockfile rules](/ecosystems/overview/) |
| A transitive security fix fails in npm, though other updates use aube | Lockfile-only fixes in `package-lock.json` always use npm | Check the npm refusals below and whether a dependent or an `overrides` entry [blocks the fix](/guide/lockfiles/#lockfile-only-packages) |
| The same refusal returns every run | A format or declaration the Count refuses | Change the repository as below. A retry alone cannot help |
| Only the scheduled refresh is missing | Maintenance is off or not due | Check that a rule [turns it on](/guide/lockfile-maintenance/), [when it runs](/guide/lockfile-maintenance/#when-it-runs) and whether it already ran since the last window opened |

After the fix lands, request a [repository recheck](/guide/dashboard/#checkboxes). Local dry runs show manifest edits and skip lockfile regeneration.

## What is refused

Some locks cannot be regenerated without running code a dependency chose.
The update that needs one is skipped, with the reason on the dashboard and in
the run report. Lockfile maintenance is held the same way. The reason
stands until the repository changes; no pull request is opened or updated
with a stale lock.

- **`bun.lockb`.** The Count supports Bun's text lockfile. If the reason reads
  `lockfile pending: unsupported lockfile format`, migrate the project from
  binary `bun.lockb` to text `bun.lock`.
- **`gradle.lockfile`.** Gradle dependency locking needs the build itself. The
  reason reads `lockfile pending: unsupported lockfile format:
  gradle.lockfile`. Make the update by hand and refresh the locks with your
  Gradle build.
- **npm and Yarn Berry git dependencies.** npm (with `npmEngine = "npm"`, or for
  a transitive security fix in `package-lock.json`) and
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
  another project's lock records as a local dependency (see [Pkl](/ecosystems/pkl/#lockfile)).
