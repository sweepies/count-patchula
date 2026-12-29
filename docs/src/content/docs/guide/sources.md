---
title: "Sources"
description: "Where Count Patchula looks up versions: npm, crates.io, the Go proxy, PyPI, container registries, Helm, Terraform, Maven and more."
---
A source is where versions come from. Each dependency has one, chosen by its
manager, and rules can select by it.

| Source | Package identity | Where versions come from |
|---|---|---|
| `npm` | package name | the npm registry, full metadata for publication times, dist-tags and deprecations |
| `crates` | crate name | the crates.io sparse index, or the sparse index of the alternate registry a dependency names, with publication times; yanked releases are skipped |
| `go` | module path | the Go module proxy (`@v/list`, and `.info` once for each version whose date policy reads and that it has not dated yet) |
| `pypi` | normalized name | the PyPI JSON API, falling back to the PEP 691 simple API |
| `docker` | image | registry v2 tags and manifests on Docker Hub, GHCR and other registries |
| `oci` | `registry/chart` | OCI registry tags for Helm charts |
| `helm` | `https://repo\|chart` | the repository's `index.yaml` |
| `terraform` | `namespace/provider` or `namespace/module/system` | the public Terraform registry, or the registry on the host a source address names, found through its `.well-known/terraform.json` |
| `github-releases`, `github-tags` | `owner/repo` | GitHub, through mise-versions when it can |
| `github-runners` | runner family | a catalog of GitHub-hosted runner labels |
| `forge-tags` | `host/path` | GitLab and Gitea/Forgejo tags, for pre-commit hooks and GitLab CI includes and components |
| `mise` | tool name, as written in `mise.toml` | `mise ls-remote --json`, run by the mise on `PATH` ([mise lookups](/guide/mise/#mise-lookups)) |
| `maven` | `group:artifact` | `maven-metadata.xml` on Maven Central, Google Maven or the Gradle plugin portal; each candidate's POM `Last-Modified`, read once per version, dates it |
| `nuget` | package ID | the nuget.org flat container and the registration pages that may hold a candidate, for dates and unlisted and deprecated flags; any other v3 feed's, from its service index |
| `rubygems` | gem name | the RubyGems versions API; any other gem source's compact index (`info/<gem>`) |
| `packagist` | `vendor/name` | Packagist's p2 metadata; any other Composer repository's `metadata-url`, or the packages its `packages.json` lists and includes |
| `nix` | the flake input's root URL, such as `https://github.com/NixOS/nixpkgs` | GitHub's commits for `github:`, NixOS's channel server for its channels, otherwise `nix flake prefetch` on the reference it was written with, run by the Count's pinned nix ([Nix](/ecosystems/nix/)) |
| `pkl` | the package URI without `package://` and the version, such as `pkg.pkl-lang.org/pkl-pantry/pkl.toml` | the GitHub releases of the repository that publishes it, only those tagged as this package; each repository is read once per run. A package on any other host, or a URI that pins a checksum, keeps only the newer releases whose metadata the host serves, each with that metadata's checksum ([Pkl](/ecosystems/pkl/)) |

## Package registries

Look for `registry` in the [JSON report](/reference/report/). The repository
names the source. The operator supplies any credentials separately.
When the files leave the source ambiguous, the Count reports a failed
lookup to avoid substituting a public package with the same name.

[JavaScript and TypeScript](/ecosystems/javascript/#registry) · [Ruby](/ecosystems/ruby/#registry) · [PHP](/ecosystems/php/#registry) · [.NET and NuGet](/ecosystems/dotnet/#registry) · [Terraform](/ecosystems/terraform/#registry) · [Rust](/ecosystems/rust/#registry) · [Go](/ecosystems/go/#registry) · [Maven and Gradle](/ecosystems/java/#registry) · [Python](/ecosystems/python/#registry)

[Private registries](/guide/private-registries/) · [Shared project settings](/guide/private-registries/#shared-rules-for-project-settings) · [Mirrors](/guide/private-registries/#mirrors) · [Custom extractors](/guide/extractors/#registry) · [Container registry limits](/ecosystems/containers/#registries-and-limits)

## Fetching less

When a cached response has a validator, the Count can revalidate it with a
conditional request. Registry responses can also stay fresh for their declared
`max-age`. Go proxy
lists, OCI tag pages and OCI referrers lists get a one-hour local freshness
floor, even when they carry an ETag or Last-Modified
(`http.goFreshnessSecs` and `http.registryFreshnessSecs` in the
[settings](/reference/settings/); `0` restores upstream behavior), because those endpoints would otherwise be read on every run.

`http.advisoryFreshnessSecs` controls how long the Count reuses OSV listings
and the [image publishers' GitHub advisories](/guide/security/#container-image-releases).
The default is one hour. A new advisory can go unseen until the listing
expires. Set the value to `0` to query each source on every run that needs it.

GitHub histories are read in pieces:

- A cold release history is fetched through batched GraphQL queries, sixteen
  sources at a time.
- A warm one starts with a conditional REST read of the newest releases. Only
  the fields that matter (tag, date, draft, prerelease) feed the fingerprint,
  so a download counter changing does not trigger a refetch.
- When the head did change, history is read newest first and merged into the
  cache until a known release turns up.
- Tags use one conditional read of the matching refs beside one GraphQL read of
  the newest releases, batched over repositories, then hydrate only new or
  moved annotated tags, for their tagger date and commit. A lightweight tag's
  ref already names its commit and it has no tagger date, so it is never
  hydrated. The releases of the tags a lookup considers are read by tag in the
  same queries, not from the release history.

A history-head check cannot see a release deleted or edited behind an
unchanged head. Webhook invalidation or periodic reconciliation covers that.

[mise lookups](/guide/mise/#mise-lookups) · [Package backends](/guide/mise/#package-backends-and-the-projects-settings)

## mise-versions host

By default (`useVersionsHost = true`), public GitHub repositories that appear in
mise's registry are read from the public
[mise-versions](https://mise-versions.jdx.dev) mirror instead of the GitHub API:
`releases.json` and `tags.json`, validated by ETag. A `pkl` package's
repository is read the same way. The mirror dates a tag only
by its release, and a release marked as a prerelease dates no tag, so when a
`github-tags` lookup finds a
[candidate](#dates-and-release-age) tag without one, which may be an
annotated tag with a tagger date, that repository's tags are read from GitHub
instead. An undated tag that is no candidate, such as a floating `v3` below
the `v4` a workflow uses, keeps the mirror's answer and is left unchecked.
Repositories outside the
registry, including private ones, go straight to GitHub. If the mirror fails
with a transport error, 429 or 5xx, the Count falls back to GitHub; a 403, 404 or
empty list does not, and a truncated list is reported as an incomplete lookup.
mise tools do not use this path: mise reads the mirror itself, and
`useVersionsHost = false` turns that off too (`MISE_USE_VERSIONS_HOST=0`). Set
it to read everything upstream.

## Dates and release age

The [release-age wait](/guide/lookup-policy/#the-release-age-wait) uses
publication dates. Where dates require separate requests, the Count
combines candidates across declarations and caches each answer. This
includes patch releases on older lines. A floating value, extracted
version or runtime range can make the entire listing relevant.

| Source | Date evidence |
|---|---|
| npm, crates.io, PyPI, RubyGems, Packagist | Registry metadata. Private gem indexes need a push date and Composer repositories need `time`. |
| Go | Proxy `.info` for versions [policy needs](/internals/engine/#release-dates-and-policy). Versions the proxy cannot serve drop out. |
| NuGet | Registration pages containing potential upgrades |
| Maven | The candidate POM's `Last-Modified` header, through the [mirror](/guide/private-registries/#mirrors) when configured |
| GitHub tags | Matching release date, then annotated tag date |
| GitLab tags | Annotated tag date |
| mise | The date supplied by the backend |

Docker and OCI tags, Terraform versions, Gitea and Forgejo tags, hosted
runner labels and lightweight tags without release dates have
[no age wait](/guide/lookup-policy/#releases-without-a-date). A failed date request or an invalid timestamp
leaves the version unchecked. A positive wait holds it until a later lookup
succeeds.

For release notes see [finding the upstream](/guide/release-notes/#finding-the-upstream).
