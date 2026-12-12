---
title: "Go"
description: "Update module requirements, the language version and the Go toolchain, and diagnose workspace replacements."
---

In `go.mod` the `go` manager updates direct and indirect `require` entries, the minimum language version (`go`, kind `go-directive`) and the `toolchain` directive. See [how the Count selects Go to regenerate `go.sum`](/guide/lockfiles/#which-tool-version).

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
