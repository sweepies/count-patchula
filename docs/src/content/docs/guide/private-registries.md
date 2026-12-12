---
title: "Private registries"
description: "Configure operator credentials, project registry settings, mirrors and authentication for lockfile tools."
---

First [check which registry the project selects](/guide/sources/#package-registries). Then configure access in the operator’s settings. If lookup works and regeneration fails, check [access for lockfile tools](#private-registries-in-lockfile-tools).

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
[ecosystem rules](/guide/sources/#package-registries). Lockfile tools receive
credentials only for entries with `tools = true`. See
[private registries in lockfile tools](#private-registries-in-lockfile-tools)
for the exposure and scope of each tool.

## Shared rules for project settings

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

## Mirrors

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

## Private registries in lockfile tools

Lockfile tools get a registry entry’s
credentials only when the entry sets `tools = true`; APM, Nix and the Gradle
wrapper read no private registries and get none, and neither does `mise
lock`, which relocks every tool from the source its name picks. In the server,
`allowedInstallations` decides which installations' tools are given them,
and the CLI gives them to every repository it runs on. Any repository given
an entry's credentials can fetch through them by naming that registry, so
these settings decide which repositories may read it.

Each tool gets the credentials in the form it reads, only for its own run:

| Tool | Form | Credentials | Matched by |
| --- | --- | --- | --- |
| aube (npm, pnpm and Yarn Classic locks), npm, Bun | `//host/path/:_authToken` or `:_auth` in its user configuration | bearer, basic | prefix |
| Yarn (Berry locks) | `npmRegistries` in its user configuration | bearer, basic | the registry URL, exactly |
| Cargo | `CARGO_REGISTRIES_<NAME>_INDEX` and `_TOKEN` | bearer, basic | the sparse index URL of each registry `.cargo/config.toml` or `.cargo/config` names |
| Helm | `repositories.yaml` for an https chart repository, the registry `config.json` for an OCI registry (`auth`, or `registrytoken` for a bearer token) | basic; bearer for OCI | host and port; Docker Hub (`docker.io`, `registry-1.docker.io`) by Docker's own key, as Helm looks it up |
| Pkl | an `Authorization` header under `http.headers` in the settings module the run passes | bearer, basic | prefix, as the glob `<prefix>/**` |
| Bundler | `BUNDLE_<HOST>` | basic | host |
| Composer | `COMPOSER_AUTH` | bearer, basic | host |
| Go | `~/.netrc`, with the host in `GOPRIVATE` | basic | host |
| uv | `~/.netrc` | basic | host |
| Terraform | `TF_TOKEN_<host>` | bearer | host |

Files are written with owner-only permissions and removed when the tool
finishes. Cargo sends the token as the `Authorization` header, so it gets the
header a lookup sends: `Bearer <token>` or `Basic <base64>`. Cargo runs
outside the repository and reads none of its configuration; it gets each
registry that the `.cargo/config.toml` and `.cargo/config` files at or above
the project define under a `tools` entry, by name, index and token, and
the directory's committed [publish-age
cooldown](/guide/lookup-policy/#cargos-cooldown) — or the job's `waitHours`
when that is longer — by environment, so crates a resolve newly locks wait
as long as the ones an update names. A configuration that is a symlink to a
file inside the repository is read from that file, as extraction reads
it; one whose link leaves the repository or ends anywhere else, that sits
in a linked `.cargo` folder, or that is not text fails the directory's
Cargo jobs with the reason, rather than running Cargo without its
registries. Cargo resolves a lockfile in one
pass, so the job's one wait covers everything that resolve newly locks —
the crate the update names and transitive crates alike. A semver-crossing
update runs `cargo update --workspace`, and when the age check leaves a
release it needs out of reach the failure reads as Cargo's ordinary
refusal, "did not resolve … to requested version", not its publish-age
line. Naming the age explicitly on every
invocation also means a `.cargo/config.toml` above the runner's own
directories cannot impose one the repository never committed. A
`security.apply` fix that lands inside the window is the one job that runs
`resolver.incompatible-publish-age = "allow"`. Rust older than 1.100
ignores the variables: the cooldown still binds the direct targets lookup
picks, but the run warns that transitive crates in that directory do not
wait. A name defined more than one way, or that the tool would fold onto another
name, gets nothing, and so does a URL not written in its normal form (lowercase host, no
user, escapes or backslashes). Go fetches the modules under a credentialed
host from the host itself, never through the public module proxy or checksum
database.

Bundler, Composer, Go, uv and Terraform send credentials to every URL
on the host, so they only get an entry whose prefix is a bare host, with no
path or port, and that is the only entry on its host, for any installation.
Helm sends them to every URL on the repository's host and port, and to no
other port, so it gets an entry whose prefix is a bare host, with its port
when it names one (`https://harbor.example:5000`), and that is the only
entry on that host and port. An entry with a port reaches only a repository
written with that exact host and port (`oci://harbor.example:5000/charts`);
an entry without one reaches only a repository on https's own port, written
without a port or with `:443`. Helm gets an https repository's credentials
over https only. Pkl adds a header to every request whose URL its glob
matches, so it gets no entry whose prefix holds a character its glob does
not match literally (`* ? [ ] { } \`, and `@ + ! ( )`, which it reads as
extglob syntax), and none
that encloses another entry, for any installation: the Count's own requests
under the inner entry take its credentials or none, while Pkl would send the
outer one's. A
credential a tool cannot take is left out without a warning, and the tool
then fails on the registry: a bearer entry for Bundler, Go or
uv, a basic one for Terraform, a `.netrc` user or password with whitespace,
quotes, a backslash or `#`, a Cargo
registry name outside ASCII letters, digits, `-` and `_`,
a Bundler or Terraform host with `_`, a Bundler host without a
dot, a Bundler user or password with characters other than letters, digits
and `-._~!$&'()*,;=` (and `:` in a password),
and a Cargo registry whose index is not `sparse+`. Composer puts basic credentials in the URL of the Git
commands it runs for a VCS repository on that host, where other processes on
the host can see them. No other entry may sit under a `tools` entry's prefix,
because npm, aube and Bun would send the broader entry's credentials there,
and the prefix cannot hold `=` or `;`, which `.npmrc` keys cannot. Lockfile
tools read the registries the repository names, never a
[mirror](#mirrors).

When a tool fails while it holds credentials, the failure shows none of its
output, which may quote what the private registry answered, only how it
failed: a timeout or its exit status. The repository's
own registry, proxy and TLS settings apply as each tool reads them. npm,
aube and Bun match credentials by host and path whatever the scheme, and
Bundler, Composer and uv by host whatever the scheme or port: a
repository that names the host over plain HTTP or on another port, or turns
TLS checks off, or a registry that serves plain-HTTP download URLs, sends the
credential unencrypted or to another service on the host.
