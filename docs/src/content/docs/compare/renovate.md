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

- **Large repositories.** Lower run time and memory matter most here. The
  [benchmarks](/benchmarks/) give per-repository results, coverage differences
  and method.
- **Self-hosting at scale.** One server covers multiple installations without an
  enterprise license. See the [server guide](/guide/server/).
- **Strict, explicit config.** Mistakes fail on load with a file and line. The
  cost is rewriting your JSON config in Pkl.
- **Image security.** Besides package advisories, the Count compares the OS
  packages and libraries in pinned images'
  [SBOMs](/guide/security/#container-image-rebuilds).

## Where Renovate fits better

- **Other platforms.** The Count can only
  [update a local checkout](/guide/local/) there.
- **More ecosystems.** Bazel, Deno, Swift, Pub, sbt, Mix, Helmfile, Terragrunt
  and `requirements.txt` are among the
  [unsupported managers](/renovate/compatibility/#managers).
- **Shared presets and escape hatches.** See
  [things that do not carry over](/renovate/migrating/#things-that-do-not-carry-over).
- **Managed hosting.** Mend runs a hosted app.

To set up the App server, see [getting started](/getting-started/). To
translate an existing `renovate.json`, see [migrating a config](/renovate/migrating/).
