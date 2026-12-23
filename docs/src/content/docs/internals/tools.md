---
title: "Running lockfile tools"
description: "How the Count selects, isolates and caches tools for lockfile regeneration."
---

Start with the [command and version](/guide/lockfiles/) for the lockfile. For a failed update, see [lockfile failures](/troubleshooting/lockfiles/).

## The tool store

Persist `PATCHULA_TOOLS_DIR` or the default `tools/` under the cache
directory. Every tool runs through the mise on `PATH`, which the server
image ships at the Count's pinned version.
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
APM runs in a tree of its own, since it reads and writes the project's
harness folders, which no other tool should see; see
[APM](/ecosystems/apm/#lockfile).
A job that creates a missing lockfile runs in the same trees. Its checkout also
holds the repository's `.gitignore` files, and Git says whether they ignore the
lockfile before the tool runs. When such a job fails, the tree goes back to
what it was and the other jobs of the plan still publish.
Checkout operations take turns, and each fetches the files the clone lacks
together. Each fetch leaves a pack in the clone; Git merges them during a
fetch that leaves more than 50. Regeneration runs in parallel up to one
branch per CPU core, capped at four.

Each process receives an explicit environment with isolated home and
package-manager paths. Parent tokens, cloud credentials, Git helpers and
personal tool settings stay out. Git receives a temporary credential
header for checkout. See [registry credentials](/guide/private-registries/#private-registries-in-lockfile-tools)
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

See [uv's build restrictions](/ecosystems/python/#uv-lock) and [Bundler's generated Gemfile](/ecosystems/ruby/#lockfile).

### Process lifetime and output

Each tool leads a process group. On exit, timeout or cancellation the
runner kills remaining members. A helper that deliberately leaves the
group with `setsid` can outlive it. On failure the runner retains up to
4 KiB from each output stream. See the
[tool-specific safeguards](/internals/threat-model/#how-each-tool-keeps-to-it).

## Tool caches

Lockfile tools keep the package data they download in `tool-caches/` under
the cache directory, split into partitions so a run never shares a cache
with something it should not reach. A run chooses its partition like this:

- **`public`:** shared by every installation and the CLI. A run may use
  it only when the extraction decided every file it can read is
  public-only: every registry, index or fetch source its manifests,
  settings and lockfiles name is the ecosystem's well-known public
  registry, a well-known public forge, or a local source that fetches
  nothing. Anything uncertain, unreadable or undecided fails closed, and
  so does a run with no such file to decide on.
- **`installation-<hash>`:** one partition per installation
  (`installation-<sha256 of the GitHub credentials scope>`, or
  `installation-local` for the CLI), for every run that is not provably
  public-only and holds no operator credentials: a private or unreadable
  `.npmrc`, a Gemfury-style index URL, or a lockfile `resolved` URL on a
  non-public host. Two installations that happen to name the same private
  registry never share a partition.
- **`private-<hash>`:** for runs given operator credentials, named by a
  hash of the credentials' scopes.

There is no read-only lower layer: a run never reads a partition it did
not choose, since a public package of the same name could then satisfy it
without the private feed, and a partition warms after its first run.
Credential files still live only in the run's own directory and are
deleted when it finishes.

Go needs no file verdicts: in `public` it runs with
`GOPROXY=https://proxy.golang.org` (no `direct`, which could fetch
anonymously from a host only the server's network reaches), so what it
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
URL's. The rest of mise's cache (version listings and release metadata,
which mise keys by tool name and not by every option that steers them)
stays in the run. The store is `public` when every tool the run locks fetches
from the source its name picks: a core tool, an `aqua:` package, a `github:`
repository, or a shorthand whose every backend in mise's registry is one of
those, with no option but the ones that change only how mise installs it
(`os`, `depends`, `postinstall`, `lazy`, `lazy_bins`, and Rust's toolchain
options). A URL or a checksum in the committed `mise.lock` does not count:
mise resolves an entry it has to complete from the tool's own source. Any
other tool (an `http:` URL, an `api_url`, an npm or PyPI package) puts the
run in its installation's partition.

Partitions keep each repository's private packages apart. No lockfile tool
runs repository or package code, so what a run can reach is what its tool
fetches: a run reads only the partition it chose, and a package it caches
there is never served to a run that could not have fetched it.

A partition a run uses is held shared, so eviction never removes one in use,
and tools whose caches are not documented for concurrent use (aube, Bun,
Yarn, Composer, Bundler, Helm and mise) run one at a time in it.
Partitions unused for 14 days are pruned, and `lockfiles.cacheGiB` (default
20, minimum 1) caps their size: the least recently used private partitions
go first, `public` last.
