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
| `pypi` | normalised name | the PyPI JSON API, falling back to the PEP 691 simple API |
| `docker` | image | registry v2 tags and manifests on Docker Hub, GHCR and other registries |
| `oci` | `registry/chart` | OCI registry tags for Helm charts |
| `helm` | `https://repo\|chart` | the repository's `index.yaml` |
| `terraform` | `namespace/provider` or `namespace/module/system` | the public Terraform registry, or the registry on the host a source address names, found through its `.well-known/terraform.json` |
| `github-releases`, `github-tags` | `owner/repo` | GitHub, through mise-versions when it can |
| `github-runners` | runner family | a catalog of GitHub-hosted runner labels |
| `forge-tags` | `host/path` | GitLab and Gitea/Forgejo tags, for pre-commit hooks and GitLab CI includes and components |
| `mise` | tool name, as written in `mise.toml` | `mise ls-remote --json`, run by the Count's pinned mise ([mise lookups](/guide/mise/#mise-lookups)) |
| `maven` | `group:artifact` | `maven-metadata.xml` on Maven Central, Google Maven or the Gradle plugin portal; each candidate's POM `Last-Modified`, read once per version, dates it |
| `nuget` | package ID | the nuget.org flat container and the registration pages that may hold a candidate, for dates and unlisted and deprecated flags; any other v3 feed's, from its service index |
| `rubygems` | gem name | the RubyGems versions API; any other gem source's compact index (`info/<gem>`) |
| `packagist` | `vendor/name` | Packagist's p2 metadata; any other Composer repository's `metadata-url`, or the packages its `packages.json` lists and includes |
| `nix` | the flake input's root URL, such as `https://github.com/NixOS/nixpkgs` | `nix flake prefetch` on the reference it was written with, run by the Count's pinned nix ([Nix](/ecosystems/nix/)) |
| `pkl` | the package URI without `package://` and the version, such as `pkg.pkl-lang.org/pkl-pantry/pkl.toml` | the GitHub releases of the repository that publishes it, only those tagged as this package; each repository is read once per run. A package on any other host, or a URI that pins a checksum, keeps only the newer releases whose metadata the host serves, each with that metadata's checksum ([Pkl](/ecosystems/pkl/)) |

## Package registries

Look for `registry` in the [JSON report](/reference/report/). The repository
names the source. The operator supplies any credentials separately.
When the files leave the source ambiguous, the Count reports a failed
lookup to avoid substituting a public package with the same name.

<a id="npm-yarn-and-bun" href="/ecosystems/javascript/#registry">JavaScript and TypeScript</a> · <a id="rubygems" href="/ecosystems/ruby/#registry">Ruby</a> · <a id="composer" href="/ecosystems/php/#registry">PHP</a> · <a id="nuget" href="/ecosystems/dotnet/#registry">.NET and NuGet</a> · <a id="terraform" href="/ecosystems/terraform/#registry">Terraform</a> · <a id="cargo" href="/ecosystems/rust/#registry">Rust</a> · <a id="go" href="/ecosystems/go/#registry">Go</a> · <a id="maven-and-gradle" href="/ecosystems/java/#registry">Maven and Gradle</a> · <a id="python" href="/ecosystems/python/#registry">Python</a>

<a id="private-registries" href="/guide/private-registries/">Private registries</a> · <a id="shared-rules-for-project-settings" href="/guide/private-registries/#shared-rules-for-project-settings">Shared project settings</a> · <a id="mirrors" href="/guide/private-registries/#mirrors">Mirrors</a> · <a id="custom-extractors" href="/guide/extractors/#registry">Custom extractors</a> · <a id="registries-and-limits" href="/ecosystems/containers/#registries-and-limits">Container registry limits</a>

## Fetching less

When a cached response has a validator, the Count can revalidate it with a
conditional request. Registry responses can also stay fresh for their declared
`max-age`. Go proxy
lists, OCI tag pages and OCI referrers lists get a one-hour local freshness
floor, even when they carry an ETag or Last-Modified
(`http.goFreshnessSecs` and `http.registryFreshnessSecs` in the
[settings](/reference/settings/); `0` restores upstream behaviour), because those endpoints would otherwise be read on every run.
OSV advisory listings get the same: `http.advisoryFreshnessSecs` (one hour by
default) keeps a version's listed advisories local, so only stale or missing
queries are posted. A new advisory for a version already in use can go unseen
until the listing expires; `0` asks OSV on every run.

GitHub histories are read in pieces:

- A cold release history is fetched through batched GraphQL queries, sixteen
  sources at a time.
- A warm one starts with a conditional REST read of the newest releases. Only
  the fields that matter (tag, date, draft, prerelease) feed the fingerprint,
  so a download counter changing does not trigger a refetch.
- When the head did change, history is read newest first and merged into the
  cache until a known release turns up.
- Tags use one conditional read of the matching refs, then hydrate only new or
  moved annotated tags, for their tagger date and commit. A lightweight tag's
  ref already names its commit and it has no tagger date, so it is never
  hydrated.

A history-head check cannot see a release deleted or edited behind an
unchanged head. Webhook invalidation or periodic reconciliation covers that.

<a id="mise-lookups" href="/guide/mise/#mise-lookups">mise lookups</a> · <a id="package-backends-and-the-projects-settings" href="/guide/mise/#package-backends-and-the-projects-settings">Package backends</a>

## mise-versions host

By default (`useVersionsHost = true`), public GitHub repositories that appear in
mise's registry are read from the public
[mise-versions](https://mise-versions.jdx.dev) mirror instead of the GitHub API:
`releases.json` and `tags.json`, validated by ETag. A `pkl` package's
repository is read the same way. The mirror dates a tag only
by its release, so when a `github-tags` lookup finds a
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
| Maven | The candidate POM’s `Last-Modified` header, through the [mirror](/guide/private-registries/#mirrors) when configured |
| GitHub tags | Matching release date, then annotated tag date |
| GitLab tags | Annotated tag date |
| mise | The date supplied by the backend |

Lightweight tags without release dates, Gitea and Forgejo tags and hosted
runner labels have no age wait. A failed date request or an invalid timestamp
leaves the version unchecked. A positive wait holds it until a later lookup
succeeds.

For release notes see [finding the upstream](/guide/release-notes/#finding-the-upstream).
