---
title: ".NET and NuGet"
description: "Update centrally managed packages, tools and SDKs and check NuGet source mappings."
---

`nuget` reads `PackageReference`, `PackageVersion` and `GlobalPackageReference`
items, local tools and the SDK in `global.json` (feature-band releases only).
`$(Property)` and floating `*` versions are skipped. Under central package
management a `PackageReference` with no version refers to the nearest
`Directory.Packages.props` entry, matched without regard to case, and
[moves with it](/guide/managers/#declarations-kept-at-a-root); one that file does not list
declares nothing. Each package is looked up in every package source
`nuget.config` gives a restore, or the ones `packageSourceMapping` maps it to;
see [package registries](#registry). A `packages.lock.json`
is not regenerated, because `dotnet restore` evaluates MSBuild code from the
repository and its packages: an update to a project with one is skipped with
that reason (see [what is refused](/troubleshooting/lockfiles/#what-is-refused)).

## Registry selection {#registry}

`packages.lock.json` doesn’t identify a feed. The Count merges
`nuget.config` files from root to project, starting with nuget.org.
Nearer keys override earlier ones. A leading `<clear />` resets a section
and `disabledPackageSources` disables named feeds.

- With `packageSourceMapping` in one file, use the exact package ID or
  longest matching prefix. Unmapped packages and mappings spread across
  configs fail.
- Combine versions from enabled matching feeds. The first copy of a
  duplicate version wins. A missing package adds nothing, but an
  unreachable feed fails the lookup.
- Use a v3 service index (`protocolVersion="3"` or a `.json` URL). The
  Count reads its flat container and available registrations. Local
  folders and v2 feeds are unsupported.
- For `dotnet-tools.json` check descendant configs. For shared MSBuild
  files check all possible importing directories. The sources must agree.

Check the spelling (`nuget.config`, `NuGet.config` or `NuGet.Config`),
duplicate or non-ASCII keys, surrounding spaces, misplaced clears,
`remove`, unsupported sections and patterns other than an ID or a single
trailing `*`. Unreadable files or MSBuild overrides to restore sources,
config files, fallback folders, root config or solution directories also
block affected lookups.
