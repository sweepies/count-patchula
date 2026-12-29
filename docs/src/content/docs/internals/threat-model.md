---
title: "Threat model"
description: "Who the Count trusts, what a repository may cause, and which guards follow from that."
---
Read this before changing credentials, lookups, caches shared between
repositories, or anything that runs a tool. Every guard in those areas should
follow from the rules below. A guard that doesn't follow from them is noise,
and it breaks legitimate setups.

## Who is trusted

- **The operator** runs the Count and writes its settings: the operator
  settings file, flags and environment. The operator is fully trusted.
- **Every repository** the Count reads is treated the same way. Its writers
  may be hostile toward the Count and toward other repositories. There is no
  setting that trusts a repository.

Someone who can change what the Count reads in a repository (its
configuration, manifests or lockfiles on the branch he reads) already has
write access to that repository. Nothing the Count does can take that access
away, and nothing needs to protect the repository from its own writers.

## What a repository may cause

It may:

- point the Count at any host, registry or package its configuration names.
  The Count follows repository-declared sources, such as a registry, a mise
  `api_url` or tool options. He never falls back to a public package of the
  same name when the declared source fails (dependency confusion), nor when
  it is one he does not read, such as the registry, index or proxy a mise
  configuration's `[env]` or `[settings]` sends a tool to: that tool's lookup
  fails, and `mise lock` never relocks it.
- receive a credential whose reach is no wider than that repository's own,
  such as a token minted for that repository. Sending that credential to a
  host of its choosing gains the writer nothing.

It may not:

- run code on the Count's machine. Code the repository chose includes the
  code of every package it depends on, directly or through other packages:
  the repository picks the packages, and may pick the registry they come
  from. That covers plugin backends (asdf, vfox), lifecycle scripts, hooks,
  build logic such as PEP 517 backends, gemspecs and MSBuild targets, the
  preparation of git dependencies, credential helpers and anything else that
  executes something the repository or a package chose. Resolving a lock
  reads package metadata; it never executes anything fetched. The Count runs
  as one user, with his credentials, his cache and, under an App, the private
  key, so code running there reaches all of them. A sandbox would not make
  that code acceptable; the rule is that it never runs.
- obtain a credential wider than its own reach: the installation token, the
  App key, another repository's token, an operator registry credential meant
  for other repositories, or the machine's own credentials. Cloud
  instance-metadata endpoints (link-local addresses such as `169.254.169.254`)
  hand those out, so a repository-chosen fetch target may not be one.
- see data that only another repository's credentials could fetch. Results
  shared between repositories, such as listings and catalogs, are shared only
  when they came from public data or from a credential the reader may hold.

## Consequences

- **Follow, don't refuse.** If the Count can reproduce what a repository
  declares, he does it. He refuses only what would run code chosen by the
  repository or its packages, or what he cannot reproduce faithfully.
- **Scope credentials, don't strip them.** Give each lookup the narrowest
  credential its repository is entitled to. Don't withhold that credential
  because a repository-chosen host could see it.
- **Registry credentials stay with their registry.** A container
  registry's 401 names the token service to ask, and the repository picks
  the registry, so the token service is the repository's choice too. A
  registry's operator credentials go only to a token service on the
  registry's own origin, or to Docker Hub's `auth.docker.io` and
  gitlab.com's `/jwt/auth` for their own registries; a self-hosted GitLab
  instance's `/jwt/auth` gets only the credentials of an operator entry of
  its own. Any other HTTPS token service on port 443 whose host shares the
  registry's registrable domain (its eTLD+1 by the Public Suffix List, as
  `docker-auth.elastic.co` does `docker.elastic.co`'s) is asked for an
  anonymous token only, with no credentials at all, even from an operator
  entry of its own: whoever runs the registry's domain runs that host, and
  an anonymous request carries nothing. Every other token service is
  refused before any request reaches it, and the lookup fails naming it.
- **Never run code a repository chose.** Plugin backends, lifecycle scripts,
  hooks, build backends and the like stay off for every repository. When a
  lock cannot be regenerated without running such code, the update that
  needs it is skipped, and lockfile maintenance with it, with a reason that
  stands on the dashboard and in the report until the repository changes. No
  pull request is opened or updated with a stale lock instead.
- **Keep shared results honest.** A shared cache key includes everything that
  changes the answer: the options, the source, and the reach of the
  credential that fetched it.
- **An event wakes only a reader.** A registry's publish event runs the
  repositories whose last complete run read the package, in any
  installation, and makes them read it live. It hands them nothing: each
  reads with its own credentials. A repository that names a package it
  could not read is not run, so the timing of a private package's releases
  reaches no one who could not already see them.
- **Argument hygiene is separate from trust.** Rejecting values that a tool
  would read as flags, selectors or extra arguments is about parsing
  correctly, and applies to every repository.

## How each tool keeps to it

Every lockfile tool runs with an allowlisted environment, its own HOME and no
inherited configuration, and the Count's own checkout runs apart from it.
On top of that, each tool keeps the rule like this:

- **mise** (lookups, `mise lock` and the Count's own tool installs): plugin
  backends are disabled, and every tool name and option a repository chose
  passes the lookup's checks before mise starts. Lookups run in mise's safe
  mode, so a template in a tool's options runs nothing. `mise lock` reads only
  what the Count wrote, in a directory of its own in the system's temporary
  directory, apart from the run's checkout and driver. The
  [temporary project](/internals/mise/#build-a-temporary-project) keeps
  selected `[tools]`, `monorepo_root`, `[monorepo]`'s `config_roots` and
  `lockfile`, and `[task_config]`'s `includes`. Tasks retain their tools
  and `extends` names, and templates retain their tools. File tasks keep
  the relevant headers without a body. Local configurations, `.miserc.toml`
  and `.tool-versions` stay out of the copy.
  A configuration's top-level `include` is never written, and neither is a
  file one names: safe mode reads no `include`, so the Count writes the
  `[tools]` of each local file it follows into the configuration that
  includes it, as mise would merge them, and a configuration with an include
  he does not follow (a remote source, a URL, a template, a path outside the
  repository, a file he cannot read or that mise would refuse) declares no
  tool. The copy also holds
  the committed lockfile's entries for the updated tools alone, with its
  metadata, package pins and native packages, which mise carries through when
  it locks named tools, and without its `tool-stubs`, an entry that a partial
  version or `latest` leaves to the lockfile naming the target in place of the
  old version and its downloads; and those tools'
  sidecar directories, which may hold mise's own `package.json`, `aube-lock.yaml`, `pyproject.toml` and
  `uv.lock` and nothing else. Every other entry stays out of mise's reach and
  is grafted back as committed. Only the updated tools are declared, each
  rebuilt from what its TOML decodes to, so mise reads exactly the strings the
  Count checked: none holds a template, a key included, and none is a `path:`
  version or `path` selector, and each tool argument is admitted. Every
  include and `config_roots` path resolves component by component through the
  tree entries the Count knows, never through a symlink, inside the repository
  from each directory mise may resolve it from (the configured directory, a
  `conf.d` folder's own folder and the configuration's folder) and stays out
  of mise's sidecar directory: no template, URL, remote source, absolute or
  `~` path, brace alternative, `..` above the repository or after a glob. A
  path that does not meet those rules names nothing or fails the affected
  lookup rather than being approximated, and the failure names the entry
  with any login, password, query or fragment removed, since a remote task
  or configuration include may carry a credential. A committed entry
  handed to mise must record a backend its name picks, with no options in
  brackets, and no URL with a login, which mise would download as recorded to
  check a weak checksum where it trusts the lockfile, which safe mode keeps it
  from doing. A setting that changes what mise locks reaches it as a variable
  the Count checked, taken from the configurations mise loads for that
  lockfile: `lockfile_platforms` as platform names mise validates, and
  `idiomatic_version_file_enable_tools` as tools from the Count's own list,
  whose version files hold one version and nothing else. mise reads no
  configuration above the copy (`MISE_CEILING_PATHS`), and its global and
  system configuration are empty files. The copy is the boundary. Safe mode
  (`MISE_SAFE=1`) is defense in depth on top of it, always: no run trusts the
  copy. The copy holds no `[env]` and no settings, so mise resolves each tool
  from the source its name picks, and gets no operator credentials; a tool
  whose lookup failed because the project's configuration may move it is left
  out of the run, and an update that would relock it fails. Afterwards
  every file the Count wrote must be unchanged, no symlink or file outside the
  updated tools' sidecars may appear (another lockfile mise wrote is
  discarded), and in the lockfile only the updated entries change, each
  recording requests the copy makes and a backend its name picks, never a
  plugin backend. For an `npm:` or `pipx:` tool, `mise lock` resolves the new
  version's dependency graph from a project mise writes itself, with scripts
  off (embedded aube with `ignore_scripts`, `uv lock --no-build --no-config`).
  The updated tools' committed sidecar graphs are parsed and checked against
  their digests, never resolved from, and only pointers below mise's sidecar
  directory are followed. Of mise's cache only its download store is shared
  between runs, since mise keys it by URL or checksum; the version listings it
  keys by tool name alone stay in the run.
- **npm** (`lockfiles.npmEngine = "npm"`, and every move of a package only `package-lock.json` records): `--ignore-scripts`. npm prepares a git dependency by packing it, which runs
  its scripts whatever `--ignore-scripts` says, before pacote 22, and the
  pinned npm ships an older pacote. So the update is refused when any
  `package.json` in the tree, its `overrides`, or the lock names a source
  outside the allowlist of registry versions, local paths and plain tarballs
  (git URLs, forge shorthands such as `github:` or `owner/repo`, forge archive
  URLs). The run has no Git transport (`GIT_ALLOW_PROTOCOL` names none), so a
  git dependency of a registry package fails to fetch, and a guard the Count
  loads into every Node process of the run stops pacote's preparation process
  before it starts, for a GitHub dependency pinned to a commit, which arrives
  over HTTPS. A regenerated lock that records a git source is thrown away and
  the update refused. A lockfile-only move gives npm one run with a
  temporary root `overrides` entry, `<package>@<current>` to the target,
  checked and written by the Count before npm starts: an npm package name
  and two exact versions, never a range, alias, URL or other source taken
  from the lock or an advisory. The refusal above judges the manifests
  before that entry exists, the manifest is put back after the run whether
  it fails or not, and the run that follows sees the manifest as planned, so
  nothing the override did survives unless every dependent's range allows
  it. No name or version from the lock reaches npm's command line.
  A direct dependency that moves inside its range gets the same two runs from
  whichever Node tool keeps the lock, its own declaration rewritten to the
  exact version for the first. The refusal judges the files again before the
  second.
- **Yarn Berry**: the Count's pinned release, every `.yarnrc.yml` up to the
  repository root replaced for the run by a copy without `yarnPath`,
  `plugins` or `networkSettings`, and `enableScripts` off. Yarn packs git and
  GitHub dependencies whatever `enableScripts` says, and runs `exec:`
  generators, so the same refusal covers manifests, `resolutions`, catalogs,
  `packageExtensions`, `yarn.lock` and `exec:`. The run has no Git transport,
  and the GitHub hosts Yarn's GitHub fetcher downloads from are closed in the
  run's user configuration. A regenerated lock that records a git source is
  thrown away.
- **aube** (pnpm, npm and Yarn Classic locks) and **Bun**:
  `--ignore-scripts`. Neither runs a git dependency's scripts, directly or
  through a registry package; the canary tests run both with Git reachable to
  prove it. Bun sees each `bunfig.toml` replaced by a copy holding only its
  registry URLs, so a security scanner it names, a package Bun would
  install and run, never loads.
- **uv**: `uv lock --no-build` with `UV_NO_BUILD=1` and the interpreter
  named by version (`UV_PYTHON`), so every dependency comes as a wheel or
  not at all; one only an sdist provides, or a path dependency with
  non-static metadata, ends in uv's "building is disabled" answer, which is
  a refusal. `--no-build` does not stop uv building the workspace's own
  packages, which it does whenever their metadata is dynamic (a dynamic
  version alone included), so before uv runs the Count refuses the update
  when any `pyproject.toml` of the workspace (the project's own, and every
  one below a uv workspace root above it) declares `dynamic` metadata, or a
  workspace `members` or `exclude` glob leaves the workspace root.
- **Poetry**: `poetry.lock` is not regenerated at all. Poetry builds a
  package to read metadata that is not static (a dependency with only a
  source distribution, a path, URL or VCS dependency with dynamic metadata)
  and loads plugins while it locks. It has no setting that stops every
  build, so every update or lockfile maintenance the lock would follow is
  refused before any tool runs, even uv for a `uv.lock` beside it. uv locks without building, so a project that wants its Python lock
  kept current can move to `uv.lock`.
- **`pylock.toml`**: regenerated only when uv wrote it, by repeating the
  `uv export` its header records with `--no-build` and only options that
  choose what the export includes, so it runs under uv's guards above. One
  pip wrote is refused: pip records neither its inputs nor its options, and
  `pip lock` runs a project's build backend to lock it.
- **pipenv**: `Pipfile.lock` is not regenerated at all. `pipenv lock` builds
  path, editable and VCS dependencies, the project itself included, to read
  their metadata, and nothing in pipenv stops it (`PIP_ONLY_BINARY` covers
  only index packages), so every update a `Pipfile.lock` would follow is
  held.
- **Bundler**: a Gemfile is Ruby, so Bundler never reads the repository's.
  The Count renders a Gemfile from his own parsed model and runs Bundler on
  it, beside a copy of `Gemfile.lock`, in a scratch directory outside the
  checkout, with `BUNDLE_VERSION=system` (never a Bundler the lock names,
  which it would download and run), `BUNDLE_APP_CONFIG` pointed away from
  any repository `.bundle/config`, and no Git transport; only
  `Gemfile.lock` comes back.
  `gemspec`, `path:`, `git:`, `github:` and other forge keys, `git_source`,
  `plugin`, `eval_gemfile`, `install_if`, any line the Count does not read,
  and a lock with `GIT`, `PATH` or `PLUGIN SOURCE` sections are refused.
- **Pkl**: a `PklProject` is Pkl, and `pkl project resolve` evaluates it,
  so Pkl never reads the repository's. The Count reads the dependencies
  from the project's tokens, only as string literals in `dependencies`
  entries of a module that amends `pkl:Project` itself, renders a project
  declaring exactly those, and runs Pkl on it in a scratch directory
  outside the checkout; only `PklProject.deps.json` comes back. A project
  whose dependencies need evaluating, a local dependency, and a project
  another project's lock records as a local dependency are refused. Pkl
  reads `~/.pkl/settings.pkl` from the account's home whatever `HOME`
  says, so the run passes a settings module of the Count's own, which
  carries the operator's headers, and `--no-cache`. Resolving reads
  package metadata, over HTTPS only, and runs nothing it fetches.
- **dotnet**: `packages.lock.json` is not regenerated at all. `dotnet
  restore` evaluates MSBuild projects, props and targets from the repository
  and from every package it restores, so every update that would move one is
  refused.
- **Composer**: `--no-scripts --no-plugins --no-install`.
- **Cargo**, **Go**, **Terraform** and **gh-actions-lock** resolve
  from metadata and checksums and run nothing they fetch. **APM**
  (`apm install`) copies package content into the project's harness
  folders but runs none of it: hooks, MCP servers and plugins are written,
  never started, and `APM_NO_SCRIPTS=1` keeps lifecycle scripts off. It runs
  in a tree of its own holding only the project's files, its
  dot-directories, the `.gitignore` files above it, compiled `AGENTS.md`,
  `CLAUDE.md` and `GEMINI.md` files below it, and its local packages, so no
  other tool of the run sees what it checks out. Every path on the machine
  that `apm.yml` or `apm.lock.yaml` has APM read (a local package, a `git`
  source, a `replace` target or a marketplace source) must lie inside the
  checkout, lexically and through no symlink or submodule, or the update is
  refused before APM starts: APM would otherwise copy files from anywhere
  on the server into the pull request. Of what APM
  changes, only text files in the project's own directory or its
  dot-directories come back, never one another manager reads, and new
  files only where the repository's `.gitignore` files do not ignore them. **Helm**
  (`helm dependency update`) downloads chart archives and repository
  indexes and renders nothing: a chart's templates and hooks run only at
  install. It runs with an empty plugin directory, so no downloader plugin
  handles a repository, and only the chart's lock comes back: `Chart.lock`,
  or `requirements.lock` for an `apiVersion: v1` chart. A `file://`
  dependency must name a chart directory inside the checkout, lexically and
  through no symlink, or the update is refused: Helm would otherwise read
  a chart from anywhere on the server and record it in the lock. The
  dependencies checked are every one Helm may read: `Chart.yaml`'s and the
  deprecated `requirements.yaml`'s, which Helm decodes over them for any
  chart, with field names matched in any case as Helm's decoder matches
  them. Either file must be one the Count reads exactly as Helm does, or the
  update is refused: no parse error, one document, no duplicate or merge
  key, anchor, alias or tag, and ASCII field keys. A parse that fails or
  differs never counts as "no dependencies". A chart that holds the lock
  Helm does not write for it beside the one it does is refused, since Helm
  reads either to decide whether its new lock is written. As a backstop, every `file://` repository the lock Helm wrote
  records is checked the same way, and a lock recording one outside the
  checkout is discarded. The backstop only keeps an outside read out of a
  commit, since Helm has read the chart by then; the check before the run
  is what prevents the read. **nix** locks
  inputs without evaluating the flake's outputs, with `max-jobs = 0` and the
  flake's `nixConfig` ignored. The Gradle wrapper is checked against Gradle's
  published checksum, not run.
- **flux** (generated Flux bundles): fluxcd's own release binary, installed
  through mise's `aqua` backend at the release the bundle's header or its
  update names. The repository picks only which official release runs, as a
  tool pin does. `flux install --export` prints the manifests built into
  that release and reads nothing from the repository. The release must be an
  exact `vX.Y.Z`, and each component one of Flux's own, before the CLI starts.

Each refusal and Git guard has a canary test that runs the real tool over a
dependency whose scripts, backend or gemspec write a marker file, reached
directly and through a registry package, and checks that the marker never
appears.

## Branch ownership

The Count rewrites and deletes only branches that are provably his.
A branch is his when every commit on it since the base its tip records is
authored by the run's identity, committed by it or GitHub, signed and
verified, and carries his trailers. A human's commit, an unsigned one, or
history GitHub cannot compare leaves the branch alone.

[Fixups](/guide/pull-requests/#fixup-commits) on top are looked through: a
commit whose `Patchula-Fixup` trailer names the branch gives itself up to be
replaced. Its author and signature are not checked. Whoever can push it could
already overwrite the branch, and the trailer covers no other commit: the one
below the fixups still has to be proven his.

- **Before a rewrite** he proves the branch his in one of two ways, and
  either way the ref moves only through `updateRefs` leased on the tip he
  decided about (`beforeOid`), so a push after that read, by anyone, makes
  GitHub refuse the update. He then reads the branch again: a new head that
  is not provably his leaves the branch tainted, and one still his ends
  the run stale.
- **A branch its merged PR left behind** may hold other people's commits. He
  rewrites it only when a PR of his own from it merged into the default branch
  with exactly the head he read and no PR is open on it, so every commit he
  replaces was merged. A push after the merge changes the head, and the lease
  covers one made during the run.
- **Taking a branch back** is the one rewrite that can discard unmerged work.
  It needs the box in the tainted callout ticked, which anyone who can edit
  the PR description can do: the repository's own writers, whom this model
  trusts. The tick names the exact head he found tainted, and the rewrite is
  leased on that head, so it discards only the commits the person who
  ticked could see; anything pushed after the tick stays. The PR is read
  again right before the ref update, so the box must still be ticked for
  that head when the branch moves.
  - **Full check:** read the branch ref, its tip commit, the compare from
    the recorded base to the tip, and the tree when the plan may already be
    on it.
  - **Write receipt:** skip those reads when the run's inventory decoded
    every ref and finds the branch at exactly the commit and tree a write
    receipt recorded, the receipt names the run's identity, and the tip's
    trailers name the plan's identity. A receipt is stored only for a commit
    he wrote himself in that run (GitHub returned it signed and verified)
    or proved his with the full check. A commit ID is a hash over the
    commit's whole history, so a tip with that ID has exactly the history
    the proof covered, and the lease refuses any push after the inventory
    read: together they prove what the reads would. The receipt also
    records the tip's tree at the plan's paths, so deciding whether the
    plan is already on the branch needs no tree read. A receipt that cannot
    decide, a missing one, another identity's, a different tip, an
    incomplete inventory, or a branch whose pull requests or labels the
    inventory could not fully read takes the full check.
- A branch decided unchanged is not written, so nothing is leased; the
  pull request's fresh read before its edit and auto-merge's pin to the
  head commit still apply.
- **Before a deletion**, cleanup proves the branch his with the compare
  and signature checks and leases each deletion on the head it read.

A write receipt lives in the cache, so it is trusted as the cache is (see
[planting](#planting)): whoever can write the cache file can plant one
naming a commit that is not his and make him rewrite that branch.

## Cache scopes

Results the Count keeps from GitHub (Git objects, HTTP validators, catalogs,
listings, hints) are keyed by a credential scope that names the credential's
reach, never its secret:

- an App installation by the App and the installation;
- an installation token (`ghs_`: an Action's App token or `GITHUB_TOKEN`) by
  the API root, its App's bot user and the exact set of repository ids
  GitHub lists for that token in the run. What GitHub calls the selection
  (`all` or `selected`) never shapes the scope. Anything unexpected in the
  listing keeps the token hash;
- any other token (personal, OAuth or user tokens) by a hash of the token,
  since GitHub does not report what it reaches.

Two credentials share entries only when their reach is the same. A token
narrowed to fewer repositories shares nothing with the full installation.

Results read with no credential at all are public and need no scope. The
HTTP cache already keys a response by the operator entry it was read under
and shares the rest. A catalog view is shared across installations and
credentials only when it is provably public: its source reads no GitHub
with the run's token and hands no tool a token, `patchula_http::tracked`
saw no credential on any request made for it, and no operator entry of the
writing run (credentials, an open mirror or a withheld entry) covered a URL
it asked for. A run reads a public view only when none of its own entries
covers a URL the view was read from, so a run that would have gone through
a mirror or sent credentials never takes an anonymous answer in their
place. Anything else is keyed by the credential scope and the run's
operator entries. OSV listings and advisory records (`osv-listing`,
`osv-advisory`) follow the same rule over OSV's batch and record URLs, which
are fixed: a run whose entries cover none of them reads and writes the
public rows, a request that carried a credential anyway is stored scoped,
and a run whose entries cover one reads and writes only its own. GHCR tag
cursors (`ghcr-tag-cursor`) follow it over the image's `tags/list` URL. A registry
a repository names stays in the package's key,
so reading a host anonymously gives nothing another repository could not
get by naming the same host. GitHub releases, tags and a repository's own
advisories stay scoped: an image's label can name a private repository, and
only the installation whose token can read it sees what it publishes.

An image can also name internal application libraries. The engine uses
library identities for OSV queries only when the SBOM read passed the
same public-read test. An operator mirror, a covered URL or a request that
sent credentials keeps those names out of the public advisory service.

The server's [poller](/internals/scheduler/) reads with two kinds of
identity, both writing the same shared cache the runs read. Public rows are
read by an engine with no operator entries and GitHub credentials that never
yield a token, so nothing it reads can carry a credential; a view or listing
it reads is stored public only when no request sent one, and otherwise
nothing is stored. A scoped row is read only by its own installation's
polling engine, built from the same operator entries and installation
credentials as that installation's batch engine, and only while its scope
digest matches the row's; no installation's engine ever reads another's
rows. A repository can add rows the shared poller reads, but only rows it
could already make its own runs read.

Permissions are not part of the scope. The endpoints the cache answers
without asking GitHub are listed in one place,
`patchula_github::unrevalidated::ENDPOINTS`: Git blobs, trees and commits by
SHA, each needing `contents: read`. A read that skips revalidation on any
other endpoint fails, and a test fails when a call site names one. An
installation token has the same permissions on every repository it reaches,
so a token run uses its reach as the scope only after the token has read a
repository's contents in that run, a private one when the reach has any.
Everything else is asked of GitHub every time.

An installation's scope does not change when a repository leaves it. Git
objects already cached from that repository stay readable under the
installation's scope until they are evicted, though the installation could no
longer fetch them.

### Planting

The scope is not a secret, so the cache file is trusted like the operator's
settings: whoever can write the file the Count opens can plant entries in
it. On a runner that is whoever can write the Actions cache the workflow
restores, which is the operator, or the repository's own writers when the
workflow lives in the repository it updates. A Git blob read from the cache
must hash to its SHA, so a planted blob is read from GitHub again. Trees,
commits, catalogs, listings, hints and write receipts cannot be checked that
way and stay plantable by that writer, as public registry responses always
were. A planted write receipt can make the Count rewrite a branch that is
not his ([branch ownership](#branch-ownership)); that writer is the operator
or the repository's own writers, whom this model already trusts with it.

### Confidentiality

The cache file is as confidential as the widest credential that filled it:
it holds Git objects, catalogs and listings from every repository that
credential reached. Whoever can read the file reads them. A fork's pull
request can restore a public repository's Actions cache without holding any
secret, so the action saves its cache in a public repository only when the
token is an installation token whose listing is that repository alone. It
saves nothing when it cannot show that, a personal token included.

## Remote CLI discovery and sign-in

`patchula remote` runs a lookup or run on a server chosen by `--server`,
`PATCHULA_SERVER`, or (when targeting a single repository with neither set)
by scanning that repository's open issues and PRs for a hidden
`patchula-server` advertisement.

- **Repository arguments are validated** as plain `owner/name` slugs before any
  API request, preventing path traversal on `api.github.com`.
- **GitHub is asked before any advertised host.** Discovery ignores non-bot
  authors, resolves the author's App client ID via `GET /apps/{slug}` first,
  and caps distinct advertised hosts contacted per scan (5). An unknown bot's
  URL is never contacted.
- **App binding and TOFU pinning.** An advertised server counts only when its
  `/api/v1/auth` names both the bot login that wrote the advertisement and the
  client ID GitHub reports for that App. The `(server, clientId)` pin is saved
  to `remotes.json` only after sign-in or the run succeeds, with a notice on
  stderr, and later runs refuse the server if it switches to another App.
- **Per-server tokens.** User access tokens in `servers.json` are keyed by
  server URL (mode `0600`), so a newly discovered server never receives another
  server's token and requires explicit GitHub device-flow consent for its App.

## Out of scope

- Protecting a repository from its own writers.
- A compromised operator, or a compromised host the operator configured.
