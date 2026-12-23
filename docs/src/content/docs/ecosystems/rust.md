---
title: "Rust"
description: "Update Cargo dependencies and Rust toolchains, configure sparse registries and check changes to Cargo.lock."
---

Cargo reads workspace, development, build and target tables and renamed
crates, and resolves from the nearest `Cargo.lock`. A member's
`workspace = true` refers to the nearest workspace root's
`[workspace.dependencies]` entry and
[moves with it](/guide/managers/#declarations-kept-at-a-root). `rust-toolchain(.toml)` pins Rust.

A `path` or `git` dependency is not looked up on crates.io. When it also names
a `version` (the form a workspace crate uses to be publishable), it is skipped
with a reason; the Count does not keep that version in step with the crate it
points at. Without a `version` it is ignored.

## Registry selection {#registry}

Crates default to crates.io. Git and path dependencies are skipped.
For an alternate registry, give `registry-index` directly or define
`[registries.<name>]` in `.cargo/config.toml` or `.cargo/config` in the
manifest directory or an ancestor. A sibling's definition doesn't apply.
Use a `sparse+https://` index and commit the matching `Cargo.lock`.
Regeneration also needs an [operator entry](/guide/private-registries/) with
`tools = true` because Cargo runs outside the repository.

Check these causes of failed lookups.

- The registry definition is missing, conflicting, replaced or points to
  a Git index.
- A workspace config replaces crates.io. The lock still names crates.io
  after replacement, so the Count cannot infer the new source. A vendored
  `directory` source is supported.
- The config includes other files or cannot be read. Symlinks resolving to
  a file inside the repository work.
- A `[patch]` or `[replace]` in the manifest, an ancestor manifest or
  applicable configuration can substitute a crate from another registry.

## Changes to Cargo.lock {#lockfile}

A Cargo update across a semver-incompatible boundary, such as `0.22` to `0.23`
or `1.x` to `2.x`, adds a second entry beside the old one, because other crates
may still require it. The Count runs `cargo update --workspace` for it, which
locks what the edited manifests need and moves no other package, then pins the
entry to the target with `--precise` if Cargo locked a newer release.

An update to a crate with no committed `Cargo.lock` changes only its manifest,
without running Cargo. Unless the repository ignores `Cargo.lock`, as many
libraries do, a separate PR
[offers to add one](/guide/lockfile-maintenance/#missing-lockfiles).

See also [Cargo's cooldown](/guide/lookup-policy/#cargos-cooldown) and [lockfile-only packages](/guide/lockfiles/#lockfile-only-packages).
