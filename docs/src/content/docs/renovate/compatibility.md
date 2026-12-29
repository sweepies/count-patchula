---
title: "Compatibility with Renovate"
description: "Which Renovate managers, datasources, versioning schemes, lockfiles and options Count Patchula supports, and under what names."
---
This page maps a Renovate setup onto the Count: which managers, datasources,
versioning schemes, lockfiles and options have an equivalent, under which name,
and which have none. [Migrating a config](/renovate/migrating/) translates the
options one by one, and [departures](/renovate/departures/) lists the defaults
that differ.

Renovate's names come from its public documentation (version 44.174). "Partial"
says what is missing.

## Platforms

The Count opens pull requests on GitHub.com only. GitHub Enterprise Server,
GitLab, Bitbucket, Azure DevOps, Gitea, Forgejo and Renovate's experimental
platforms have no equivalent; the [CLI](/guide/local/) updates any local
checkout directly.

## Managers

Managers the Count supports, under Renovate's names:

| Renovate | Count Patchula | Notes |
|---|---|---|
| `npm` | `npm` | npm, pnpm, Yarn and Bun lockfiles, catalogs, overrides, `packageManager`; a `catalog:` specifier [moves with its catalog entry](/guide/managers/#declarations-kept-at-a-root) |
| `bun` | `bun`, or `npm` | text `bun.lock` only; binary `bun.lockb` holds the update |
| `nvm`, `nodenv` | `npm` | `.nvmrc`, `.node-version` |
| `github-actions` | `github-actions` | includes runner labels; Forgejo and Gitea workflows too, with no manager of their own. Tool versions in action inputs are [listed as skipped](/renovate/departures/#version-inputs), not updated |
| `mise`, `asdf` | `mise` | every mise configuration but local ones, `.tool-versions`, `mise.lock` and `mise.<env>.lock` |
| `cargo` | `cargo` | `workspace = true` members [move with the root entry](/guide/managers/#declarations-kept-at-a-root) |
| `rust-toolchain` | `cargo` | |
| `gomod` | `go` | indirect requirements too; no `/vN` module path migrations |
| `dockerfile` | `dockerfile` | |
| `docker-compose` | `compose` | |
| `kubernetes` | `kubernetes` | on by default; Renovate needs file patterns |
| `kustomize` | `kustomize` | |
| `flux` | `flux` | generated bundles regenerated only when their release reproduces them; their images never update alone |
| `helm-values` | `helm-values` | |
| `helmv3` | `helm` | `Chart.yaml` and `requirements.yaml`; `Chart.lock`, or `requirements.lock` for an `apiVersion: v1` chart, regenerated; committed chart archives hold the update |
| `terraform` | `terraform` | the public registry and registries on other hosts; no git modules |
| `terraform-version` | `terraform` | |
| `pip_requirements`, `pip-compile` | none | not supported on purpose: each file is [listed as skipped](/renovate/departures/#pip-requirements), recommending uv |
| `pep621`, `poetry` | `pyproject` | `uv.lock` and uv-exported `pylock.toml` regenerated; `poetry.lock` [refused](/renovate/departures/#refused-lockfiles); PDM, Rye, Pixi and Hatch [not read](/renovate/departures/#python-project-managers) |
| `pyenv` | `pyproject` | `.python-version` |
| `pre-commit` | `pre-commit` | GitHub, GitLab, Codeberg, Gitea and Forgejo hooks |
| `devcontainer` | `devcontainer` | |
| `woodpecker` | `woodpecker` | anchored images are edited at the anchor |
| `copier` | `copier` | partial: newer tags are reported, never applied by a run ([why](/renovate/departures/#copier-templates)). GitHub, GitLab, Gitea and Forgejo templates only |
| `maven` | `maven` | a `${property}` defined in a parent POM is not followed |
| `gradle` | `gradle` | catalogs, scripts, variables, `gradle.properties`; `gradle.lockfile` not regenerated |
| `gradle-wrapper` | `gradle` | the wrapper checksum is refreshed |
| `nuget` | `nuget` | central package management: versions move in `Directory.Packages.props` |
| `bundler` | `bundler` | gems without a requirement are left to lockfile maintenance |
| `ruby-version` | `bundler` | |
| `composer` | `composer` | |
| `gitlabci` | `gitlabci` | GitLab CI variables in images are skipped, not aliased |
| `gitlabci-include` | `gitlabci-include` | |
| `nix` | `nix` | on by default; inputs resolved by nix itself, not `git-refs` |
| `apm` | `apm` | `apm.lock.yaml` and deployed files refreshed with `apm install`; commit pins by default |
| `pkl` | `pkl` | Renovate's manager is still an open pull request; looked up in a `pkl` source rather than `github-releases`, so packages of one repository stay apart; a package shares a PR with its repository's other dependencies, such as the mise tool or Go module it ships with; packages on any host, found through their metadata, and URIs that pin a checksum, updated with the new version's; `PklProject` dependencies read without evaluating the project, a `checksums` block moved with its version, and `PklProject.deps.json` regenerated; local project dependencies are not followed |
| `regex` | `regex` | Pkl extractors |

Renovate managers with no Count equivalent yet:

`ansible`, `ansible-galaxy`, `ant`, `argocd`, `azure-pipelines`, `batect`,
`batect-wrapper`, `bazel`, `bazel-module`, `bazelisk`, `bicep`,
`bitbucket-pipelines`, `bitrise`, `buildkite`, `buildpacks`, `bun-version`,
`cake`, `cdnurl`, `circleci`, `cloudbuild`, `cocoapods`, `conan`, `cpanfile`,
`crossplane`, `crow`, `deno`, `deps-edn`, `devbox`, `droneci`,
`fleet`, `fvm`, `git-submodules`, `glasskube`, `gleam`, `haskell-cabal`, `helm-requirements`, `helmfile`, `helmsman`,
`hermit`, `homeassistant-manifest`, `homebrew`, `html`, `jenkins`, `jsonata`,
`jsonnet-bundler`, `kotlin-script`, `leiningen`, `maven-wrapper`, `meteor`,
`mint`, `mix`, `ocb`, `osgi`, `pep723`, `pip_setup`, `pipenv`, `pixi`,
`proto`, `pub`, `puppet`, `quadlet`, `runtime-version`, `sbt`, `scalafmt`,
`setup-cfg`, `smithy`, `sveltos`, `swift`, `tekton`, `terragrunt`,
`terragrunt-version`, `tflint-plugin`, `travis`, `typst`, `unity3d`, `vendir`,
`velaci`, `xcodegen`.

`renovate-config` has no equivalent on purpose: the Count's config is Pkl, and
he does not read Renovate presets.

## Datasources

| Renovate | Count Patchula |
|---|---|
| `npm` | `npm` |
| `crate` | `crates` |
| `go` | `go` |
| `pypi` | `pypi` |
| `docker` | `docker`, and `oci` for OCI Helm charts |
| `helm` | `helm` |
| `terraform-provider`, `terraform-module` | `terraform` |
| `github-releases`, `github-tags` | the same, through mise-versions when possible |
| `github-runners` | `github-runners` |
| `gitlab-tags`, `gitea-tags`, `forgejo-tags` | `forge-tags` |
| `maven`, `gradle-version` | `maven`, and the wrapper through `mise` |
| `nuget`, `dotnet-version` | `nuget`, and the SDK through `github-releases` |
| `rubygems`, `ruby-version` | `rubygems`, and Ruby through `mise` |
| `packagist` | `packagist` |
| `node-version`, `golang-version`, `python-version`, `rust-version` | `mise` |
| `git-refs`, for Nix flake inputs | `nix`, through GitHub, NixOS's channel server or `nix flake prefetch` |
| `github-releases`, for Pkl packages | `pkl`: the publishing repository's releases, only those tagged as the package |

The rest of Renovate's 82 datasources (`git-refs` other than for Nix, `git-tags`, the GitLab and
Gitea release sources, `artifactory`, `conda`, `hex`, `dart`, `pod`, `cdnjs`,
`endoflife-date`, `repology`, `deb`, `rpm`, `apk`, AWS and Azure sources,
`custom` and others) have no equivalent. The Count also has a `mise` source
of his own, listing tools with `mise ls-remote`, so a tool on any backend mise
can list (`conda:`, `gem:`, `go:`, `dotnet:`, `spm:` and others) is looked up
through it. See [mise backends](/renovate/departures/#mise-backends).

## Versioning

| Renovate | Count Patchula |
|---|---|
| `npm`, `cargo`, `semver` | `semver`, with separate npm and Cargo requirement parsers |
| `docker` | `docker`, with `-rc.1`-style suffixes read as [prereleases](/renovate/departures/#docker-prereleases) |
| `pep440`, `poetry` | `pep440`, `poetry` |
| `gomod`, `go-mod-directive` | `go` |
| `hashicorp` | `hashicorp` |
| `maven`, `gradle` | `maven` |
| `nuget` | `nuget` |
| `ruby` | `rubygems` |
| `composer` | `composer` |
| `loose` | `loose` |

Renovate's other schemes, including `regex` versioning, `node`, `debian`,
`ubuntu`, `semver-coerced` and `same-major`, have no equivalent.

## Lockfiles

| Lockfile | Count Patchula |
|---|---|
| `package-lock.json` | aube by default, npm with `npmEngine = "npm"`; format v1 locks (`lockfileVersion: 1`, npm 6) are [refused](/troubleshooting/lockfiles/#what-is-refused); with npm, git and forge dependencies are [refused](/troubleshooting/lockfiles/#what-is-refused); npm always moves a [lockfile-only package](/guide/lockfiles/#lockfile-only-packages) |
| `aube-lock.yaml`, `pnpm-lock.yaml` | aube |
| `yarn.lock` | aube for Classic, Yarn for Berry; Berry git, forge and `exec:` dependencies are [refused](/troubleshooting/lockfiles/#what-is-refused) |
| `bun.lock` | Bun |
| `Cargo.lock`, `go.sum`, `.terraform.lock.hcl` | yes |
| `uv.lock` | yes, without building; what needs a build is [refused](/troubleshooting/lockfiles/#what-is-refused) |
| `poetry.lock` | no; Poetry can build packages and load plugins while it locks, so updates that would move one are skipped ([why](/troubleshooting/lockfiles/#what-is-refused)); use uv for a maintained Python lock |
| `pdm.lock` | no; not read, and an update leaves it as it was ([why](/renovate/departures/#python-project-managers)) |
| `pylock.toml` | when uv exported it: the `uv export` its header records, run again; one pip wrote is [refused](/troubleshooting/lockfiles/#what-is-refused) |
| `Chart.lock`, `requirements.lock` | yes, with `helm dependency update`; the chart archives it downloads are not kept |
| `PklProject.deps.json` | yes, with `pkl project resolve` on a `PklProject` the Count renders; a project with local dependencies, or one another project depends on locally, is [refused](/troubleshooting/lockfiles/#what-is-refused) |
| `Pipfile.lock` | no; `pipenv lock` builds path, editable and VCS dependencies, so updates beside it hold ([why](/troubleshooting/lockfiles/#what-is-refused)) |
| `Gemfile.lock` | yes, from a Gemfile the Count renders; `gemspec`, `path:`, `git:` and other unrendered forms are [refused](/troubleshooting/lockfiles/#what-is-refused) |
| `composer.lock` | yes |
| `packages.lock.json` | no; updates that would move it are skipped, since `dotnet restore` runs MSBuild code |
| `mise.lock`, `flake.lock`, `apm.lock.yaml` | yes |
| `actions.lock` | yes, for workflows the lockfile already lists; lockfile maintenance relocks moved refs |
| `bun.lockb`, `gradle.lockfile` | no; updates beside them hold as lockfile-pending |

## Options and features

| Renovate | Count Patchula |
|---|---|
| JSON or JSON5 config, `extends` and presets | [Pkl](/guide/configuration/), with `amends` and `import`; no presets |
| Onboarding PR | none; repositories opt in with a config file |
| Config migration PRs | none |
| `packageRules` | `rules`, with typed selectors |
| `groupName` | `group` |
| `separateMajorMinor` and friends | one PR per update line by default |
| `rangeStrategy` | `versions`: `exact`, `preserve` or `widen` |
| `ignoreUnstable: false` | [`permitted = "regex:.*"`](/guide/lookup-policy/#prereleases) allows stable releases and prereleases |
| `pinDigests` | `digest`, on by default for actions and images; in a workflow `actions.lock` lists, no *new* step-level SHA pin is added ([why](/renovate/departures/#actions-lock-pinning)) |
| `minimumReleaseAge` | `waitHours`, 24 by default |
| Cargo's committed `global-min-publish-age` | read as a floor under `waitHours` for the crates.io dependencies it reaches; security fixes bypass it, and the lockfile run's Cargo enforces it on transitive crates too |
| `schedule`, `timezone` | cron `windows` with a zone; no natural-language schedules |
| `prConcurrentLimit`, `prHourlyLimit` | `concurrent` (10 by default, as in Renovate), `perHour` (unlimited by default); a rule skips both with `skipPrLimits` |
| `rebaseWhen` | `rebase`: `conflicts` or `behind` |
| `gitIgnoredAuthors` | no author list; a commit opts in with a [`Patchula-Fixup` trailer](/guide/pull-requests/#fixup-commits) |
| "Edited/Blocked" notification on a PR whose branch someone else changed | a [tainted callout](/guide/pull-requests/#tainted-branches); the Count also leaves an obsolete PR on such a branch open instead of closing it |
| rebase/retry checkbox in the PR body | the re-check box; a [rebasing banner](/guide/pull-requests/#the-rebasing-banner) shows while it runs, and while lockfiles are regenerated, much like Dependabot's "Dependabot is rebasing this PR" |
| `automerge` | `merge`: native auto-merge, or a checked fallback on a later run, with [tooling warnings](/guide/auto-merge/#tooling-warnings) when CI, required checks or delivery are missing |
| `dependencyDashboard`, dashboard approval | `dashboard`; a held-back update can be created from it |
| `lockFileMaintenance` | the [`lockfile` update type](/guide/lockfile-maintenance/), off by default |
| `fetchChangeLogs` | `releaseNotes`; Helm charts also show their own `artifacthub.io/changes`, which Renovate does not read |
| `customManagers` (regex) | `extractors` |
| `currentDigest` capture | [`digest` capture](/guide/extractors/#digests): an image's content digest, or the commit of a GitHub or forge tag |
| `vulnerabilityAlerts`, `osvVulnerabilityAlerts` | [OSV.dev and image publishers' GitHub advisories](/guide/security/), on by default |
| `transitiveRemediation` | always on for a vulnerable package only `Cargo.lock` or `package-lock.json` (v2 and v3) records: the lockfile moves to the exact fix where every dependent allows it, and no `overrides` are written ([lockfile-only packages](/guide/security/#lockfile-only-packages)) |
| none, for images themselves | [source repository advisories](/guide/security/#container-image-releases): the tag in use is checked against what the image's GitHub repository publishes |
| none, for OS packages and libraries in images | [image rebuild advisories](/guide/security/#container-image-rebuilds): a new digest is compared with the old through their SBOMs and OSV.dev |
| JSONata managers, custom datasources | none |
| `hostRules`, private registries | operator [`registries`](/guide/private-registries/) with basic or bearer credentials, and [`mirrorOf`](/guide/private-registries/#mirrors) for proxies of public package registries (not container registries), for lookups from Helm, OCI and Docker registries, Maven, GitLab, Gitea or Forgejo, npm and Python package registries, and Cargo sparse registries; not in repository configs; with `tools = true`, lockfile tools get them too, in the form each reads |
| `registryUrls` and project registry settings | [Registry selection by ecosystem](#registry-selection). There is no equivalent to `npmrc` or `npmToken`. |
| `postUpgradeTasks` | none, on purpose; a CI job can push a [fixup commit](/guide/pull-requests/#fixup-commits) |
| `gitAuthor` | none; commits are made through the API and signed by GitHub |
| Merge confidence, abandonment detection, replacement PRs, draft PRs | none |

## Registry selection

Keep credentials in [operator settings](/guide/private-registries/).
The repository determines which registry a package uses.

| Ecosystem | Where to configure it |
|---|---|
| [npm, Yarn and Bun](/ecosystems/javascript/#registry) | `.npmrc`, `.yarnrc.yml` and `bunfig.toml` |
| [Python](/ecosystems/python/#registry) | The package's recorded index in the project or workspace lock |
| [RubyGems](/ecosystems/ruby/#registry) | A literal Gemfile source or `Gemfile.lock` remote |
| [Composer](/ecosystems/php/#registry) | `composer.lock` and the ordered repositories in `composer.json` |
| [NuGet](/ecosystems/dotnet/#registry) | Enabled v3 feeds and `packageSourceMapping` |
| [Terraform](/ecosystems/terraform/#registry) | The host in the provider or module address |
| [Maven and Gradle](/ecosystems/java/#registry) | Supported public repositories only |
| [Cargo](/ecosystems/rust/#registry) | Sparse alternate registries in Cargo configuration |
| [Custom extractors](/guide/extractors/#registry) | A `registry` template for supported sources |
