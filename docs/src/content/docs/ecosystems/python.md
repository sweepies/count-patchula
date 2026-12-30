---
title: "Python"
description: "Find Python dependencies in pyproject.toml, choose an index and diagnose uv, Poetry and pylock.toml updates."
---

The `pyproject` manager edits the version specifier in `pyproject.toml`. It reads the installed resolution from `uv.lock` or `poetry.lock`. A separate `.python-version` pins CPython.

| Where you declare a dependency | What the Count reads |
|---|---|
| `[project]` | PEP 621 dependencies and optional dependencies |
| `[dependency-groups]` | PEP 735 groups |
| `[tool.uv]` | Development, constraint and override dependencies |
| `[tool.poetry]` | Dependencies and groups |

Package names follow PEP 503 normalization. URL requirements, unversioned names and Poetry Git or path dependencies are skipped.

## Try a change

For a project with a pinned dependency such as `requests==2.32.3`, run
`patchula lookup` in the checkout. Find `requests` in the report, then preview
the manifest diff with `patchula apply --dry-run --manager pyproject`.
A live PR run also regenerates [supported lockfiles](/guide/lockfiles/).
To give Python releases two days to settle, add this [rule](/guide/rules/) to `patchula.pkl`.

```pkl
rules {
  new Rule {
    select { managers { "pyproject" } }
    apply { waitHours = 48 }
  }
}
```

## Registry selection {#registry}

| Lockfile | Index evidence |
|---|---|
| `uv.lock` | Package index at the nearest workspace root that includes the project, or the project's own lock outside a workspace |
| `poetry.lock` | Package source, with PyPI as the implicit default |
| `pylock.toml` | Package `index` |

Conflicting lock entries are ambiguous. If the project sets an index but
the package is missing from the lock, commit an updated lock. With no index
settings, unrecorded packages default to PyPI. Git, URL, path and workspace
dependencies are skipped. A stale lock can still point to PyPI. During
regeneration uv resolves against the project's actual settings.
[Poetry locks](/troubleshooting/lockfiles/#what-is-refused) cannot be regenerated.

Check `uv.toml`, `[tool.uv]` (including pip settings), `[tool.uv.sources]`,
URL overrides, Poetry sources and dependency pins. Index settings include
`index`, `index-url`, `extra-index-url`, `find-links`, `no-index` and
`torch-backend`. Unknown keys, malformed files, unsupported workspace globs
and unreadable settings can block even locked packages.

A private index named only in PDM, Rye, Pixi, Hatch, `pip.conf`, environment
variables, Dockerfiles or CI workflows is invisible to the Count. Configure
it for uv or commit `uv.lock` to avoid lookups on PyPI. Private indexes use
PEP 691 JSON or PEP 503 HTML. HTML has no upload times for release-age
checks.

## Regenerating uv.lock {#uv-lock}

**uv** runs with `--no-build`, `UV_NO_BUILD=1` and an explicit interpreter
version. Workspace members can still require a build for dynamic metadata.
The Count checks every workspace `pyproject.toml` and refuses dynamic
fields, including a dynamic version, and members outside the workspace.
Source distributions and path dependencies that require a build also fail.

## Exporting pylock.toml {#lockfile}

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

## Why an update was skipped

- **Poetry** can build packages and load plugins while locking. The Count skips updates that would require changing `poetry.lock`.
- **Pipenv** projects with `Pipfile.lock` are held. See [lockfile failures](/troubleshooting/lockfiles/).
- **PDM, Rye, Pixi and Hatch** settings are ignored. An update leaves `pdm.lock` unchanged.

### pip requirements files

The Count reports each requirements file as skipped. pip can take its index from the file, an included file or the environment. Guessing the index could select someone else's package with the same name.

To switch to uv, run `uv init --bare` and then `uv add -r requirements.txt`. See [how this differs from Renovate](/renovate/departures/#pip-requirements).
