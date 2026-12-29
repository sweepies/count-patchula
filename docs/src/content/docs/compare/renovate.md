---
title: "Count Patchula vs Renovate"
description: "How Count Patchula compares with Renovate on speed, hosting, configuration, security updates, platforms, and ecosystem coverage."
---
Renovate runs on most Git platforms and supports over a hundred managers.
Count Patchula is smaller and faster: a Rust binary with Pkl configuration
and an MIT-licensed GitHub App server. It opens pull requests on GitHub.com
via the server, a GitHub Action or the CLI, and updates local checkouts
directly through the CLI.

For details, see the [compatibility matrix](/renovate/compatibility/),
[departures](/renovate/departures/) and [migration guide](/renovate/migrating/).

| | Count Patchula | Renovate |
|---|---|---|
| Speed | [31.7× faster cold, 61.7× warm](/benchmarks/) across six large repos | Baseline |
| Memory | 257 MB peak on `grafana/grafana` (10.5 s cold) | 4.1 GB (955 s cold) |
| Platforms | GitHub.com for PRs; any local checkout via the [CLI](/guide/local/) | GitHub, GitLab, Bitbucket, Azure DevOps, Gitea, Forgejo and more |
| Managers | 30 ([overview](/ecosystems/overview/)) | Over a hundred |
| Configuration | Pkl with a typed schema; unknown fields are errors | JSON or JSON5 with presets |
| Defaults | Explicit in the schema | Mostly from presets like `config:recommended` |
| Advisories | [OSV.dev and image publishers' GitHub advisories](/guide/security/), on by default | Dependabot alerts via `vulnerabilityAlerts` |
| Release-age wait | 24 hours by default | `minimumReleaseAge` (off by default) |
| Webhook server | Included in the MIT binary | Free, closed source |
| Reporting API and scaling | [Included](/server/api/) | Paid Enterprise Edition |
| Hosted service | None; self-host the [server](/guide/server/) or run the [Action](/guide/github-actions/) | Mend's hosted app |
| License | MIT | AGPL-3.0 |

## Where Count Patchula fits better

- **Speed and memory.** On `grafana/grafana`, a cold lookup takes 10.5 s and
  257 MB peak RSS instead of Renovate's 955 s and 4.1 GB. Warm runs skip
  unchanged work using validators and receipts. See [benchmarks](/benchmarks/).
- **Self-hosted server without an enterprise license.** One MIT binary runs
  the [GitHub App server](/guide/server/): webhooks, scheduled sweeps,
  multiple installations, a priority queue for dashboard clicks and a
  [JSON API](/server/api/).
- **Typed configuration.** `patchula.pkl` validates against a published schema
  on load, reports errors with file and line, and keeps every default visible
  instead of buried in a preset.
- **Built-in advisory checks.** The Count checks exact versions on supported
  public registries against OSV.dev. He also checks image releases against
  the publisher's advisories and compares the OS packages and libraries in
  pinned images' SBOMs. [Security priority](/guide/security/#which-fixes-get-priority)
  lets qualifying fixes bypass ordinary waits, schedules and PR limits.
- **Local updates from the terminal.** `patchula lookup`, `patchula apply` and
  the [TUI](/guide/tui/) work against any local checkout with no server or
  platform required.

## Where Renovate fits better

- **Pull requests outside GitHub.com.** On GitLab, Bitbucket, Azure DevOps,
  Gitea, Forgejo or GitHub Enterprise Server, Count Patchula can
  [update a local checkout](/guide/local/) but cannot open PRs.
- **Wider manager coverage.** Bazel, Deno, Swift, Pub, sbt, Mix, Helmfile,
  Terragrunt and `requirements.txt` are not supported. See the full list of
  [unsupported managers](/renovate/compatibility/#managers).
- **Shared presets and escape hatches.** Count Patchula has no remote presets,
  `postUpgradeTasks`, replacement PRs or automatic config migration. See
  [things that do not carry over](/renovate/migrating/#things-that-do-not-carry-over).
- **Managed hosting.** Mend runs a hosted Renovate app; Count Patchula is
  self-hosted only.

To set up the App server, see [getting started](/getting-started/). To
translate an existing `renovate.json`, see [migrating a config](/renovate/migrating/).
