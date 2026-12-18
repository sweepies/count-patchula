---
title: "Go"
description: "Update module requirements, the language version and the Go toolchain, and diagnose workspace replacements."
---

In `go.mod` the `go` manager updates direct and indirect `require` entries, the minimum language version (`go`, kind `go-directive`) and the `toolchain` directive. See [how the Count selects Go to regenerate `go.sum`](/guide/lockfiles/#which-tool-version).

## go.sum {#gosum}

After `go get` moves a module, the Count runs `go mod tidy`. `go get` adds
the new version's checksums but keeps the old version's, so without tidy a
repository whose CI runs `go mod tidy -diff` would fail. Lockfile maintenance
runs tidy alone. Tidy can also change `go.mod` beyond the update when the
module was not tidy before: it adds missing requirements, drops unused ones
and corrects `// indirect` comments.

Tidy loads every package of the module, tests included. It fails when one
imports a package that is not committed, such as generated code a build step
writes. It also drops a requirement no package imports, which would undo an
update to it. In either case the Count keeps what `go get` wrote, runs
`go mod download` instead and the run warns that `go.sum` is not tidied: it
may keep checksums of the replaced versions.

## Replaced and local modules

The Count skips a requirement if the workspace supplies the module or a `replace` directive names it. A version bump could otherwise bypass a version-specific replacement. He checks the module’s `go.mod`, the nearest `go.work` in the same directory or an ancestor, and the modules the workspace uses. An unreadable workspace, member or replacement fails lookups for the affected module.

## Pseudo-versions

A pseudo-version records the commit it names, in
all three of Go's forms (`v0.0.0-20240101120000-abcdef123456`,
`v1.2.4-0.20240101120000-abcdef123456` and
`v1.0.0-rc.1.0.20240101120000-abcdef123456`).

## Registry selection {#registry}

Module paths go to `proxy.golang.org`, including private paths. The Count
cannot infer your environment’s `GOPRIVATE` from committed files. Modules
covered by `replace` are skipped.

The Count proposes only versions the proxy can serve under the requested
path. A listed version whose `.info` the proxy cannot return, or whose
`go.mod` declares a different module path (a module that moved, such as
`github.com/armon/go-metrics` to `github.com/hashicorp/go-metrics`), is not
offered: `go get` would refuse it under the old path.
