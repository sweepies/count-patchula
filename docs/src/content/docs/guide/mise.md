---
title: "Updating mise tools"
description: "Find the declaration and lockfiles a mise update changes, resolve shared tools and tasks, and diagnose skipped or refused updates."
---

To predict a mise update, find the file that declares the version and the
configurations that use it. The Count edits the declaration once. Each
configuration that uses that version can contribute a lockfile to the PR.

## Which file changes?

Suppose two projects include the same tools. Project `a` pins its own Node
version and project `b` takes both versions from the shared file.

```toml
# shared.toml
[tools]
node = "22.0.0"
jq = "1.7.1"
```

```toml
# a/mise.toml
include = ["../shared.toml"]

[tools]
nodejs = "24.0.0"
```

```toml
# b/mise.toml
include = ["../shared.toml"]
```

With a committed `mise.lock` in each project, these are the files affected
by each declaration.

| Tool | File edited | Locks regenerated |
|---|---|---|
| `jq` | `shared.toml` | `a/mise.lock` and `b/mise.lock` |
| `node` 22 | `shared.toml` | `b/mise.lock` |
| `nodejs` 24 | `a/mise.toml` | `a/mise.lock` |

The configuration's own `[tools]` wins. Among included files, the last one
to declare the tool wins. Aliases such as `nodejs` and `node` count as one
tool. A project that overrides a shared declaration contributes neither its
lockfile nor its settings to the lookup for the overridden version.

## Find the lockfile

| Declaration | Usual lockfile |
|---|---|
| `mise.toml` or `.mise.toml` | `mise.lock` in the same directory |
| `sub/mise.toml` | `sub/mise.lock` |
| `.config/mise.toml` | `.config/mise.lock` |
| `mise/config.toml` or `mise/conf.d/tools.toml` | `mise/mise.lock` |
| `mise.ci.toml` | `mise.ci.lock` under `MISE_ENV=ci` |
| Included tools, task tools and inherited template tools | Each configuration's lockfile where that tool is used |
| Project covered by a shared monorepo lock | Root lockfile |
| `.tool-versions` | Only the declaration changes |

The Count scans base and environment configurations together. If a project
has no committed lockfile for the declaration, he updates the manifest alone.

### Partial versions and `latest`

A partial version such as `3` or `3.0`, `latest` and `lts` leave the release to
mise, and `mise.lock` records the one it picked. These declarations default to
`versions = "preserve"`, whatever `defaults.versions` says. The Count updates
from the locked version.

| Declared | Locked | New release | What changes |
|---|---|---|---|
| `3.0` | 3.0.1 | 3.0.2 | `mise.lock` |
| `3.0` | 3.0.1 | 3.1.0 | `3.0` becomes `3.1`, and `mise.lock` |
| `latest` | 3.0.1 | 4.0.0 | `mise.lock` |
| `3.0` | no entry | 3.0.2 | nothing |
| `3.0` | no entry | 3.1.0 | `3.0` becomes `3.1`, and `mise.lock` if there is one |

`lts` stays on the newest LTS release line. If the lockfiles that record a
declaration hold different versions for it, the Count updates from the lowest.
Without an entry he does not know which release is installed, so commit a
`mise.lock` to get updates and [advisories](/guide/security/#mise-tools) for
releases the declaration allows. `.tool-versions` has no lockfile, so partial
versions there become exact ones.

To pin these tools instead, set `exact` in a [rule](/guide/rules/#precedence).

```pkl
rules {
  new Rule {
    note = "Pin mise tools."
    select { managers { "mise" } }
    apply { versions = "exact" }
  }
}
```

### File discovery

The `mise` manager reads strings, arrays and version tables. In addition to
the examples above, it recognizes `config.toml` under `mise/`, `.mise/` and
`.config/mise/`, plus `.config/mise/mise.toml`. In each of those directories,
`conf.d/` can contain non-hidden TOML files or a non-hidden folder with its
own `mise.toml`. Fragments share the lockfile in the directory containing
`conf.d`. Environment names such as `config.prod.toml` select `mise.prod.lock`.
Files with `.local.` in their names are checkout-specific and skipped for updates.

Use [`files`](/guide/configuration/#choosing-files-and-managers) to add a
tool list or `exclude` to remove paths. A custom TOML file that mise never
loads and no configuration includes is a standalone list. It can use a
neighboring `mise.lock` unless a configuration already owns that lock.
Project registry settings normally don't govern standalone lists. A
`.miserc.toml` can change discovery. If you override filenames in your shell,
use a recognized configuration name in the repository so the Count can find it.

### Native packages

The Count doesn't update mise's native packages, the experimental
`[packages]` table and a task's `packages`. He lists each one under
**Skipped** on the dashboard. Tools in the same file still update, and the
packages' pins in `mise.lock` stay as committed.

mise locks these packages only for the platform it runs on. To move them, run
`mise packages upgrade` on each platform the lockfile covers, adding
`--task <name>` for a task's own packages.

### Shared monorepo locks

```toml
monorepo_root = true

[monorepo]
config_roots = ["packages/*"]
lockfile = true
```

Here `packages/api/mise.toml` uses the root lock. Literal paths and `*`
work, including `./packages/*`. The deprecated `experimental_monorepo_root`
also identifies a root. Check that every project is covered by one root.
Missing, nested or competing roots, uncovered projects, symlinks, paths
outside the repository and patterns containing `**`, `?` or `[` can leave
ownership ambiguous. The Count refuses the affected lookups.

## Include tools or tasks

| Key | What the path names | How mise reads the file |
|---|---|---|
| `include` | Literal path relative to the configuration file | Merge its `[tools]` into the configuration |
| `[task_config] includes` | Task file, glob such as `tasks/*.toml`, or directory searched recursively | In TOML each top-level table defines a task, even a table named `tools` |

For `include`, use a readable repository file. Remote sources, URLs,
absolute paths, home-relative paths, templates, directories and missing or
invalid files fail lookups for the configuration. An included file can
contain tools, environment entries, variables, hooks and other keys mise
accepts in fragments. Move `[settings]`, tasks and any further `include`
to the configuration itself. The included environment applies to the
including project's tools.

Paths resolve one component at a time. In `dir/../tasks.toml`, `dir` must
exist as a directory. Neither `file.toml/../tasks.toml` nor `file.toml/`
matches a file. Avoid symlinks and globs such as `tasks/../*.toml`.
The Count cannot safely reproduce those paths. If safe mode ignores a task file outside its configuration root, move it
inside the root to allow the lock update.

### Tasks and templates

Without explicit task includes, the Count searches `mise-tasks`,
`.mise-tasks`, `.mise/tasks`, `.config/mise/tasks` and `mise/tasks` beside
the project, skipping hidden entries. He also reads tasks in the config.

```toml
# mise.toml
[task_templates.check]
tools = { jq = "1.7.1" }

[tasks.lint]
extends = "check"
run = "jq empty package.json"
```

The task inherits `jq`. A tool set directly on the task overrides its
template. Unused templates contribute no updates. For `mise.lock` the Count
searches for the nearest base definition. For `mise.ci.lock` he searches
the nearest directory with a visible definition, preferring CI over base
within that directory. A shared task can therefore use different templates
in different projects or environments.

Use one level of `extends` and define the template in a configuration.
Missing templates, template chains and definitions in task files are
unsupported. Check for options on a matching `[tools]` entry too, including
aliases. The Count cannot reproduce how mise combines those options with
task versions. Bracketed options on the task tool's own name work.

In file tasks, `#MISE tools={...}`, `# [MISE]`, `// MISE`, `-- MISE` and
`:: MISE` headers merge in order. Later values replace earlier ones, split
tables retain their keys and the last `extends` wins. Use a single version
or a table with `version`, `path`, `prefix` or `ref` for each task tool.
A list can invalidate the file task's entire tool set or the containing TOML
file. A malformed TOML header can stop mise from loading any tasks.

## mise lookups

The Count runs `mise ls-remote --json --prerelease <tool>` with the mise on
`PATH`, which the server image ships at his pinned version, and his
[tool store](/internals/tools/#the-tool-store). The bundled registry
snapshot maps short names to backends. The running binary supplies versions,
release dates and links when the backend knows them.

Use a short name like `jq` or a backend such as `aqua`, `github`, `gitlab`,
`forgejo`, `packslip`, `npm`, `pypi`, `cargo`, `go`, `gem`, `dotnet`, `conda`,
`spm` or `core`. Packslip accepts `owner/repo`, `github.com/owner/repo`,
a nested tool path or a publisher's domain. See [which file changes](#which-file-changes) and [how to find the lockfile](#find-the-lockfile).

- **Options.** A tool's table options or bracketed options travel with the
  lookup, including `api_url` and `version_list_url`. Each declaration has
  its own options. An array uses the first version's options for listing.
- **Release policy.** The Count disables mise's default 24-hour wait when
  listing versions. His [release-age rules](/guide/lookup-policy/#the-release-age-wait)
  decide when to propose each update, so `waitHours = 0` lets a tool update
  as soon as a lookup finds the release. [Prerelease rules](/guide/lookup-policy/) apply to
  versions marked as prereleases even when the version looks stable.
  Versions without dates, including some `go:` releases, have no age wait.
  The Count skips versions he cannot order and reports unclassifiable pins.
- **Node LTS.** A separate `mise ls-remote node lts` supplies the LTS line.
  If it fails or returns nothing, only LTS users see the problem.
- **Release notes.** When the listing lacks a release URL, the Count can
  find the upstream repository through npm, PyPI or crates.io. Without
  a repository there are no notes.
- **Deprecated tools.** Beside each listing the Count runs `mise tool --json
  <tool>`, which names the backend mise picks and, from mise 2026.12.9, the
  message mise's registry gives a deprecated tool, such as a tool renamed
  under a new short name. The Count shows that message on the
  [dashboard](/guide/dashboard/) and in the description of every PR that
  updates the tool, and keeps proposing its updates. Its newest release may
  belong to the replacement and fail to lock; moving to the new name is a
  change you make yourself. A mise that prints no such field reports no
  tool as deprecated.
- **Caching.** Listings, with what `mise tool` said, last an hour per tool,
  options, mirror and access scope. Public data can be shared. A private repository's own releases
  and uncertain sources such as tools with options stay repository-scoped.
  A manual retry or failed lookup triggers a fresh request.

The [mise runner](/internals/mise/) uses a clean environment, safe mode and
no plugin backends. It installs nothing during lookup. Tool options can
change where requests go, including requests carrying the GitHub token.
With App credentials the Count uses a read-only token for the requesting
repository. With a personal token, mise receives that token. Review
[credential handling](/internals/mise/#check-arguments-and-credentials)
before enabling custom endpoints.

### Package backends and the project's settings

A lookup runs without the project's configuration. If that configuration
could send an install to another registry, index or proxy, the Count
refuses the affected lookup. Otherwise he could propose a public package
with the same name. Maintenance leaves that tool's lock entry in place.

| Backend | Settings and variables to check |
|---|---|
| `pypi`, `pipx` | Python backend settings such as `pypi.registry_url`, `PIP_*`, `UV_*`, `PIPX_*` |
| `cargo` | `cargo.registry_name`, `CARGO_*` including alternate registry indexes |
| `gem` | `GEM_*`, `GEMRC`. The installer runs outside Bundler. |
| `dotnet` | `NUGET_*`, `DOTNET_*` and non-default NuGet feeds in, above or below the tool directory |
| `go` | `GO*`, including `GOPROXY`. `[settings.go]` also affects core Go. |
| `spm` | `GIT_*` |
| Core Python and Ruby | Build definitions and roots (`PYTHON_BUILD_DEFINITIONS`, `PYTHON_BUILD_ROOT` and the Ruby equivalents) |
| Core Rust | `RUSTUP_*` and `CARGO_HOME` |
| `npm` | Registry variables, scoped registries and npm settings other than `package_manager` |

These checks include aliases and short names such as `aws-cdk` that resolve
to a package backend. The backend's own `[settings]` table and variables
that select its user configuration directory can also affect lookup.
An unknown backend can read any variable, so any `[env]` entry can block it.

**npm installers.** Embedded aube can see registry variables when mise
exports them to a task or activated shell. Check `NPM_CONFIG_REGISTRY`,
`npm_config_registry` and scoped keys such as `"npm_config_@scope:registry"`
even if npm is a fallback. External npm, pnpm, Bun and `aube_cli` installers
also see `NPM_CONFIG_*`, `PNPM_CONFIG_*`, `AUBE_*`, `YARN_*`, `COREPACK_*`,
`BUN_*` and user config locations (`HOME`, `USERPROFILE`, `APPDATA`,
`XDG_CONFIG_HOME`). Choosing an installer alone doesn't redirect a tool.

**Project files.** In mise 2026.12.15 these installers generally run globally
or in the tool's own directory. The project's `.npmrc`, `.yarnrc.yml`,
`bunfig.toml`, `pip.conf`, `uv.toml`, `pyproject.toml` and `.cargo/config.toml`
therefore don't redirect mise tools. NuGet feeds are the exception above.
The same files can still affect dependencies handled by other managers.

**If all tools fail**, check for unreadable configurations, unsupported
tables (`[plugins]`, `[tool_alias]`, `[secrets]`), `MISE_*` variables,
`_.file`, `_.source` or settings such as `override_config_filenames`,
`disable_backends` and `use_versions_host`. Hooks, skills, native packages,
`[upgrade_prs]`, task settings,
lockfile settings and supported [includes and templates](#include-tools-or-tasks)
can coexist with updates. A fragment's environment applies wherever it is
included.

## Why did the update stop?

| Symptom | What to check |
|---|---|
| Tool skipped | For `http:` set `version_list_url`. For `s3:` supply a listing URL or `version_prefix`, optionally per platform. A Git-ref install that lists only `HEAD` has no release versions. |
| One lookup fails | Check the tool's backend, options and [registry settings](#package-backends-and-the-projects-settings). The Count refuses a public fallback if the project could use a different registry. |
| Several tools fail together | Check the named include, unsupported settings, task headers and monorepo roots. A `.miserc.toml`, `.miserc.local.toml` or `.config/miserc.toml` can change which files mise loads. |
| A lock fails | Check for duplicate aliases, invalid platforms, task files outside the root or a missing sidecar. [Lock verification](/internals/mise/#verify-the-result) lists the checks. |

### Options and branch names

Table options and bracketed options go to [mise lookups](#mise-lookups).
Use one form per declaration. Installation-only options (`os`, `depends`,
`postinstall`, `lazy`, `lazy_bins` and Rust's `profile`, `components`, `targets`
and `mr_boxington`) can share a PR with the plain tool. For example,
`rust = "1.100.0"` and `rust = { version = "1.100.0", profile = "minimal" }`
can move together. A branch normally omits options, but when different
options can change the version list the Count distinguishes the branches
by keeping those options in their names.

## Lockfile maintenance

[Maintenance](/guide/lockfile-maintenance/) refreshes declared
entries and preserves orphaned entries and tools whose sources cannot be
reproduced. For `npm:` and `pipx:` tools, commit the corresponding sidecar
directory alongside the lock. An update replaces the old version's graph
under `.mise/locks/<tool>/<version>/` or `.config/mise/locks/<tool>/<version>/`.

If `idiomatic_version_file_enable_tools` is set, maintenance can relock a
plain single-version file like `.node-version`. The npm manager edits that
file, so the mise lock catches up at maintenance. Entries stay unchanged
if mise could also pick up a version from `package.json`, `go.mod`, `go.work`,
`Gemfile` or `.sdkmanrc`, or if there's no plain version file.

By default mise uses the lockfile's recorded platforms, including for tools
like Rust that have no platform entries of their own. With
`lockfile_platforms`, mise uses that list and adds the running platform.
Invalid platforms or conflicting settings block the update.
