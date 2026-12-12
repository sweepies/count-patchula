---
title: "Managers"
description: "Every package manager Count Patchula supports, the files each one reads, and the lockfiles it regenerates."
---
Managers recognise dependency files and edit version declarations. For a walkthrough, [choose your ecosystem](/ecosystems/overview/).
All are enabled by default. Set [`managers`](/guide/configuration/#choosing-files-and-managers)
to replace the list, `files` to add patterns or `exclude` to omit paths.

For scalar edits the Count replaces only the version’s bytes, preserving
comments and surrounding formatting. He quotes new YAML values when
necessary to keep their meaning. For example, `tag: 1.9` can become
`tag: "1.10"` so the tag survives a YAML round trip.

| Manager | Files | Lockfile behaviour |
|---|---|---|
| <span id="javascript">[`npm`](/ecosystems/javascript/)</span> | `package.json`, `pnpm-workspace.yaml` and `.yarnrc.yml` catalogs, `.nvmrc`, `.node-version`, `.npmrc` registries | `package-lock.json`, `npm-shrinkwrap.json`, `aube-lock.yaml`, `pnpm-lock.yaml`, `yarn.lock`, `bun.lock` |
| [`bun`](/ecosystems/javascript/) | `package.json` when `npm` is off | `bun.lock` |
| <span id="github-actions">[`github-actions`](/ecosystems/github-actions/)</span> | `.github/workflows/*.yml`, `.forgejo/workflows/*.yml`, `.gitea/workflows/*.yml` (each also `.yaml`), `action.yml`, `action.yaml` | `.github/workflows/actions.lock` |
| <span id="mise">[`mise`](/guide/mise/)</span> | every configuration mise reads (`mise.toml`, `.config/mise/config.toml`, `mise.<env>.toml`, …) but local ones, `.tool-versions` | `mise.lock`, `mise.<env>.lock`, for configurations; mise locks no `.tool-versions` |
| <span id="cargo-go-and-terraform">[`cargo`](/ecosystems/rust/)</span> | `Cargo.toml`, `rust-toolchain`, `rust-toolchain.toml` | `Cargo.lock` |
| [`go`](/ecosystems/go/) | `go.mod` | `go.sum` |
| <span id="containers-and-kubernetes">[`dockerfile`](/ecosystems/containers/)</span> | `Dockerfile`, `Dockerfile.*`, `*.Dockerfile`, `*.dockerfile` | |
| [`compose`](/ecosystems/containers/) | `compose*.yml`, `docker-compose*.yml` (each also `.yaml`) | |
| [`kubernetes`](/ecosystems/containers/) | Kubernetes manifests (`*.yaml`, `*.yml`) | |
| [`kustomize`](/ecosystems/containers/) | `kustomization.yaml`, `kustomization.yml`, `Kustomization` | |
| [`flux`](/ecosystems/containers/) | Flux `HelmRepository`, `HelmRelease`, `OCIRepository`, [generated bundles](/ecosystems/containers/#flux-bundles) | generated bundles, with `flux install --export` |
| [`helm-values`](/ecosystems/containers/) | `values*.yaml`, `*values.yaml` (each also `.yml`) | |
| <span id="helm-pre-commit-and-devcontainers">[`helm`](/ecosystems/helm/)</span> | `Chart.yaml`, `requirements.yaml` | `Chart.lock` or `requirements.lock`, with `helm dependency update` |
| [`terraform`](/ecosystems/terraform/) | `*.tf`, `.terraform-version` | `.terraform.lock.hcl` |
| <span id="python">[`pyproject`](/ecosystems/python/)</span> | `pyproject.toml`, `.python-version`, `uv.toml` indexes | `uv.lock`, a uv-exported `pylock.toml`; `poetry.lock` is refused, and `Pipfile.lock` holds the update |
| [`pre-commit`](/ecosystems/developer-tools/#pre-commit) | `.pre-commit-config.yaml` | |
| [`devcontainer`](/ecosystems/developer-tools/#dev-containers) | `devcontainer.json`, `.devcontainer.json` | |
| [`woodpecker`](/ecosystems/ci/#woodpecker) | `.woodpecker.yml`, `.woodpecker.yaml`, `.woodpecker/*.yml` and `*.yaml` | |
| <span id="copier">[`copier`](/ecosystems/developer-tools/#copier)</span> | `.copier-answers.yml`, `.copier-answers.yaml`, `.copier-answers.*.yml` and `*.yaml` | none: newer template versions are [reported, not applied](/ecosystems/developer-tools/#copier) |
| <span id="maven-and-gradle">[`maven`](/ecosystems/java/)</span> | `pom.xml` | |
| [`gradle`](/ecosystems/java/) | `*.gradle`, `*.gradle.kts`, `gradle.properties`, `gradle/*.versions.toml`, the wrapper | the wrapper checksum; `gradle.lockfile` holds the update |
| <span id="net-ruby-and-php">[`nuget`](/ecosystems/dotnet/)</span> | `*.csproj`, `*.fsproj`, `*.vbproj`, `Directory.Packages.props`, `Directory.Build.props`, `global.json`, `.config/dotnet-tools.json` | `packages.lock.json` holds the update |
| [`bundler`](/ecosystems/ruby/) | `Gemfile`, `.ruby-version` | `Gemfile.lock` |
| [`composer`](/ecosystems/php/) | `composer.json` | `composer.lock` |
| <span id="gitlab-ci">[`gitlabci`](/ecosystems/ci/)</span> | `.gitlab-ci.yml`, `*.gitlab-ci.yml` (and `.yaml`) | |
| <span id="woodpecker">[`gitlabci-include`](/ecosystems/ci/)</span> | `.gitlab-ci.yml`, `*.gitlab-ci.yml` (and `.yaml`) | |
| <span id="nix">[`nix`](/ecosystems/nix/)</span> | `flake.lock` beside a `flake.nix` | `flake.lock` |
| <span id="apm">[`apm`](/ecosystems/apm/)</span> | `apm.yml`, `apm.yaml` | `apm.lock.yaml` |
| <span id="pkl">[`pkl`](/ecosystems/pkl/)</span> | `*.pkl` except the root `patchula.pkl`, and `PklProject` | `PklProject.deps.json` |
| [`regex`](/guide/extractors/) | whatever your [extractors](/guide/extractors/) select | |

<a id="where-to-edit-a-catalog-version" href="/ecosystems/javascript/#where-to-edit-a-catalog-version">Catalog versions</a> · <a id="version-inputs" href="/ecosystems/github-actions/#version-inputs">Tool inputs</a> · <a id="actions-lock" href="/ecosystems/github-actions/#actions-lock">actions.lock</a> · <a id="forgejo-and-gitea-actions" href="/ecosystems/github-actions/#forgejo-and-gitea-actions">Forgejo and Gitea</a> · <a id="match-a-package-to-its-releases" href="/ecosystems/pkl/#match-a-package-to-its-releases">Pkl releases</a> · <a id="pklproject" href="/ecosystems/pkl/#pklproject">PklProject</a> · <a id="pkl-packages-move-with-their-repositorys-other-dependencies" href="/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies">Pkl groups</a> · <a id="flux-bundles" href="/ecosystems/containers/#flux-bundles">Flux bundles</a>

Lockfiles provide the current version where they exist. Their transitive
entries only become dependencies of their own, of kind `transitive`, when they
have a [known vulnerability](/guide/security/#lockfile-only-packages). A file
that does not parse at all, such as an ERB-templated YAML file, is skipped with
a warning and the rest of the repository carries on.

Declarations a manager cannot read as versions are *skipped*: each is listed
with its line and reason in the run summary, in the dashboard's "Skipped"
section and under `skipped` in the [JSON report](/reference/report/). Unlike a warning, a skip doesn't hold back
branch cleanup or auto-merge.

## Declarations kept at a root

Some ecosystems keep a version once, at a workspace root or in a central
file, and let members refer to it:

| Ecosystem | Root entry | Member reference |
|---|---|---|
| Cargo | `[workspace.dependencies]` in the nearest workspace root | `foo = { workspace = true }` |
| pnpm, Yarn 4, Bun | `catalog` and `catalogs` in the workspace root's `pnpm-workspace.yaml`, `.yarnrc.yml` or `package.json` | `"foo": "catalog:"`, `"foo": "catalog:name"` |
| NuGet | `PackageVersion` in the nearest `Directory.Packages.props` | `PackageReference` with no version |

The root entry controls version selection, grouping, branch naming and
any Cargo wait. One edit moves all linked members. The PR lists them
together and regenerates the root lock. A held or disabled root holds
its members too. A member with its own version or `VersionOverride`
updates independently. `patchula apply` follows the same rules.

For nested pnpm and Bun workspaces the Count resolves member references
from the outer workspace, as the tools do when run there. A nested
catalog’s own definitions still update where declared.

Gradle catalogs and Maven properties in the same POM update at their
definitions. The Count skips Gradle `libs.` accessors and references to
properties defined in a parent POM. Go and uv workspaces don’t hold member
versions centrally.

## Kinds

Every dependency has a kind, which rules can select: `production`,
`development`, `peer`, `optional` and `build` for packages; `action`,
`reusable-workflow` and `runner` for workflows, with GitLab CI includes and
components as `reusable-workflow`; `container-image`; `tool` and
`toolchain` for mise tools and pinned toolchains; `go-directive`; `provider`
and `module` for Terraform; `chart` for Helm; `template` for Copier;
`flake-input` for Nix; and
`transitive` for a
[vulnerable lockfile-only package](/guide/security/#lockfile-only-packages).
[Reference data](/guide/configuration/#reference-data) also has the kind
`reference-data`, on top of its own.
