---
title: "Pkl"
description: "Match Pkl imports to releases and update PklProject dependencies and checksums."
---

The `pkl` manager reads literal `package://` URIs in `amends`, `extends`,
`import`, `import*` and `import(…)`. It ignores comments, imports embedded
in strings and the repository’s `patchula.pkl`, which requires local imports.

Python pickles and Git LFS pointers can share the `.pkl` extension. The
manager skips binary files, files over 1 MiB and files without `package:`.
Invalid Pkl containing `package:` produces a warning.

## Match a package to its releases

Pkl fetches metadata by version over HTTPS. The Count discovers available
semantic versions through GitHub releases. These URI forms identify the
publishing repository directly.

| Package URI | Repository | Release tags |
|---|---|---|
| `package://github.com/<owner>/<repo>/releases/download/<tag>/<name>@<version>` | `<owner>/<repo>` | spelled like `<tag>` |
| `package://pkg.pkl-lang.org/github.com/<owner>/<repo>/<name>@<version>` | `<owner>/<repo>` | `<name>@<version>` |
| `package://pkg.pkl-lang.org/<project>/<name>@<version>` | `apple/<project>` | `<name>@<version>` |

Each package uses its own tags, so `pkl.toml` and `k8s.contrib` from
`apple/pkl-pantry` have independent release histories.

For a GitHub asset URI the version appears twice. Updating
`package://github.com/jdx/hk/releases/download/v2.9.0/hk@2.9.0` changes
both the tag and the suffix, preserving the `v`. The package key uses
`github.com/jdx/hk/releases/download/v%version%/hk`. The usual
[prerelease rules](/guide/lookup-policy/) apply.

For another host the Count checks the declared version’s `packageZipUrl`.
It must identify a GitHub release asset with the version appearing once
in its tag. The host must serve matching metadata at the new version’s
URL before an update can proceed. Only the suffix after `@` changes.
[Operator credentials](/guide/private-registries/) apply only to
covered URLs.

A `::sha256:` pin requires the new metadata’s SHA-256. The Count skips
invalid checksums (use 64 lowercase hex digits), non-semantic versions,
escaped URIs, text blocks, user information, non-DNS hosts and query
strings. Paths permit letters, digits and `._+@-` in each segment.

For rules use source `pkl`. Select a package by URI without the
`package://` prefix and version, or use its dependency name, for example
`dependencies { "hk" }`.

## PklProject

The manager reads a `PklProject` as text. Declare package URIs as literal
strings in a single `dependencies` block.

```pkl
amends "pkl:Project"

dependencies {
  ["toml"] { uri = "package://pkg.pkl-lang.org/pkl-pantry/pkl.toml@1.0.0" }
  ["k8s"] {
    uri = "package://pkg.pkl-lang.org/pkl-k8s/k8s@1.0.1"
    checksums { sha256 = "75c6d66d…" }
  }
}
```

Pin metadata in a `checksums` block. The Count updates that value with the
URI and requires a checksum for the new version. Other project sections,
including `package` and `evaluatorSettings`, can contain arbitrary Pkl.

A different parent module, computed URI, spread, generator or duplicate
dependency block makes the entire project ambiguous. The Count skips
individual local imports, invalid package URIs, URI fragments, inline
`::sha256:` pins and escaped or multiline strings.

A committed `PklProject.deps.json` is [regenerated with Pkl](#lockfile).

## Pkl packages move with their repository's other dependencies

A tool often ships a Pkl package from the same repository: hk's `hk` mise tool
and its `pkg.pkl-lang.org/github.com/jdx/hk/hk` package, or the
`github.com/apple/pkl-go` Go module and the `pkl.golang` package. When a
repository declares both a Pkl package and another dependency from the same
GitHub repository, their updates share the group named after it, `jdx/hk` or
`apple/pkl-go`, on the branch `patchula/jdx-hk` (`patchula/major-jdx-hk` for
majors).

The GitHub repository is read from the declarations alone, never from a
registry:

| Source | Repository |
|---|---|
| `pkl` | the repository in the table above; a package found through its metadata names none |
| `go` | `github.com/<owner>/<repo>` and paths below it; vanity paths name none |
| `mise` | a tool without options that the Count looks up: an explicit `github:<owner>/<repo>` or `ubi:<owner>/<repo>` backend; another GitHub backend such as `aqua:` naming one repository; a registry shorthand such as `hk` whose backends in mise's registry all name one GitHub repository; or a `go:github.com/<owner>/<repo>/…` tool such as `pkl-gen-go` |
| `github-releases`, `github-tags` | the package, `<owner>/<repo>` |

A package from a registry the repository names counts for no repository.
Packages of one repository without another dependency from it, such as
`pkl.toml` and `k8s.contrib` from `apple/pkl-pantry`, stay apart, and so do
dependencies of one repository without a Pkl package among them.

Any group set for a dependency wins, `defaults.group` included, and `""`
keeps it out:

```pkl
rules {
  new Rule {
    note = "Pkl packages get PRs of their own."
    select { sources { "pkl" } }
    apply { group = "" }
  }
}
```

Majors share one branch, and minors, patches and digests another, so each
branch is decided on its own. A dependency is a member of a branch's group
when it is active, has no group set and can open pull requests (a Copier
template, which is only reported, cannot) for every kind of update on that
branch. The group forms only when Pkl packages and other dependencies are
both members and every member has the same `commitPrefix` for all those
kinds; otherwise each keeps its own branch, so the group never holds a pull
request for conflicting prefixes. So `""` on either side, or on every Pkl
package as above, separates them all. New pins never group. A group of your own named `jdx/hk` shares the branch,
which is how to add something else to it. Security fixes still get a PR of
their own, since `security.apply` sets `group = ""`.

## Regenerating PklProject.deps.json {#lockfile}

`pkl project resolve` evaluates the project it resolves, and a `PklProject`
is a Pkl module the repository wrote, so Pkl never sees the repository's.
The Count reads the project's dependencies without evaluating it (see
[Pkl](#pklproject)), writes a `PklProject` that declares
exactly those, each with its name, URI and `checksums` block, and runs
`pkl project resolve` on it in a scratch directory outside the checkout.
Only `PklProject.deps.json` comes back. The lock Pkl writes depends only on
those names, URIs and checksums, not on how the project is written or what
else it sets, and `pkl project resolve` reads no `evaluatorSettings` of the
project, so the lock is byte for byte the one the repository's own project
gets.

Pkl reads `~/.pkl/settings.pkl` from the home directory its user account
names, whatever `HOME` says, and keeps its package cache there. The run
passes a settings module of the Count's own and `--no-cache`, so neither
your settings nor a cache another run filled is read; resolving reads only
package metadata, never a package's archive.

Pkl locks each package at the newest version of its major version that any
package in the graph asks for. So the new lock may record a newer version
than the update names, which counts as moving it, and raising a version
that the graph already asks past leaves the lock as it was, which is not a
failure. Lockfile maintenance leaves `PklProject.deps.json` alone: Pkl
resolves exact versions from each package's own metadata, which a published
version never changes, so a refresh would move nothing.

A project with a local dependency (`import("…")`) is refused: its lock
records the other project's own package and dependencies, which the Count
does not read. So is a project that another project's committed
`PklProject.deps.json` records as a local dependency: that lock would go
stale beside the new one, and Pkl refuses to evaluate a project whose lock
is older than what its dependencies declare.
