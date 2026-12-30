---
title: "Count Patchula vs Dependabot"
description: "How Count Patchula compares with Dependabot on hosting, configuration, auto-merge, security updates, lockfiles, and ecosystems, plus a dependabot.yml mapping."
---
Dependabot is built into GitHub and needs nothing hosted. Count Patchula is
self-hosted: an App server, a GitHub Action or the CLI opens pull requests on
GitHub.com, and the CLI updates local checkouts directly.

| | Count Patchula | Dependabot |
|---|---|---|
| Runs as | Self-hosted [App server](/guide/server/), [GitHub Action](/guide/github-actions/) or [CLI](/guide/local/) | Hosted by GitHub |
| Platforms | GitHub.com for PRs; any local checkout via the CLI | GitHub.com and GitHub Enterprise Server |
| Configuration | One typed [`patchula.pkl`](/guide/configuration/); manifests are discovered automatically | `.github/dependabot.yml`, one entry per ecosystem and directory |
| Policy | [Select and apply rules](/guide/rules/) across all managers | Options per ecosystem entry |
| Auto-merge | [`merge = true`](/guide/auto-merge/) in a rule | A GitHub Actions workflow you write |
| Overview | [Dependency dashboard](/guide/dashboard/) issue with checkboxes | Pull requests, alerts and update logs |
| Advisories | [OSV.dev and image publishers' GitHub advisories](/guide/security/), including SBOM checks for pinned images | GitHub Advisory Database; alerts in the Security tab |
| Release-age wait | 24 hours by default ([`waitHours`](/guide/lookup-policy/#the-release-age-wait)) | `cooldown` |
| Lockfile refresh | [Weekly](/guide/lockfile-maintenance/), when a rule turns it on | None |
| Digest pins | Actions and images pinned by default | Existing pins updated; new ones not added |
| License | MIT | Hosted service; `dependabot-core` is open source |

## Where Count Patchula fits better

- **Central policy.** One [rule](/guide/rules/) can set grouping, waits or
  auto-merge across every ecosystem, where Dependabot repeats most options in
  each entry.
- **Broader infrastructure tooling.** [mise](/guide/mise/),
  [Pkl](/ecosystems/pkl/), Flux, Kustomize and
  [GitLab CI and Woodpecker](/ecosystems/ci/) have no Dependabot support.
- **Updates before you push.** `patchula lookup`, `patchula apply` and the
  [TUI](/guide/tui/) work on a local checkout.
- **Many repositories.** One server shares caches and lookups across them. See
  [benchmarks](/benchmarks/) for lookup speed measured against Renovate.

## Where Dependabot fits better

- **Zero setup.** The Count needs a [GitHub App](/server/app/) and a server or
  scheduled workflow.
- **GitHub Enterprise Server.** The Count opens PRs on GitHub.com only.
- **Specific ecosystems.** Bazel, Conda, Deno, Swift, Pub, sbt, Hex, git
  submodules and `requirements.txt` are
  [not supported](/renovate/compatibility/#managers).
- **Security tab integration.** The Count reports advisories on his dashboard
  and in PR bodies.
- **Small setups.** A few repositories with a simple `dependabot.yml` may not
  repay the migration.

## Switching from Dependabot

1. Delete `.github/dependabot.yml` to stop version PRs, and disable
   **Dependabot security updates** in the repository's code security settings
   so both tools do not open the same fix. Dependabot alerts can stay on.
2. Follow [getting started](/getting-started/) and commit a `patchula.pkl`:

   ```pkl
   // patchula.pkl
   amends "PatchulaConfig.pkl"
   ```

3. Map the options you use from the table below, then verify:

   ```sh
   patchula config check .
   patchula run --dry-run owner/repo
   ```

| Dependabot | Count Patchula |
|---|---|
| `package-ecosystem`, `directory`, `directories` | Not needed: each [manager](/guide/managers/) finds its files. Narrow with `managers` and `exclude` |
| `schedule` | `defaults { windows { new Window { cron { ... } } } }` |
| `ignore` with `dependency-name` | `ignore`, with globs and regexes |
| `ignore` with `update-types` or `versions` | A rule matching `updates` with `apply { active = false }`, or `apply { permitted = "semver:..." }` |
| `allow` | `managers`, or a rule setting `apply { active = false }` for everything else |
| `groups`, `multi-ecosystem-groups` | `apply { group = "..." }` |
| `cooldown` | `apply { waitHours = ... }` (default 24) |
| `versioning-strategy` | `apply { versions = "exact" \| "preserve" \| "widen" }` |
| `open-pull-requests-limit` | `prs { concurrent }` (default 10) |
| `rebase-strategy` | `prs { rebase = "conflicts" \| "behind" }` |
| `labels` | Append with `defaults { labels { "bot" } }` or [replace the list in a rule](/guide/rules/#replacing-and-clearing-values) with `apply { labels = new Listing { "frontend" } }` |
| `commit-message` `prefix` | `defaults { commitPrefix = "..." }` or `apply { commitPrefix = "..." }` |
| `registries` | Operator [`registries`](/guide/private-registries/) in the server settings file |
| Auto-merge workflow | `apply { merge = true }` |

The default limit of ten concurrent PRs holds back ordinary updates and
lists them on the dashboard. Updates with [security priority](/guide/security/#which-fixes-get-priority)
bypass the limit. See
[departures from Renovate](/renovate/departures/) for other defaults that
also affect Dependabot users, such as [digest pins](/renovate/departures/#explicit-defaults).
