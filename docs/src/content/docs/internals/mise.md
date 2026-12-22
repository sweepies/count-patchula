---
title: "Running mise"
description: "How the Count validates tool arguments, constructs a temporary mise project and checks the resulting lockfile and sidecars."
---

[Updating mise tools](/guide/mise/) describes which files change.
This page follows those files through the runner. The
[threat model](/internals/threat-model/) explains the trust boundaries.

## Resolve the layout

`patchula-mise` works from repository paths, entry kinds and file contents.
It classifies configurations, follows includes, resolves task templates and
maps each declaration to the lockfiles where it takes effect. Extraction and
the lockfile runner share that resolver. Its registry snapshot identifies
backends for short names and repositories covered by the versions mirror.

`patchula-mise-run` runs the mise on `PATH`, which the server image ships
at the pinned version. A fresh listing runs
`mise ls-remote --json` and then `mise tool --json` for the same tool with
the same token; the listing state stores both, so the backend and any
deprecation message cost no further mise run. A lookup starts in an empty
directory with an isolated home, `MISE_NO_CONFIG`, `MISE_NO_ENV`,
`MISE_NO_HOOKS` and `MISE_SAFE`. The runner allows up to four concurrent
lookups and three minutes per lookup.

## Check arguments and credentials

### Tool names and options

Reject leading dashes in tool names, option keys and string values.
Allow `@` only for an npm scope. Enforce length limits and accept
comma-separated `key="value"` pairs or mise's plain `key=value` form.
Unquoted values must remain strings when parsed.

The runner disables `asdf` and `vfox` with `MISE_DISABLE_BACKENDS`,
rejects explicit plugin names and turns off automatic installation
(`MISE_AUTO_INSTALL=0`). The same name and option checks apply to each
tool sent to `mise lock`.

### Endpoints and tokens

The runner checks URL options before starting mise. It rejects unresolved
hosts, link-local addresses (`169.254.0.0/16` and `fe80::/10`),
`fd00:ec2::254`, `metadata.google.internal` and `metadata`. DNS answers can
change and mise follows redirects. Operators who need to block access to
instance metadata must also restrict it at the network level.

The s3 backend inherits no `AWS_*` credentials. The runner gives it a fresh
home and sets `AWS_EC2_METADATA_DISABLED`. For GitHub it supplies
`MISE_GITHUB_TOKEN` and disables `gh` login, credential commands and Git
credential helpers.

- App server, App discovery and multi-repository Action runs use a
  read-only token scoped to a requesting repository. Release notes use
  the same access rules.
- Personal tokens and single-repository Action tokens pass through to mise.
- Tool options such as `api_url` can send that token to another endpoint.
  The token belongs to a repository that supplied those options.

## Build a temporary project

The lockfile runner recreates the relevant paths outside the checkout.
mise runs in safe mode at the configuration root for the target lockfile.
The runner sets `MISE_ENV` for environment locks and passes validated
platform and idiomatic version file settings separately. It omits project
`[env]`, general settings, hooks and task bodies.

| Input | What reaches mise |
|---|---|
| Configuration | Selected `[tools]`, monorepo root and lock settings, `config_roots` and task includes |
| Top-level `include` | Merged tools in the including configuration, in precedence order. Safe mode ignores the directive itself. |
| Task or template | Selected tools and the task's `extends` relationship. File tasks retain only the necessary headers. |
| Lockfile | Selected tool entries, metadata, package pins and native packages. The runner keeps `tool-stubs` aside. |
| Sidecar | Only `package.json`, `aube-lock.yaml`, `pyproject.toml` and `uv.lock` |

The runner rebuilds declarations from decoded TOML to catch templates even
when escaped. A templated declaration blocks an update and stays locked
during maintenance. A task inheriting tools from a named template is a
separate case. The runner can reproduce that inheritance.

A configuration with an unresolved include supplies no tools. The runner
rejects `path:` installs, `file://` URLs and unsafe options such as
`install_env` or an HTTP backend's `version_expr`, `version_date_expr`,
`version_date_next_expr` and `checksum_expr`. A committed entry must name
a backend the tool can select and contain no URL with a login. When the
first backend is a disabled plugin, mise can use the next backend, such
as `aqua:yarnpkg/berry` for Yarn or `pypi:poetry` for Poetry.

When the declaration still allows the target, such as `3.0` moving to 3.0.2,
it does not tell mise which release to lock. The runner first sets the version
in the tool's committed entry and drops everything but its backend, options
and request, or adds an entry when the lockfile has none for the request. mise
keeps a version its lockfile records and fills in the rest.
`mise lock tool@version` is not used because it records the version as the
request, and `mise install --locked` then finds no entry for `3.0`. When other
declarations share the entry, they keep it and the updated one gets its own.

## Verify the result

1. Match entries by mise's lock key. Strip bracket options and `core:`,
   then map `nodejs`, `golang` and `dotnet-core` to `node`, `go` and
   `dotnet`. Reject ambiguous declarations under the same key.
2. Check that only the expected entries changed. Reject unexpected additions,
   removals and metadata changes, including changes to `lockfile_version`.
   An npm `[package-pins]` row may disappear when the updated entry records
   the same repository as provenance.
3. Check each sidecar against its path and digest. Reject a missing dependency
   graph, an unreferenced sidecar or an unexpected file. Replace the updated
   tool's old sidecar with the new one.
4. Restore unrelated entries, unknown fields and `tool-stubs` from the
   committed bytes. Other managers ignore the sidecar files.

See [tool caches](/internals/tools/#tool-caches) for which downloads can be
reused across runs.
