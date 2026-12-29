---
title: "JSON report"
description: "The JSON report printed by patchula lookup --json and patchula run --json: repositories, dependencies, updates and lookup failures."
---
`patchula lookup --json` and `patchula run --json` print one report for the
whole batch. This page describes schema version 11.

```json
{
  "schemaVersion": 11,
  "repositories": [{
    "repository": "owner/repo",
    "status": "complete",
    "reason": null,
    "packageFiles": [{
      "path": "Cargo.toml",
      "dependencies": [{
        "manager": "cargo",
        "name": "serde",
        "package": "serde",
        "current": {"value": "1", "version": "1.0.0", "digest": null},
        "updates": [{
          "newValue": "1", "newVersion": "1.1.0", "newDigest": null,
          "updateType": "minor", "group": null
        }]
      }]
    }]
  }],
  "stats": {"requests": 12, "notModified": 9, "cacheHits": 3, "extractionHits": 0, "lookups": 4, "phaseMicros": {}}
}
```

Readers should reject any other `schemaVersion`. Unknown fields are rejected
too, so a new field means a new version. Version 11 added a dependency's
`deprecated` metadata. Version 10 turned each
[`warnings`](#warnings) entry from a string into an object with a `scope`
and a `message`. Version 9 removed a `heldBack`
entry's `count`, which always equaled the length of its `versions`.
Version 8 added `cooldown` to a
`heldBack` entry, naming the repository's committed Cargo cooldown (`hours`
and the config `file` that commits it) when the cooldown rather than
`waitHours` holds the release, and to an `updates` entry, set only on a
security fix proposed inside the cooldown so the lockfile run knows Cargo
must allow the too-new release. Version 7 added the repository
`stale` status for a repository that changed under the run, and `stale` as
a pull request action status, with the `actions` object at its own version
3; version 6 split branch and pull request statuses, added the `stale`
branch status and limited an image `state` to the ones in
[security](/guide/security/), with the `actions` object at its own version
2; version 5 added a dependency's
`registry`; version 4 added the `reason` of a notice that is not a template
update; version 3 added an image rebuild's `image` check.

## Phase timings

`stats.phaseMicros` maps each phase of the batch to its time in microseconds:
`discovery`, `extraction`, `lookup`, `policy`, `digest`, `image`, and for a run
`write`. `total` is the whole batch. Two groups say where a run's `write` went:

| Phase | Steps |
|---|---|
| `write.…` | `controls` (dashboard ticks and the batch PR), `restore` (unchanged PRs settled from receipts), `lifecycle` (existing PRs), `recheck` (catalogs read again before a write), `banner`, `lockfiles`, `cleanup` (obsolete branches), `branches`, `notes` (waiting for release notes), `pull-requests` and `settle` (merges and the dashboard) |
| `lockfiles.…` | `slot` (waiting for a free job), `checkout`, `install` (tools), `cache` (waiting for a tool's cache) and `tool` (running it) |

Only steps that ran are listed. Repositories and lockfile jobs run side by
side and their times are added up, so a step can exceed `write` or `total`.

## Repositories

| Field | |
|---|---|
| `repository` | `owner/name` |
| `status` | `complete`, `skipped`, `stale` or `error` |
| `reason` | Why it was skipped, raced or failed; null when complete |
| `packageFiles` | Files with dependencies, each with a `path` and `dependencies` |
| `warnings` | Optional. Files skipped, stale registry data and similar; see [below](#warnings) |
| `skipped` | Optional. Declarations that are not read as versions, such as images built from variables: `manager`, `path`, `line`, `value` and `reason` |
| `notices` | Optional. Newer versions that are reported and never proposed: a [Copier template](/ecosystems/developer-tools/#copier)'s tags, which only `copier update` applies, and a release whose declaration cannot be rewritten to allow it without guessing, such as a Composer `^1 \| ^2` needing 3.0. Each has `manager`, `path`, `line`, `name`, `package`, `current`, `available`, and `compareUrl` when the host has a compare page; the second kind also has a `reason` |
| `lookupFailures` | Optional. Dependencies whose lookup failed; see [below](#lookup-failures) |
| `tooling` | Optional. [Tooling warnings](/guide/auto-merge/#tooling-warnings) that hold on a live run, one per rule: `rule`, optional `detail` (`native` for `merge-without-ci`, `reviews-only` or `tagged-release`), the `branches` it applies to, and optional `silenced` with the reason from `warnings.quiet` |
| `defaultBranch`, `commit` | Optional. The branch and commit that were read |

A `complete` repository with no package files had nothing the Count supports.

A `stale` repository is one that changed under the run (its default branch
moved, a pull request it was reconciling changed, its write inventory
disagreed with what the run read, or a catalog it served from the cache
changed before the write read it again), so the run stopped before writing
against the stale view rather than report a failure. Only a real run reports it: the
report carries `actions` and is never a dry run. The server runs the
repository again, and `run` exits 5 when a repository went stale and none
errored.

## Warnings

Each entry in `warnings` is a `message`, the text the CLI prints, and the
`scope` of what it leaves uncertain. The scope decides which pull requests
the Count still closes, cleans up and merges in that run; see
[closing a PR](/guide/pull-requests/#closing-a-pr).

```json
"warnings": [
  {"scope": {"kind": "file", "path": "config/app.yml"},
   "message": "config/app.yml: skipped: invalid YAML"},
  {"scope": {"kind": "package", "source": "github-tags", "package": "actions/checkout"},
   "message": "actions/checkout: the SHA pin has no version comment, and no version tag of actions/checkout points at commit 0123abcd…"}
]
```

| `scope.kind` | Fields | Leaves uncertain |
|---|---|---|
| `repository` | | Everything: an advisory lookup that failed, an include chain too deep to read, an unread Flux file that may hold a `HelmRepository` |
| `file` | `path` | What the file and the files beside and below it declare |
| `source` | `source` | Every lookup from the source, such as npm behind a registry that needs an environment variable |
| `package` | `source`, `package` | One package's lookup or evaluation |
| `run` | | Nothing about the repository: the run's own caches, banners and lockfile tools |

## Lookup failures

Each entry in `lookupFailures` is a dependency whose registry lookup failed,
so its updates are unknown. A repository with lookup failures is still
`complete`, and the failure is not repeated in `warnings`.

```json
"lookupFailures": [{
  "manager": "npm",
  "path": "package.json",
  "name": "is-number",
  "package": "is-number",
  "datasource": "npm",
  "kind": "network",
  "message": "HTTP 503"
}]
```

| Field | |
|---|---|
| `manager`, `path`, `name`, `package` | The dependency, as in `packageFiles` |
| `datasource` | Where it was looked up, such as `npm`, `docker` or `github-tags` |
| `kind` | `network` (unreachable, or a 5xx answer), `auth` (401, 403 or 407), `not-found`, `rate-limit`, `parse` (an answer the Count could not read) or `other` |
| `message` | The error in words |

A failed digest lookup, such as an image tag whose digest could not be read,
is a lookup failure too. Declarations in `skipped` and dependencies a rule
ignores are never looked up, so they never fail. `lookup` and `apply` exit 4
when this list is not empty.

## Dependencies

| Field | |
|---|---|
| `manager` | The manager name used in configuration, such as `npm` or `cargo` |
| `name` | The name in the manifest |
| `package` | The registry identity; differs from `name` for aliases |
| `registry` | Optional. The [registry](/guide/sources/#package-registries) the package was looked up in, when it is not the source's public one |
| `occurrence` | Optional. Tells apart the same name declared more than once in a file |
| `current.value` | The text in the manifest, such as `^1.2` |
| `current.version` | The resolved version, or null when unknown |
| `current.digest` | The pinned digest, or null |
| `updates` | Proposed updates, in no particular order |
| `metadata` | Optional. See below |

## Updates

| Field | |
|---|---|
| `newValue`, `newVersion`, `newDigest` | The target; at least one is set. A `null` `newValue` with a `newVersion` is a lockfile-only update: only a lockfile changes. For a direct dependency that is a release its declaration already allows; a transitive package, which has no declaration, moves the same way |
| `updateType` | `major`, `minor`, `patch`, `digest` or `pin` |
| `group` | The group name from configuration, the built-in [Pkl repository group](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies) (`owner/repo`), or null |
| `policy` | Optional. The policy that applies: versions, wait, windows, merge, labels. `waitHours` is the effective wait: a committed Cargo cooldown is already folded in |
| `releaseAge` | Optional. `publishedAt` and the `evaluatedAt` it was judged against |
| `fixes` | Optional. IDs resolved by a security update. Routine image updates still list package fixes under `image.fixed` |
| `cooldown` | Optional. On a security fix, the committed Cargo cooldown the target may sit inside: `hours` and the config `file`. The lockfile run's Cargo must allow the too-new release for this update |
| `image` | Optional. For a pinned image's new digest, the SBOM comparison: `state`, the compared `platforms`, the `sboms` read (`digest`, `source`, `generator`), `os`, `packages`, the `fixed` advisories with their `package` (libraries use `ecosystem:name`), `old` and `new` versions and `platforms`, `introduced` advisory IDs, `introducedDetails` (OSV's records for up to five [selected by ID](/internals/image-sboms/#cost)), `detail` and `silenced` |

## Dependency metadata

| Field | |
|---|---|
| `source`, `kinds` | Where the dependency came from and its kinds, such as `devDependencies`, or `transitive` for a vulnerable package only a lockfile records |
| `locations` | Byte offsets, line, column and a pointer into the file |
| `via` | For a `transitive` package, the direct dependencies whose dependency graph reaches it, as `Cargo.lock`, `package-lock.json` or `aube-lock.yaml` records the graph; absent otherwise |
| `resolution` | How `current.version` was found: `declared`, `lockfile`, `pinned-commit`, `floating-ref`, `release-line` (an installed pin, such as a `.tool-versions` or `.nvmrc` version) or `supported-range` (a runtime constraint such as `engines.node`). `lockfile` covers every manager whose lockfile recorded the resolved version: npm, Bun, Cargo, Bundler, Composer, Pyproject, Go (a `require` version in `go.mod` is the version Go's resolution recorded) and Terraform providers |
| `heldBack` | Updates waiting on release age, per update type, with when they become eligible. An entry's optional `cooldown` (`hours`, `file`) names a committed Cargo cooldown holding the release, in which case `eligibleAt` follows it and the dashboard offers no early-create box |
| `lookup` | When the lookup ran, whether a stored catalog view was reused (`catalog` with `fetchedAt` and `reused`), disabled update types, and versions rejected as deprecated or yanked. Only a dependency that reads its release catalog has a `catalog` and rejected versions. An ignored dependency reads none. Otherwise it reads one when a version update (major, minor, patch or pin) is active for it and it has a version to compare (a lockfile-only package, a branch ref or a runner's `latest` has none), when it is a forge action pinned to a commit whose digest updates are on (its tags' commits come from that catalog), or when it has an advisory and `security.apply` leaves a version update active for its fix. Docker images also need the tag catalog to check publisher advisories when only `security.apply` enables version updates. |
| `tagDigests` | For GitHub Actions, the commit each proposed tag points at, the same one its update pins: the commit this run read for the tag, or the catalog's commit when nothing read the tag this run. A tag whose read failed has no entry |
| `image` | Optional. For a pinned image, the current digest's warning state, in the same shape as an update's `image` |
| `advisories` | Optional. Advisories from OSV.dev and image publishers' GitHub repositories, with `id`, `aliases` (including CVE IDs), `severity`, `summary` and `url`. When known, `fixedIn` gives the lowest fixed release above the current version. A rebuild can have a verified fix in `image.fixed` without a `fixedIn` release. |
| `stale` | Registry data used past its freshness because the registry was rate-limited, with the time it was fetched |
| `deprecated` | Optional. The source's message when it marks the whole package deprecated. Only [mise](/guide/mise/#mise-lookups) sets it, from its registry, such as for a tool renamed under a new short name. It is not a warning: the lookup worked and updates are still proposed |
| `credentialed` | Optional, `true` when a request made to look the dependency up, read its digests or read its image carried an operator registry's credentials or a registry account's token, directly or through a mirror; such a dependency's lookup data is withheld from the [repository API](/server/api/) |

## Actions

`run --json` adds an `actions` object. `lookup` leaves it out.

```json
"actions": {
  "schemaVersion": 4,
  "dryRun": true,
  "branches": [{
    "repository": "owner/repo",
    "branch": "patchula/example-major-0123456789abcdef",
    "baseCommit": "…",
    "status": "planned",
    "reason": "would create branch",
    "message": "chore(deps): update example to 2.0.0",
    "previousCommit": null,
    "commit": null,
    "verified": null,
    "lockfilePending": false,
    "files": [{"path": "mise.toml", "blobSha": "…", "diff": "--- a/mise.toml\n+++ b/mise.toml\n…"}]
  }],
  "pullRequests": [{
    "repository": "owner/repo",
    "branch": "patchula/example-major-0123456789abcdef",
    "number": null,
    "url": null,
    "status": "planned",
    "reason": null
  }]
}
```

A branch's status is one of `planned`, `created`, `updated`, `rebased`,
`unchanged`, `merged`, `deleted`, `skipped`, `stale`, `protected`, `tainted`
and `error`. `stale` means the default branch changed or moved after the
Count read it, so nothing was written; the server runs the repository again.
`tainted` means someone else took the branch: it carries commits that are not
his, or its tip was replaced (see [tainted
branches](/guide/pull-requests/#tainted-branches)). `protected` means he left
it alone for another reason, such as another account's pull request open on
it. A pull request's status is one of `planned`, `created`, `updated`,
`unchanged`, `closed`, `merged`, `skipped`, `stale`, `protected`, `tainted`
and `error`; `stale` means a publish race (the PR changed under the run, or
its head did not show the published commit), so a rerun retries it, and
`tainted` marks the PR of a tainted branch, including an obsolete PR left
open because its branch is tainted. A dry run never reports a write
(`created`, `updated`, `rebased`, `closed`, `merged` or `deleted`) and has no
`commit`. A published branch has its `commit` and `verified: true`.

`skipped`, `stale`, `protected`, `tainted` and `error` always carry a
`reason`. A `protected` or `error` action makes its repository an `error`, and
the CLI exits with 1. A `tainted` action does not.

The `actions` object's own `schemaVersion` is 4. Version 4 added the `tainted`
branch and pull request status; version 3 added `stale` pull request actions,
and version 2 gave branches and pull requests their own statuses.

`blobSha` is the Git blob SHA of the new file, and `diff` is a unified diff
against the base commit.
