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
| `mise` | tool name, as written in `mise.toml` | `mise ls-remote --json`, run by the Count's pinned mise ([mise lookups](#mise-lookups)) |
| `maven` | `group:artifact` | `maven-metadata.xml` on Maven Central, Google Maven or the Gradle plugin portal; each candidate's POM `Last-Modified`, read once per version, dates it |
| `nuget` | package ID | the nuget.org flat container and the registration pages that may hold a candidate, for dates and unlisted and deprecated flags; any other v3 feed's, from its service index |
| `rubygems` | gem name | the RubyGems versions API; any other gem source's compact index (`info/<gem>`) |
| `packagist` | `vendor/name` | Packagist's p2 metadata; any other Composer repository's `metadata-url`, or the packages its `packages.json` lists and includes |
| `nix` | the flake input's root URL, such as `https://github.com/NixOS/nixpkgs` | `nix flake prefetch` on the reference it was written with, run by the Count's pinned nix ([Nix](/guide/managers/#nix)) |
| `pkl` | the package URI without `package://` and the version, such as `pkg.pkl-lang.org/pkl-pantry/pkl.toml` | the GitHub releases of the repository that publishes it, only those tagged as this package; each repository is read once per run. A package on any other host, or a URI that pins a checksum, keeps only the newer releases whose metadata the host serves, each with that metadata's checksum ([Pkl](/guide/managers/#pkl)) |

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

## mise lookups

The Count runs `mise ls-remote --json --prerelease <tool>` using his
[pinned mise](/guide/lockfiles/#the-tool-store). The bundled registry
snapshot maps short names to backends. The running binary supplies versions,
release dates and links when the backend knows them.

Use a short name like `jq` or a backend such as `aqua`, `github`, `gitlab`,
`forgejo`, `packslip`, `npm`, `pypi`, `cargo`, `go`, `gem`, `dotnet`, `conda`,
`spm` or `core`. Packslip accepts `owner/repo`, `github.com/owner/repo`,
a nested tool path or a publisher’s domain. For declaration syntax and
lockfiles, see [Updating mise tools](/guide/mise/).

- **Options.** A tool’s table options or bracketed options travel with the
  lookup, including `api_url` and `version_list_url`. Each declaration has
  its own options. An array uses the first version’s options for listing.
- **Release policy.** [Prerelease rules](/guide/lookup-policy/) apply to
  versions marked as prereleases even when the version looks stable.
  Versions without dates, including some `go:` releases, have no age wait.
  The Count skips versions he cannot order and reports unclassifiable pins.
- **Node LTS.** A separate `mise ls-remote node lts` supplies the LTS line.
  If it fails or returns nothing, only LTS users see the problem.
- **Release notes.** When the listing lacks a release URL, the Count can
  find the upstream repository through npm, PyPI or crates.io. Without
  a repository there are no notes.
- **Caching.** Listings last an hour per tool, options, mirror and access
  scope. Public data can be shared. A private repository’s own releases
  and uncertain sources such as tools with options stay repository-scoped.
  A manual retry or failed lookup triggers a fresh request.

The [mise runner](/internals/mise/) uses a clean environment, safe mode and
no plugin backends. It installs nothing during lookup. Tool options can
change where requests go, including requests carrying the GitHub token.
With App credentials the Count uses a read-only token for the requesting
repository. With a personal token, mise receives that token. Review
[credential handling](/internals/mise/#check-arguments-and-credentials)
before enabling custom endpoints.

### Package backends and the project's settings

A lookup runs without the project’s configuration. If that configuration
could send an install to another registry, index or proxy, the Count
refuses the affected lookup. Otherwise he could propose a public package
with the same name. Maintenance leaves that tool’s lock entry in place.

| Backend | Settings and variables to check |
|---|---|
| `pypi`, `pipx` | Python backend settings such as `pypi.registry_url`, `PIP_*`, `UV_*`, `PIPX_*` |
| `cargo` | `cargo.registry_name`, `CARGO_*` including alternate registry indexes |
| `gem` | `GEM_*`, `GEMRC`. The installer runs outside Bundler. |
| `dotnet` | `NUGET_*`, `DOTNET_*` and non-default NuGet feeds in, above or below the tool directory |
| `go` | `GO*`, including `GOPROXY`. `[settings.go]` also affects core Go. |
| `spm` | `GIT_*` |
| Core Python and Ruby | Build definitions and roots (`PYTHON_BUILD_DEFINITIONS`, `PYTHON_BUILD_ROOT` and the Ruby equivalents) |
| Core Rust | `RUSTUP_*` and `CARGO_HOME` |
| `npm` | Registry variables, scoped registries and npm settings other than `package_manager` |

These checks include aliases and short names such as `aws-cdk` that resolve
to a package backend. The backend’s own `[settings]` table and variables
that select its user configuration directory can also affect lookup.
An unknown backend can read any variable, so any `[env]` entry can block it.

**npm installers.** Embedded aube can see registry variables when mise
exports them to a task or activated shell. Check `NPM_CONFIG_REGISTRY`,
`npm_config_registry` and scoped keys such as `"npm_config_@scope:registry"`
even if npm is a fallback. External npm, pnpm, Bun and `aube_cli` installers
also see `NPM_CONFIG_*`, `PNPM_CONFIG_*`, `AUBE_*`, `YARN_*`, `COREPACK_*`,
`BUN_*` and user config locations (`HOME`, `USERPROFILE`, `APPDATA`,
`XDG_CONFIG_HOME`). Choosing an installer alone doesn’t redirect a tool.

**Project files.** In mise 2026.12.0 these installers generally run globally
or in the tool’s own directory. The project’s `.npmrc`, `.yarnrc.yml`,
`bunfig.toml`, `pip.conf`, `uv.toml`, `pyproject.toml` and `.cargo/config.toml`
therefore don’t redirect mise tools. NuGet feeds are the exception above.
The same files can still affect dependencies handled by other managers.

**If all tools fail**, check for unreadable configurations, unsupported
tables (`[plugins]`, `[tool_alias]`, `[secrets]`), `MISE_*` variables,
`_.file`, `_.source` or settings such as `override_config_filenames`,
`disable_backends` and `use_versions_host`. Hooks, skills, task settings,
lockfile settings and supported [includes and templates](/guide/mise/#include-tools-or-tasks)
can coexist with updates. A fragment’s environment applies wherever it is
included.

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

## Registries and limits

Docker Hub, GHCR and GitLab registries use anonymous registry tokens, cached
until shortly before they expire. A token comes from the registry's own origin,
except Docker Hub's from `auth.docker.io/token`, and a GitLab registry's
(`registry.gitlab.com`, or `registry.<instance>` when self-hosted) from its
GitLab instance's `/jwt/auth`, including a self-hosted registry on a port of
the instance (`gitlab.example.com:5050`). A token service on another host
under the registry's registrable domain (its eTLD+1 by the Public Suffix
List), over HTTPS on port 443, gives anonymous tokens only, and no
credentials ever go to it: `docker.elastic.co` takes its tokens from
`docker-auth.elastic.co`. A token service anywhere else is refused before
any request reaches it, and the lookup fails naming it. That includes a
token service on another port of the registry's host, such as `registry:2`
with cesanta/docker_auth on `:5001`, which therefore does not work. Docker Hub and
GHCR anonymous tokens are fetched before the first read of an image, rather
than after the registry refuses it. Docker Hub lists an image's tags in one
request of up to 50,000, and docker.elastic.co, which takes about as long
for any page, in one of up to 100,000; other registries are read 1,000 tags
a page.

An image or OCI catalog keeps only the tags some versioning scheme could read:
past any leading `v`, `V` or whitespace, the tag starts with a digit. Tags
such as `latest`, `main`, `pr-123` or `commit-<sha>` are dropped as each page
is read, so an image with hundreds of thousands of CI tags costs no more
memory than its releases. No scheme reads them as versions, whatever a custom
extractor sets, and floating tags like `latest` are still pinned and
followed through their manifests. A dependency whose extractor has an
`extract` pattern is the exception: the pattern may turn any tag into a
version (`release-1.2.3` into `1.2.3`), so its lookup keeps every tag.

GHCR lists an image's tags in the order they were first pushed. Pushing a
tag again leaves it where it was, so floating tags like `main` stay near the
start, but a tag deleted and pushed again moves to the end. After the first
full read the Count remembers the last tag listed, the tag listed just
before it, and the version tags read so far. The next lookup asks for the
tags after that earlier tag and checks that the answer starts with the
remembered last tag, which shows neither has moved, then keeps the tags
after it. That is usually a single request where a full read of a large
image is hundreds. It reads every page again when the answer starts with
any other tag or none (either tag deleted, or deleted and pushed again,
whatever its manifest), and when a page repeats a tag already known, which
would mean GHCR no longer lists in that order. An image with a single tag
is read in full each time. There is no periodic full read: a tag deleted before the remembered
one stays in the catalog until the next full read, and a pull request
proposing it fails visibly when its digest is fetched. One sequence goes
unseen: if both remembered tags are deleted and pushed again, the earlier
one first and nothing in between, they end up adjacent at the end again,
and a tag pushed before that is skipped until something else forces a
full read. A lookup with an
`extract` pattern always reads every page.

Authenticated pulls, Docker Hub's included, use a [private
registry](#private-registries) entry. When Docker Hub's pull quota runs out,
manifest reads wait out its window; tag lists and HEAD requests carry on. A
429 shares a cooldown across the host and retries at most three times, honouring `Retry-After`. If the wait is too long,
the last cached response is used and marked stale in the report; a cold miss is
still an error.

Redirects are followed up to five times, HTTPS only, with credentials stripped
when the origin changes.

## Private registries

The operator [settings](/reference/settings/) hold credentials for private
registries, keyed by an https URL prefix. Repository configs never name
credentials: a `patchula.pkl` can point a dependency at any URL, so in the
server it could otherwise read another organisation's registry. As
hygiene, a repository that commits a credential anyway is refused
outright: the repository's report is an error and nothing runs for it.
Move the credential to the operator's `registries` settings;
`${VAR}`-style environment references and `$()` command substitutions
stay allowed, since the secret lives outside the file.

The refusal is hygiene, not a security boundary — only the settings a
tool or a registry lookup reads as a credential are checked, with each
format's parser so escapes cannot hide one: `_authToken`, `_auth` and
`_password` keys in `.npmrc` or `pnpm-workspace.yaml` with literal values;
`npmAuthToken` and `npmAuthIdent` in `.yarnrc.yml`; a registry `token` or
`password` in `bunfig.toml` (`$VAR` references allowed); Composer `config` auth
keys (`http-basic`, `bearer`, `github-oauth`, `gitlab-oauth`,
`gitlab-token`, `bitbucket-oauth`, `forgejo-oauth`/`forgejo-token`,
`gitea-oauth`/`gitea-token`); `Password` and `ClearTextPassword` in a
`nuget.config` `packageSourceCredentials` (`%VAR%` references allowed);
Poetry `http-basic` and `pypi-token` literals in `poetry.toml` or
`pyproject.toml`; a Cargo registry `token` in `.cargo/config*`; and a URL
carrying a user **and** password in a field that names a registry, index
or source URL — `.npmrc` `registry`/`@scope:registry`, `.yarnrc.yml`
`npmRegistryServer`, `bunfig.toml` `install.registry` and `install.scopes`,
pyproject/uv/poetry index and source URLs, Composer
`repositories[].url`, `nuget.config` `packageSources`, pip index URLs,
Gemfile `source` lines, and Cargo registry `index` values.

Everything else is left alone: a database DSN in a test script, a
user-only userinfo like `https://user@bitbucket.org`, `.bundle/config`
`BUNDLE_*` keys (no tool of the Count's reads them), empty values, lockfile
`resolved` URLs and CI workflows — none of those is a credential a tool
reads, so none refuses a repository.

```pkl
amends "PatchulaSettings.pkl"

registries {
  ["https://acme.jfrog.io/artifactory/api/helm/charts"] {
    auth = "bearer"
    secret { env = "ARTIFACTORY_TOKEN" }
  }
  ["https://acme.jfrog.io"] {
    auth = "basic"
    username = "ci-bot"
    secret { file = "/run/secrets/artifactory" }
  }
  ["https://registry-1.docker.io"] {
    auth = "basic"
    username = "acme"
    secret { env = "DOCKERHUB_TOKEN" }
  }
}
```

- A request whose URL is under a prefix, matched by whole path segments on the
  same origin, carries that entry's credentials. The longest prefix wins.
- `bearer` sends the secret as a bearer token. `basic` sends the username and
  the secret to the URLs under the prefix, including a container registry's
  first request. When a registry with an entry answers with a token service
  instead, the Count exchanges credentials there for a pull token: the
  registry's own at a token service on its origin, Docker Hub's
  `auth.docker.io`, or `gitlab.com` for `registry.gitlab.com`, and otherwise
  only a token service's own entry. A self-hosted GitLab registry needs entries
  for both the registry and its GitLab's `/jwt/auth`. A registry without an
  entry only ever gets anonymous tokens. Tokens issued to an account stay in
  memory, and within the entry's prefix.
- A secret comes from an environment variable or a file, never the settings
  file. The server reads secrets again for every batch, so a rotated secret
  applies without a restart; one it cannot read is logged, and requests under
  that prefix carry no credentials, not even a broader entry's. The CLI stops
  with a usage error instead.
- Responses read with credentials are cached under their entry and a one-way
  digest of its credentials, so a read without that entry, or after the secret
  or account changes, never sees them.
- In the server, an entry's `allowedInstallations` limits which installations
  use it. For any other installation, requests under its prefix carry no
  credentials.
- A redirect carries credentials only to a URL an entry covers, and only from
  a request that sent some: a request without credentials never gains any on
  a redirect. A token issued under an entry stays within that entry's prefix.

A registry entry authorises requests to a matching URL. It doesn’t add a
new package source or enable an unsupported registry type. Check the
[ecosystem rules](#package-registries) below. Lockfile tools receive
credentials only for entries with `tools = true`. See
[private registries in lockfile tools](/guide/lockfiles/#private-registries-in-lockfile-tools)
for the exposure and scope of each tool.

### Package registries

Look for `registry` in the [JSON report](/reference/report/). The repository
names the source. The operator supplies any credentials separately.
When the files leave the source ambiguous, the Count reports a failed
lookup to avoid substituting a public package with the same name.

#### npm, Yarn and Bun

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
mise see [package backends](#package-backends-and-the-projects-settings).

Bun accepts registry strings and tables containing `url`, `token`,
`username` or `password`. A general table without `url` selects the public
default. A scoped table needs a URL. Malformed TOML, unknown install keys,
invalid registry shapes and non-string registry values block lookups below
that file. Other sections such as `[test]` and `[run]` don’t affect selection.

#### RubyGems

For a literal Gemfile the Count checks the gem’s `source:`, enclosing
`source` block and single global source in that order. A source recorded in
`Gemfile.lock` must agree. For conditional Ruby, multiple global sources,
multiline declarations or constructs such as `eval_gemfile`, commit a lock
with an unambiguous `remote:`.

Mirrors and settings such as `BUNDLE_GEMFILE` in `.bundle/config` can
redirect the whole project and block lookups. Git, path and GitHub gems
are skipped. A private server must supply Bundler’s `info/<gem>` compact
index. [Regenerating the lock](/guide/lockfiles/#uv-and-bundler-run-no-repository-or-package-code)
has stricter requirements.

#### Composer

1. **Check the lock.** Unless `config.lock` is false, a Packagist
   `notification-url` selects Packagist. A different registry marker limits
   the search to configured repositories.
2. **Search in order.** For an unrecorded package follow `repositories`
   in file order, then Packagist unless disabled or replaced. An entry
   keyed `packagist.org` replaces the final default. A named `false`
   disables a later entry of that name. Respect `only` and `exclude`.
3. **Combine versions.** Stop at the first matching canonical repository
   (the default). With `canonical: false` continue, keeping the earlier
   source’s version when two sources supply it.

Composer 2 repositories supply `packages.json` and either `metadata-url`
or inline packages with recursive `includes`. Availability lists and
patterns limit metadata requests. Missing package metadata means the
search can continue. A missing root or include, cyclic includes, mixed
inline and metadata definitions for the package, and Composer 1 providers
fail the lookup. Includes resolve from the repository URL after removing
a trailing JSON filename, even for names that look like URLs.

Path and inline packages are skipped when identified. A VCS or artifact
repository, unknown type, repository with `options` or unresolved path
can block any package that reaches it. Narrow the repository with `only`
or commit `composer.lock`. Plugins can add sources, so packages missing
from the lock may still be ambiguous. Invalid JSON, malformed repository
lists and unreadable locks block the whole project.

#### NuGet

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

#### Terraform

A host in a provider or module address selects that host’s registry through
`.well-known/terraform.json`. Unqualified addresses, `registry.terraform.io`
and `registry.opentofu.org` use public registries. Terraform treats module
addresses on GitHub and Bitbucket as Git repositories and the Count skips them.

#### Cargo

Crates default to crates.io. Git and path dependencies are skipped.
For an alternate registry, give `registry-index` directly or define
`[registries.<name>]` in `.cargo/config.toml` or `.cargo/config` in the
manifest directory or an ancestor. A sibling’s definition doesn’t apply.
Use a `sparse+https://` index and commit the matching `Cargo.lock`.
Regeneration also needs an [operator entry](#private-registries) with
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

#### Go

Module paths go to `proxy.golang.org`, including private paths. The Count
cannot infer your environment’s `GOPRIVATE` from committed files. Modules
covered by `replace` are skipped.

#### Maven and Gradle

The Count uses Maven Central, Google’s Maven repository for Android groups
and the Gradle Plugin Portal for plugins. Another repository anywhere in
the build can change which artifact wins. Private Maven repositories are
unsupported. One warning identifies the offending file and, when available,
its repository address.

**Maven.** Check repositories, plugin repositories and mirrors in build
POMs, profiles, `*settings.xml` and files referenced through modules,
`relativePath` or `.mvn/maven.config`. Publishing destinations in
`distributionManagement` and [template or test POMs](/guide/managers/#maven-and-gradle)
don’t count.

**Gradle.** Check scripts, included builds, `buildSrc`, `build-logic`,
`build-conventions` and `gradle/plugins`. Test and resource sets, imports,
qualified names and publishing blocks are excluded. Plain `mavenCentral()`,
`google()`, `gradlePluginPortal()` and `jcenter()` calls work. Custom
repositories, `mavenLocal`, `ivy`, `flatDir`, `exclusiveContent` and changes
through `repositories.all` or `repositories.add` block the build even with
content filters. Keep `includeBuild` literal and in settings. Use a plain
path, `file(…)`, `rootProject.file(…)`, `$rootDir` or `$projectDir` for
`apply from`. Unreadable or computed build logic can block discovery.

The Count can’t see extra repositories supplied by plugins, build extensions,
init scripts or CI settings outside the repository.

#### Python

| Lockfile | Index evidence |
|---|---|
| `uv.lock` | Package index at the nearest workspace root that includes the project, or the project’s own lock outside a workspace |
| `poetry.lock` | Package source, with PyPI as the implicit default |
| `pylock.toml` | Package `index` |

Conflicting lock entries are ambiguous. If the project sets an index but
the package is missing from the lock, commit an updated lock. With no index
settings, unrecorded packages default to PyPI. Git, URL, path and workspace
dependencies are skipped. A stale lock can still point to PyPI. During
regeneration uv resolves against the project’s actual settings.
[Poetry locks](/guide/lockfiles/#what-is-refused) cannot be regenerated.

Check `uv.toml`, `[tool.uv]` (including pip settings), `[tool.uv.sources]`,
URL overrides, Poetry sources and dependency pins. Index settings include
`index`, `index-url`, `extra-index-url`, `find-links`, `no-index` and
`torch-backend`. Unknown keys, malformed files, unsupported workspace globs
and unreadable settings can block even locked packages.

A private index named only in PDM, Rye, Pixi, Hatch, `pip.conf`, environment
variables, Dockerfiles or CI workflows is invisible to the Count. Configure
it for uv or commit `uv.lock` to avoid lookups on PyPI. Private indexes use
PEP 691 JSON or PEP 503 HTML. HTML has no upload times for release-age
checks. See [Python support](/guide/managers/#python) for file selection.

#### Custom extractors

For npm, PyPI, Packagist, NuGet, RubyGems and Terraform, set
[`registry`](/guide/configuration/#custom-extractors) to a template such as
`"{registry}"` for an HTTPS registry URL. NuGet expects a v3 service index
and Terraform expects `https://host`. An unmatched or empty capture selects
the public registry. Without the template npm follows `.npmrc`.

#### Shared rules for project settings

`.npmrc`, `.yarnrc.yml` and `bunfig.toml` are read whenever npm, Bun or an
npm extractor is enabled, and every `pyproject.toml`, `uv.toml`, `uv.lock`,
`poetry.lock` and `pylock.toml` whenever pyproject is. `files` and `exclude` do not limit
these. Yarn 1's `.yarnrc` is not read yet: a registry set only there is not
used. Neither is a user-wide `~/.bunfig.toml` or `~/.npmrc`, which is not in
the repository.

npm's, Yarn's and PyPI's public registries (`registry.npmjs.org`,
`registry.yarnpkg.com`, `pypi.org`, over https or plain http) count as none. A value the Count cannot read from,
such as a `${VAR}` npm would take from the environment or a plain-http URL, is
recorded instead: that package's lookup fails, rather than reading the public
package of its name, which may be someone else's. Any user, password, query
or fragment is removed from it first, and a URL that does not parse cleanly
is recorded only as `<unreadable URL>`. A token in the path of a URL, as some
hosted registries issue, looks like any other path and is recorded; keep such
URLs in the operator's registry settings rather than the repository.

A repository naming a registry never brings credentials: requests to it carry
an operator entry's, when one covers its URL, and nothing otherwise. Two
packages with the same name from different registries are separate
dependencies, with separate lookups and branches. A package from its own
registry gets no [advisories](/guide/security/) and no release notes, since
the public package of that name is a different package.

### Mirrors

Where the public registries are out of reach, or should only be read through
a proxy such as an Artifactory remote repository or a Nexus proxy, an entry
can stand in for one with `mirrorOf`:

```pkl
registries {
  ["https://acme.jfrog.io/artifactory/api/npm/npm-remote"] {
    auth = "bearer"
    secret { env = "ARTIFACTORY_TOKEN" }
    mirrorOf = "https://registry.npmjs.org"
  }
  ["https://nexus.acme.dev/repository/go-proxy"] {
    mirrorOf = "https://proxy.golang.org"
  }
}
```

- A request under the `mirrorOf` prefix goes to the entry's prefix instead,
  with the rest of the URL unchanged, and carries the entry's credentials if it
  has `auth`. An entry without `auth` sends none.
- There is no fallback: when the mirror fails, the lookup fails.
- Dependencies keep their public identity, so branches, rules and the
  dashboard do not change when a mirror is added or removed. Responses are
  cached under the mirror's entry.
- The mirror must serve the same paths as the registry it stands in for. A
  mirror that serves only part of an API, such as PyPI's simple index but not
  its JSON API, covers only the prefix it names; the rest is still read from
  the public registry.
- Container registries are not mirrored: their token services belong to the
  registry's own host. Without any entry for Docker Hub, the Count reads
  public Docker Hub manifests and blobs addressed by digest from
  `mirror.gcr.io` first, checking every byte against the digest. An entry
  covering Docker Hub, with or without credentials, or a `mirrorOf` for it
  turns that off, so Google never sees the names of images read under an
  entry.
- Release notes and advisories come from GitHub and OSV.dev, not the registry,
  and are not mirrored.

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
| Maven | The candidate POM’s `Last-Modified` header, through the [mirror](#mirrors) when configured |
| GitHub tags | Matching release date, then annotated tag date |
| GitLab tags | Annotated tag date |
| mise | The date supplied by the backend |

Lightweight tags without release dates, Gitea and Forgejo tags and hosted
runner labels have no age wait. A failed date request or an invalid timestamp
leaves the version unchecked. A positive wait holds it until a later lookup
succeeds.

For release notes see [finding the upstream](/guide/release-notes/#finding-the-upstream).
