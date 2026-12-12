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

The configuration’s own `[tools]` wins. Among included files, the last one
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
| Included tools, task tools and inherited template tools | Each configuration’s lockfile where that tool is used |
| Project covered by a shared monorepo lock | Root lockfile |
| `.tool-versions` | Only the declaration changes |

The Count scans base and environment configurations together. If a project
has no committed lockfile for the declaration, he updates the manifest alone.

### File discovery

The `mise` manager reads strings, arrays and version tables. In addition to
the examples above, it recognises `config.toml` under `mise/`, `.mise/` and
`.config/mise/`, plus `.config/mise/mise.toml`. In each of those directories,
`conf.d/` can contain non-hidden TOML files or a non-hidden folder with its
own `mise.toml`. Fragments share the lockfile in the directory containing
`conf.d`. Environment names such as `config.prod.toml` select `mise.prod.lock`.
Files with `.local.` in their names are checkout-specific and skipped for updates.

Use [`files`](/guide/configuration/#choosing-files-and-managers) to add a
tool list or `exclude` to remove paths. A custom TOML file that mise never
loads and no configuration includes is a standalone list. It can use a
neighbouring `mise.lock` unless a configuration already owns that lock.
Project registry settings normally don’t govern standalone lists. A
`.miserc.toml` can change discovery. If you override filenames in your shell,
use a recognised configuration name in the repository so the Count can find it.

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
including project’s tools.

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
task versions. Bracketed options on the task tool’s own name work.

In file tasks, `#MISE tools={...}`, `# [MISE]`, `// MISE`, `-- MISE` and
`:: MISE` headers merge in order. Later values replace earlier ones, split
tables retain their keys and the last `extends` wins. Use a single version
or a table with `version`, `path`, `prefix` or `ref` for each task tool.
A list can invalidate the file task’s entire tool set or the containing TOML
file. A malformed TOML header can stop mise from loading any tasks.

## Why did the update stop?

| Symptom | What to check |
|---|---|
| Tool skipped | For `http:` set `version_list_url`. For `s3:` supply a listing URL or `version_prefix`, optionally per platform. A Git-ref install that lists only `HEAD` has no release versions. |
| One lookup fails | Check the tool’s backend, options and [registry settings](/guide/sources/#package-backends-and-the-projects-settings). The Count refuses a public fallback if the project could use a different registry. |
| Several tools fail together | Check the named include, unsupported settings, task headers and monorepo roots. A `.miserc.toml`, `.miserc.local.toml` or `.config/miserc.toml` can change which files mise loads. |
| A lock fails | Check for duplicate aliases, invalid platforms, task files outside the root or a missing sidecar. [Lock verification](/internals/mise/#verify-the-result) lists the checks. |

### Options and branch names

Table options and bracketed options go to [mise lookups](/guide/sources/#mise-lookups).
Use one form per declaration. Installation-only options (`os`, `depends`,
`postinstall`, `lazy`, `lazy_bins` and Rust’s `profile`, `components`, `targets`
and `mr_boxington`) can share a PR with the plain tool. For example,
`rust = "1.100.0"` and `rust = { version = "1.100.0", profile = "minimal" }`
can move together. A branch normally omits options, but when different
options can change the version list the Count distinguishes the branches
by keeping those options in their names.

## Lockfile maintenance

[Maintenance](/guide/lockfiles/#lockfile-maintenance) refreshes declared
entries and preserves orphaned entries and tools whose sources cannot be
reproduced. For `npm:` and `pipx:` tools, commit the corresponding sidecar
directory alongside the lock. An update replaces the old version’s graph
under `.mise/locks/<tool>/<version>/` or `.config/mise/locks/<tool>/<version>/`.

If `idiomatic_version_file_enable_tools` is set, maintenance can relock a
plain single-version file like `.node-version`. The npm manager edits that
file, so the mise lock catches up at maintenance. Entries stay unchanged
if mise could also pick up a version from `package.json`, `go.mod`, `go.work`,
`Gemfile` or `.sdkmanrc`, or if there’s no plain version file.

By default mise uses the lockfile’s recorded platforms, including for tools
like Rust that have no platform entries of their own. With
`lockfile_platforms`, mise uses that list and adds the running platform.
Invalid platforms or conflicting settings block the update.
