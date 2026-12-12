---
title: "Ruby"
description: "Update Gemfile requirements and Ruby pins and see which Gemfiles Bundler can lock."
---

`bundler` reads `gem "name", "requirement"` lines and the `ruby` directive,
resolving from `Gemfile.lock`, plus `.ruby-version`. Gems from git, a path or
a forge (`git:`, `path:`, `github:` and the like, or a `GIT` or `PATH`
section of the lock) are listed as skipped; where each gem comes from is in
[package registries](#registry). Gems with two
requirement strings are skipped too, and so are gems with no requirement at all: any version satisfies them, so only
[lockfile maintenance](/guide/lockfile-maintenance/) moves them.

## Registry selection {#registry}

For a literal Gemfile the Count checks the gem’s `source:`, enclosing
`source` block and single global source in that order. A source recorded in
`Gemfile.lock` must agree. For conditional Ruby, multiple global sources,
multiline declarations or constructs such as `eval_gemfile`, commit a lock
with an unambiguous `remote:`.

Mirrors and settings such as `BUNDLE_GEMFILE` in `.bundle/config` can
redirect the whole project and block lookups. Git, path and GitHub gems
are skipped. A private server must supply Bundler’s `info/<gem>` compact
index. [Regenerating the lock](/internals/tools/#uv-and-bundler-run-no-repository-or-package-code)
has stricter requirements.

## Regenerating Gemfile.lock {#lockfile}

**Bundler** receives a generated Gemfile in a temporary directory beside
a copy of `Gemfile.lock`. Only the lock returns. The generated file contains
literal `source`, `gem`, `group`, `platforms` and `ruby` entries. Bundler
uses `BUNDLE_VERSION=system` with no project `.bundle/config` or Git transport.

Remove unsupported Gemfile constructs such as `gemspec`, Git or path gems,
`git_source`, `plugin`, `eval_gemfile` and `install_if` before retrying.
`GIT`, `PATH` and `PLUGIN SOURCE` lock sections also prevent regeneration.
