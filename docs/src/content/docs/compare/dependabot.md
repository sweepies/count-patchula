---
title: "Count Patchula vs Dependabot"
description: "How Count Patchula compares with GitHub's Dependabot: hosting, configuration, auto-merge, security updates, lockfiles and ecosystems, and how to switch."
---
Dependabot is built into GitHub: it needs no hosting and no App, and you turn
it on in a repository's settings. Count Patchula is a self-hosted dependency
updater: it opens pull requests on GitHub.com from a GitHub App server, a
scheduled GitHub Action or the CLI, and the CLI also updates any local checkout
directly. Both open pull requests that update manifests and lockfiles. They differ in how much you can control and how much you have to run.

## At a glance

| | Count Patchula | Dependabot |
|---|---|---|
| Runs as | Self-hosted [App server](/guide/server/), [GitHub Action](/guide/github-actions/) or [CLI](/guide/local/) | Hosted by GitHub; nothing to run |
| Platforms | GitHub.com for pull requests; any local checkout from the CLI | GitHub.com and GitHub Enterprise Server |
| Configuration | One typed [`patchula.pkl`](/guide/configuration/); manifests are found on their own | `.github/dependabot.yml`, an entry per ecosystem and directory |
| Rules | [Select and apply rules](/guide/rules/) across every manager | Options per ecosystem entry |
| Auto-merge | [`merge = true`](/guide/auto-merge/) in a rule | A GitHub Actions workflow you write |
| Overview | [Dependency dashboard](/guide/dashboard/) issue with checkboxes | Pull requests, alerts and the update logs |
| Advisories | [OSV.dev](/guide/security/), on by default; image rebuilds checked against their SBOMs | GitHub Advisory Database, with Dependabot alerts in the Security tab |
| Release-age wait | 24 hours by default ([`waitHours`](/guide/lookup-policy/#the-release-age-wait)) | `cooldown` |
| Lockfile maintenance | [`lockfiles { refresh = true }`](/guide/lockfile-maintenance/) | None |
| Digest pins | Actions and images pinned by default | Existing pins are updated; new ones are not added |
| Licence | MIT | Hosted service; `dependabot-core` is open source |

## Choose Count Patchula when

- **You want policy in one place.** A rule selects updates by package, manager,
  file, update type or current version and applies a group, a release-age wait,
  a version strategy or auto-merge, across every ecosystem at once. Dependabot
  repeats most options in each ecosystem entry.
- **You want auto-merge without a workflow.** Dependabot leaves merging to a
  GitHub Actions workflow that reads its metadata and calls auto-merge. In Count
  Patchula it is part of the rule, and he uses GitHub's native auto-merge when the
  repository allows it.
- **You use tools Dependabot does not read.** Dependabot's ecosystem list
  doesn't include [mise](/guide/mise/), [Pkl](/ecosystems/pkl/), Flux,
  Kustomize, [GitLab CI or Woodpecker](/ecosystems/ci/). The
  [support overview](/ecosystems/overview/) lists everything Count Patchula reads.
- **You want one view of what's pending.** The dependency dashboard lists
  vulnerabilities by severity, updates held back by release age, schedule or
  PR limits, failed lookups and closed updates, with boxes to act on them.
- **You want lockfiles kept fresh.** Lockfile maintenance refreshes
  transitive dependencies without a manifest change.
- **You want updates before you push.** `patchula lookup`, `patchula apply`
  and the [terminal UI](/guide/tui/) list and apply updates in a local
  checkout. Dependabot only works through pull requests.
- **You run many repositories.** One server looks after every installed
  repository, keeps lockfile tools and caches warm, and looks up each package
  once per batch. See [how it works](/guide/how-it-works/).

## Stay with Dependabot when

- **You want nothing to run.** Dependabot needs no server, App or token. To open
  pull requests, Count Patchula needs a [GitHub App](/server/app/) and either a server or a scheduled
  workflow.
- **You're on GitHub Enterprise Server.** Count Patchula opens pull requests
  on GitHub.com only.
- **You rely on ecosystems Count Patchula doesn't support,** such as Bazel, Conda,
  Deno, Swift, Pub, sbt, Hex, git submodules or `requirements.txt` files.
  The [compatibility matrix](/renovate/compatibility/#managers) lists what's
  missing under Renovate's names.
- **You want alerts in GitHub's Security tab.** Dependabot alerts and security
  updates are part of GitHub's security features. Count Patchula reports advisories
  on his dashboard and in his pull requests instead.
- **Your defaults already suit you.** For a handful of repositories with a
  simple `dependabot.yml`, switching costs more than it gains.

## Switching from Dependabot

1. **Turn Dependabot's pull requests off.** Delete `.github/dependabot.yml` to
   stop version updates, and turn off **Dependabot security updates** in the
   repository's code security settings so the two bots don't open the same
   fix. Dependabot alerts can stay on; they open no pull requests.
2. **Set Count Patchula up.** Follow [getting started](/getting-started/), then
   commit a `patchula.pkl`. An empty one is a reasonable start:

   ```pkl
   // patchula.pkl
   amends "PatchulaConfig.pkl"
   ```

3. **Translate the options you rely on**, using the table below, and check the
   result:

   ```sh
   patchula config check .
   patchula run --dry-run owner/repo
   ```

| Dependabot | Count Patchula |
|---|---|
| `package-ecosystem`, `directory`, `directories` | nothing: every [manager](/guide/managers/) finds its own files. Narrow with `managers` and `exclude` |
| `schedule` | `windows { new Window { cron { ... } } }`, which limit when ordinary updates open |
| `ignore` with `dependency-name` | `ignore`, with globs and regexes |
| `ignore` with `update-types` or `versions` | a rule: `select { updates { "major" } }` with `apply { active = false }`, or `apply { permitted = "semver:..." }` |
| `allow` | `managers`, or a rule with `apply { active = false }` for the rest |
| `groups`, `multi-ecosystem-groups` | `apply { group = "..." }` |
| `cooldown` | `apply { waitHours = ... }`; 24 by default |
| `versioning-strategy` | `apply { versions = "exact" \| "preserve" \| "widen" }` |
| `open-pull-requests-limit` | `prs { concurrent }`; 10 by default |
| `rebase-strategy` | `prs { rebase = "conflicts" \| "behind" }` |
| `labels` | `labels` |
| `commit-message` `prefix` | `commitPrefix` |
| `registries` | operator [`registries`](/guide/private-registries/) in the server's settings file, not the repository config |
| An auto-merge workflow | `apply { merge = true }` |

A first run on a neglected repository opens up to ten ordinary pull requests
and lists the rest on the dashboard. Security fixes aren't held back by that
limit. The [departures from Renovate](/renovate/departures/) cover defaults that
apply to Dependabot users too, such as [exact npm pins](/renovate/departures/#npm-range-edits)
and [digest pins](/renovate/departures/#explicit-defaults).
