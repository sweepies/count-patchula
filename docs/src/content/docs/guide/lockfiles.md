---
title: "Lockfiles"
description: "How the Count regenerates lockfiles with each ecosystem's real tool, which tools cover which lockfiles, and what happens when one fails."
---
When a manifest changes, the Count regenerates its supported committed
lockfiles and publishes the changes together. If a required tool fails,
the branch stays unpublished. See [lockfile failures](/troubleshooting/lockfiles/) for
tool errors and unsupported formats and [lockfile maintenance](/guide/lockfile-maintenance/) for refreshes
without a manifest edit.

## Tools by lockfile

| Lockfile | Tool | Command |
|---|---|---|
| `aube-lock.yaml`, `pnpm-lock.yaml` | aube | `aube install --lockfile-only --ignore-scripts --fix-lockfile`, once per lockfile, with aube's `default-lockfile` set to that file's name |
| `package-lock.json`, `npm-shrinkwrap.json` | aube (default) | `aube install --lockfile-only --ignore-scripts --fix-lockfile`, with `default-lockfile` set to that file's name. [Format v1 is refused](/troubleshooting/lockfiles/#what-is-refused) |
| `package-lock.json`, `npm-shrinkwrap.json` with `lockfiles.npmEngine = "npm"` | npm | `npm install --package-lock-only --ignore-scripts --no-audit --no-fund`. A [vulnerable transitive package](#lockfile-only-packages) in `package-lock.json` uses npm even with the default setting |
| `yarn.lock` (Classic, v1) | aube | `aube install --lockfile-only --ignore-scripts --fix-lockfile`, with `default-lockfile` set to `yarn.lock` |
| `yarn.lock` (Berry) | Yarn | `yarn install --mode=update-lockfile`, or `yarn up --recursive '**' --mode=update-lockfile` for maintenance from Yarn 3 |
| `bun.lock` | Bun | `bun install --lockfile-only --ignore-scripts` |
| `bun.lockb` | none | not regenerated, see [what is refused](/troubleshooting/lockfiles/#what-is-refused) |
| `gradle.lockfile` | none | not regenerated, see [what is refused](/troubleshooting/lockfiles/#what-is-refused) |
| `Cargo.lock` | Cargo | `cargo update -p <crate>@<old> --precise <target>` |
| `go.sum` | Go | `go get <module>@<target>`, then `go mod tidy`; see [Go](/ecosystems/go/#gosum) |
| `.terraform.lock.hcl` | Terraform | `terraform providers lock` |
| `uv.lock` | uv | `uv lock --no-build --upgrade-package <package>`, or `<package>==<target>` for a [lockfile-only update](#in-range-updates) |
| `poetry.lock` | none | not regenerated; see [what is refused](/troubleshooting/lockfiles/#what-is-refused) |
| `pylock.toml` | uv | the `uv export` its header records, again with `--no-build`, after `uv.lock`; see [pylock.toml](/ecosystems/python/#lockfile) |
| `Pipfile.lock` | none | not regenerated; see [what is refused](/troubleshooting/lockfiles/#what-is-refused) |
| `Chart.lock`, `requirements.lock` | Helm | `helm dependency update`; see [Helm](/ecosystems/helm/#lockfile) |
| `PklProject.deps.json` | Pkl | `pkl project resolve --no-cache`, on a `PklProject` the Count renders; see [Pkl](/ecosystems/pkl/#lockfile) |
| `packages.lock.json` | none | not regenerated; see [what is refused](/troubleshooting/lockfiles/#what-is-refused) |
| `Gemfile.lock` | Bundler | `bundle lock --update <gems>`, on a Gemfile the Count [renders](/ecosystems/ruby/#lockfile) |
| `composer.lock` | Composer | `composer update <packages> --with-all-dependencies --minimal-changes --no-install --no-scripts --no-plugins`, plus `--with <package>:<target>` for a lockfile-only update |
| `mise.lock`, `mise.<env>.lock` | mise | `mise lock` with the lockfile's recorded platforms, under `MISE_ENV=<env>` for an environment's |
| `flake.lock` | nix | `nix flake update <input>`, or `nix flake update` for maintenance |
| `apm.lock.yaml` | APM | `apm install --no-frozen`, or `apm install --update` for maintenance, committing the files APM deploys |
| `.github/workflows/actions.lock` | gh-actions-lock | `gh-actions-lock --no-interactive --no-onboard --no-narrow --ignore-local-actions --json=valid,findings <workflows>`, or the same with `--relock` and no workflows for maintenance; then the tool's offline `--verify-local` and online `--no-fix` checks over the same workflows |

### Ecosystem details

[Cargo](/ecosystems/rust/#lockfile) · [PHP](/ecosystems/php/#lockfile) · [Nix](/ecosystems/nix/#lockfile) · [Helm](/ecosystems/helm/#lockfile) · [Pkl](/ecosystems/pkl/#lockfile) · [pylock.toml](/ecosystems/python/#lockfile) · [APM](/ecosystems/apm/#lockfile) · [gh-actions-lock](/ecosystems/github-actions/#lockfile)

[Verifying actions.lock](/ecosystems/github-actions/#how-verification-works) · [Refreshing moved refs](/ecosystems/github-actions/#refreshing-moved-refs) · [Why aube?](/ecosystems/javascript/#why-aube-for-npm-pnpm-and-yarn-classic)

### mise

The Count regenerates each committed lock that uses the declaration.
See [Updating mise tools](/guide/mise/) to find the lock for a configuration,
included file, task or template. Updates preserve unrelated entries and
replace the changed tool's sidecars. The [mise runner](/internals/mise/)
describes the reduced configuration and verification checks.

### Checking the result

A successful tool exit alone cannot confirm an update. If a change affects
recorded dependencies, an unchanged lock blocks the branch. An unrelated
edit such as a description can leave the lock alone.

The Count checks the requested version in npm, aube, pnpm, Yarn, Bun, Cargo, uv,
`pylock.toml`, Bundler, Composer, Terraform provider, Helm chart and Pkl
locks. [Pkl](/ecosystems/pkl/#lockfile) allows a newer release in the same major line.
A manifest that no lockfile covers has nothing to check, so it can share a branch
with one that has a lockfile.
[Isolation](/internals/tools/#isolation) explains how tools run without install scripts.

## Lockfile-only packages {#lockfile-only-packages}

For a [vulnerable transitive package](/guide/security/#lockfile-only-packages),
the Count can change the lock alone in two formats.

- **Cargo** runs `cargo update -p <crate>@<current> --precise <fix>`.
- **npm** runs twice for `package-lock.json` regardless of `lockfiles.npmEngine`,
  because aube keeps an entry that its dependents' ranges exclude. A temporary root override moves every copy at the vulnerable version.
  The second pass restores the original manifest and lets npm check every
  dependent's range.

Every vulnerable copy must move to the fix and other versions must stay
in place. If a dependent blocks the fix, update that dependent first.
An existing override can also prevent the move. The temporary override
never enters the PR. Other locks in the directory regenerate normally,
with `yarn.lock` set aside while npm runs.

:::caution[Not supported]
Binary `bun.lockb` and `gradle.lockfile` are not regenerated. An update to a
manifest with either beside it holds as lockfile pending, so no PR is opened
whose lock disagrees with the manifest. `Pipfile.lock` holds its updates the
same way. See [what is refused](/troubleshooting/lockfiles/#what-is-refused)
for the reasons and what to do.
:::

aube keeps its own `aube-lock.yaml`, in pnpm's v9 format, beside the manifest.
The Count regenerates a committed one in place. When it sits beside another
lockfile he regenerates both, each by name, and never lets aube start a new
one. Where aube reads several, `aube-lock.yaml` wins over `pnpm-lock.yaml`.

### The version an edited range locks

A new range such as `^2.0.0` allows releases newer than the one the Count
chose, which can still be inside their
[release-age wait](/guide/lookup-policy/#the-release-age-wait). For Bundler and
the Node tools he pins the chosen version for one run and restores the range for
a second, so the lock takes that version and nothing newer.

## In-range updates {#in-range-updates}

A release that a manifest's range already allows needs no manifest edit. For
npm, Bun, Cargo, `pyproject.toml` (uv), Bundler and Composer the default
[version policy](/guide/versioning/#version-policies) is `preserve`, so such a
release becomes a lockfile-only update: the PR changes the lockfile and no
manifest, and moves that package to the chosen version. The lock may also
contain the transitive changes the new version needs, which Composer resolves
with `--with-all-dependencies --minimal-changes`.

- Cargo, uv and Composer are told the exact version on the command line.
- Bundler and the Node tools cannot be. For them the Count pins the declaration to the
  target for one resolution, restores the manifest, and resolves again, which
  keeps the locked version and writes the original constraint back into the
  lock. The manifest in the PR is untouched.
- The version the update starts from is the one the lockfile records for the
  manifest's own dependency (for Cargo, the crates.io edge of the manifest's
  package, or of every member for a workspace root; not another version of the
  same crate locked for a dependent, a path dependency outside the workspace or
  a git dependency), and the
  new lock must record the target or nothing is published. A workspace root's
  members are read from the manifests in the scan. A virtual root (a
  `[workspace]` with no `[package]`) with none of them there has no locked
  version for its dependencies and gets no lock-only update; a root with its own
  `[package]` always counts that package's dependencies, members or not.
- Without a committed lockfile there is nothing to change, so the release is
  not an update.

## Which tool version

Tools run through `mise exec` with an explicit version. A repository's own pins
win: `mise.toml` and `.tool-versions` entries for the relevant tool,
`.python-version`, `.ruby-version`, `packageManager`, and the
highest of the pin and `go.mod`'s `go`/`toolchain` lines for Go. Repository
tasks, environment blocks and hooks are never loaded. A run reads and checks
only the pins of the tools it runs, so a malformed pin for another tool fails
only the lockfiles that tool regenerates. When the repository leaves a
tool unpinned, the runner uses the version in
[`defaults.toml`](https://github.com/sweepies/count-patchula/blob/main/crates/tools/src/lockfiles/defaults.toml).

| Tool | Default |
|---|---|
| Node | 26.14.0 |
| aube | 2.11.3 |
| Yarn | 4.19.0 (Berry) |
| Bun | 1.4.5 |
| Rust | 1.100.1 |
| Go | 1.27.4 |
| Terraform | 1.17.3 |
| Python, uv | 3.15.2, 0.13.13 |
| Helm | 4.3.2 |
| Pkl | 0.33.1 |
| Ruby | 4.0.10 |
| PHP, Composer | 8.5.8, 2.10.3 |
| APM | 1.0.0 |
| gh-actions-lock | 0.5.1 |

## Running the tools

[Registry credentials](/guide/private-registries/#private-registries-in-lockfile-tools) · [Refused updates](/troubleshooting/lockfiles/#what-is-refused) · [Lockfile maintenance](/guide/lockfile-maintenance/)

[Tool store](/internals/tools/#the-tool-store) · [Isolation](/internals/tools/#isolation) · [uv and Bundler](/internals/tools/#uv-and-bundler-run-no-repository-or-package-code) · [Process limits](/internals/tools/#process-lifetime-and-output) · [Tool caches](/internals/tools/#tool-caches)
