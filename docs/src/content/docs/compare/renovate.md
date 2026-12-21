---
title: "Count Patchula vs Renovate"
description: "How Count Patchula compares with Renovate: speed, the self-hosted server, configuration, security updates, platforms and ecosystems, and where to go next."
---
Renovate is the most complete dependency updater: it runs on most Git
platforms and reads over a hundred kinds of files. Count Patchula is a
dependency updater written in Rust that does less but does it fast, with typed
configuration. It opens pull requests on GitHub.com from a free self-hosted
server, a GitHub Action or the CLI, and the CLI also updates any local checkout
directly. This page
helps you choose. The [compatibility matrix](/renovate/compatibility/),
[departures](/renovate/departures/) and [migration guide](/renovate/migrating/)
have the details.

## At a glance

| | Count Patchula | Renovate |
|---|---|---|
| Speed | [31× faster cold, 61× warm](/benchmarks/) on six large repositories | Baseline |
| Memory | 257 MB peak on `grafana/grafana` | 4.1 GB |
| Platforms | GitHub.com for pull requests; any local checkout from the [CLI](/guide/local/) | GitHub, GitLab, Bitbucket, Azure DevOps, Gitea, Forgejo and more |
| Ecosystems | [Over 30](/ecosystems/overview/) | Over a hundred managers |
| Configuration | Pkl, with a typed schema; unknown fields are errors | JSON or JSON5, with presets |
| Defaults | Explicit in the schema | Mostly from presets such as `config:recommended` |
| Advisories | [OSV.dev](/guide/security/), on by default | Dependabot alerts, through `vulnerabilityAlerts` |
| Release-age wait | 24 hours by default | `minimumReleaseAge` |
| Webhook server | Part of the MIT-licensed binary | Free but not open source |
| Reporting API, worker scaling | [Included](/server/api/) | Paid Enterprise Edition |
| Hosted option | None; self-host the [server](/guide/server/) or use the [Action](/guide/github-actions/) | Mend's hosted app |
| Licence | MIT | AGPL-3.0 |

## Choose Count Patchula when

- **Runs take too long or use too much memory.** One native binary looks up
  `grafana/grafana` cold in 10.5 seconds and 257 MB, against Renovate's 955
  seconds and 4.1 GB. Warm runs skip unchanged work through validators and
  receipts. See the [benchmarks](/benchmarks/).
- **You want a server without an enterprise licence.** The
  [GitHub App server](/guide/server/) handles webhooks, scheduled sweeps,
  several installations, a priority queue for dashboard clicks and a
  [JSON API](/server/api/) for dashboards, all in the same MIT-licensed binary.
- **You want configuration you can check.** A `patchula.pkl` is validated
  against a published schema when it loads, with a file and line for every
  mistake, and every default is visible in the schema rather than inherited
  from a preset.
- **You want security fixes without Dependabot.** Every dependency with an
  exact version is checked against OSV.dev. A fix skips the release-age wait,
  schedule windows and PR limits, and container images are checked for fixed OS
  packages through their SBOMs.
- **You want updates from your terminal.** `patchula lookup`, `patchula apply`
  and the [terminal UI](/guide/tui/) work on any checkout, with no bot and no
  platform.
- **You're on GitHub.com and your ecosystems are covered.** Check the
  [compatibility matrix](/renovate/compatibility/) first.

## Stay with Renovate when

- **You want pull requests outside GitHub.com.** On GitLab, Bitbucket, Azure
  DevOps, Gitea, Forgejo or GitHub Enterprise Server, Count Patchula can
  [update a local checkout](/guide/local/) but can't open pull requests.
- **You depend on a manager Count Patchula doesn't have,** such as Bazel, Deno,
  Swift, Pub, sbt, Mix, Helmfile, Terragrunt or `requirements.txt` files.
  The [unsupported managers](/renovate/compatibility/#managers) are listed
  under Renovate's names.
- **You share presets across many organisations,** or rely on
  `postUpgradeTasks`, replacement PRs or config migration. See
  [things that don't carry over](/renovate/migrating/#things-that-do-not-carry-over).
- **You want someone else to host it.** Mend runs a hosted Renovate app; Count
  Patchula has no hosted service.

## Next steps

- [Compatibility matrix](/renovate/compatibility/): every Renovate manager,
  datasource, versioning scheme and option, and its equivalent.
- [Migrating a config](/renovate/migrating/): translate a `renovate.json`
  into a `patchula.pkl`, option by option.
- [Departures from Renovate](/renovate/departures/): the defaults and
  behaviour a Renovate user would trip over.
- [Getting started](/getting-started/): set up the App server.
