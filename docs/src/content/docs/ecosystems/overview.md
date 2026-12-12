---
title: "Ecosystem support"
description: "Find the guide for your project or look up which manager reads a file."
---

Choose your ecosystem to see where versions are declared, how the Count finds releases and which lockfiles he can update. A repository can use several managers at once.

| Project | Managers to use in [rules](/guide/rules/) |
|---|---|
| [JavaScript and TypeScript](/ecosystems/javascript/) | `npm`, `bun` |
| [Rust](/ecosystems/rust/) | `cargo` |
| [Go](/ecosystems/go/) | `go` |
| [Python](/ecosystems/python/) | `pyproject` |
| [Containers and Kubernetes](/ecosystems/containers/) | `dockerfile`, `compose`, `kubernetes`, `kustomize`, `flux`, `helm-values` |
| [Helm](/ecosystems/helm/) | `helm` |
| [GitHub Actions](/ecosystems/github-actions/) | `github-actions` |
| [mise](/guide/mise/) | `mise` |
| [Terraform](/ecosystems/terraform/) | `terraform` |
| [Maven and Gradle](/ecosystems/java/) | `maven`, `gradle` |
| [.NET and NuGet](/ecosystems/dotnet/) | `nuget` |
| [Ruby](/ecosystems/ruby/) | `bundler` |
| [PHP](/ecosystems/php/) | `composer` |
| [Pkl](/ecosystems/pkl/) | `pkl` |
| [Nix](/ecosystems/nix/) | `nix` |
| [APM](/ecosystems/apm/) | `apm` |
| [GitLab CI and Woodpecker](/ecosystems/ci/) | `gitlabci`, `gitlabci-include`, `woodpecker` |
| [pre-commit, dev containers and Copier](/ecosystems/developer-tools/) | `pre-commit`, `devcontainer`, `copier` |

## Start with a file

- Find a filename or path pattern in [Managers](/guide/managers/). Use a [custom extractor](/guide/extractors/) for a format the built-in managers miss.
- Check [Sources](/guide/sources/) for the package name and registry the Count queries.
- Look up the [lockfile command](/guide/lockfiles/#tools-by-lockfile) to reproduce a failed update.

If a dependency is missing from the report, [trace it from file discovery to the PR](/troubleshooting/missing-updates/).
