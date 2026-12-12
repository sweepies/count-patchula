---
title: "JavaScript and TypeScript"
description: "Find the dependency or shared catalog to edit and see how npm, pnpm, Yarn, Bun and aube locks are updated."
---

The `npm` manager handles `package.json` when both `npm` and `bun` are on.
It reads dependencies, development, peer and optional packages, npm aliases,
nested overrides, resolutions and `packageManager`. Registry lookups need a
version, range or dist-tag. Local protocols, paths, Git references, tarballs
and repository shorthands stay untouched.

## Where to edit a catalog version

A `catalog:` reference [moves with its root entry](/guide/managers/#declarations-kept-at-a-root).
Edit the package in the owning `catalog` or named `catalogs` table.

| Tool | Catalog location |
|---|---|
| pnpm | `pnpm-workspace.yaml` in the outermost workspace whose `packages` include the member |
| Bun | `package.json` in the outermost workspace whose `workspaces` include the member |
| Yarn 4 | `.yarnrc.yml` at or above the project root. The nearest definition wins. |

Yarn follows nested workspaces. In pnpm and Bun a member’s own workspace
list cannot extend its parent’s coverage. A member-local catalog, an
unreadable catalog or competing tools defining the same reference can
leave it unlinked.

For Node, use a version in `.nvmrc` or `.node-version`. Aliases such as
`lts/*` are skipped. Check [registry selection](#registry)
for scoped packages. For Bun, switch from binary `bun.lockb` to text
`bun.lock` to allow lockfile updates.

## Registry selection {#registry}

For each manifest, the nearest setting wins. A scoped registry takes
precedence over a general one. In the same directory, read this table
from highest to lowest priority.

| File | General registry | Scoped registry |
|---|---|---|
| `bunfig.toml` | `[install] registry` | `[install.scopes]` |
| `.yarnrc.yml` | `npmRegistryServer` | `npmScopes` |
| `.npmrc` | `registry=` | `@scope:registry=` |

A file without a registry leaves inherited settings in effect. The rules
apply to lockfile-only packages and both JavaScript managers. Corepack’s
`packageManager` pin stays on the public registry. For tools installed by
mise see [package backends](/guide/mise/#package-backends-and-the-projects-settings).

Bun accepts registry strings and tables containing `url`, `token`,
`username` or `password`. A general table without `url` selects the public
default. A scoped table needs a URL. Malformed TOML, unknown install keys,
invalid registry shapes and non-string registry values block lookups below
that file. Other sections such as `[test]` and `[run]` don’t affect selection.

## Why aube for npm, pnpm and Yarn Classic

The Count uses [aube](https://aube.sh) for faster lockfile updates.
The trade-offs depend on the format.

| Format | What to expect |
|---|---|
| npm | The lock works with `npm ci`. A later `npm install` may adjust hoisting or funding metadata. Set `lockfiles.npmEngine = "npm"` for native npm. Trees with local `file:` dependencies [stay with aube](https://github.com/aubepkg/aube/issues/1796). |
| pnpm | Large graphs can contain an extra copy of a package pnpm would deduplicate. |
| Yarn Classic | Unchanged locks [keep their bytes](https://github.com/aubepkg/aube/issues/1885). Some new `resolved` URLs omit the optional `#sha1` suffix. |
| Yarn Berry | Yarn regenerates its own lock because it [rejects aube’s output](https://github.com/aubepkg/aube/issues/1794). The version comes from `packageManager`, then a Yarn 2+ mise pin, then the [runner default](/guide/lockfiles/#which-tool-version). |
| Bun | Bun regenerates `bun.lock`. |

For the command used with each lock format, see [tools by lockfile](/guide/lockfiles/#tools-by-lockfile). If only a nested package is vulnerable, check [lockfile-only packages](/guide/lockfiles/#lockfile-only-packages).
