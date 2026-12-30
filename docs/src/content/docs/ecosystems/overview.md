---
title: "Ecosystem support"
description: "Find the guide for your project or look up which manager reads a file."
---

Choose your ecosystem to see where versions are declared, how the Count finds releases and which lockfiles he can update. A repository can use several managers at once.

| Project | Managers for [rules](/guide/rules/) | Watch for |
|---|---|---|
| [JavaScript and TypeScript](/ecosystems/javascript/) | `npm`, `bun` | Binary `bun.lockb` holds updates. Switch to text `bun.lock`. |
| [Rust](/ecosystems/rust/) | `cargo` | `path` and `git` dependencies are not looked up, even with a `version`. |
| [Go](/ecosystems/go/) | `go` | Private module paths are still sent to `proxy.golang.org`. |
| [Python](/ecosystems/python/) | `pyproject` | `poetry.lock` is not regenerated and `requirements.txt` is not read. |
| [Containers and Kubernetes](/ecosystems/containers/) | `dockerfile`, `compose`, `kubernetes`, `kustomize`, `flux`, `helm-values` | Image tags have no release-age wait. Compose services with `build` are skipped. |
| [Helm](/ecosystems/helm/) | `helm` | Committed chart archives under `charts/` hold updates. |
| [GitHub Actions](/ecosystems/github-actions/) | `github-actions` | Tool versions in inputs such as `node-version` are not updated. |
| [mise](/guide/mise/) | `mise` | Local configs such as `mise.local.toml` are not read. |
| [Terraform](/ecosystems/terraform/) | `terraform` | Git module sources are not updated. |
| [Maven and Gradle](/ecosystems/java/) | `maven`, `gradle` | One unsupported repository fails every lookup for that build system. |
| [.NET and NuGet](/ecosystems/dotnet/) | `nuget` | Updates that would move `packages.lock.json` are skipped. |
| [Ruby](/ecosystems/ruby/) | `bundler` | Gems without a requirement move only through lockfile maintenance. |
| [PHP](/ecosystems/php/) | `composer` | VCS repositories are not read. |
| [Pkl](/ecosystems/pkl/) | `pkl` | Local `PklProject` dependencies are not followed. |
| [Nix](/ecosystems/nix/) | `nix` | `flake.lock` can't be regenerated on macOS. |
| [APM](/ecosystems/apm/) | `apm` | Entries without a `#ref` and branch refs are skipped. |
| [GitLab CI and Woodpecker](/ecosystems/ci/) | `gitlabci`, `gitlabci-include`, `woodpecker` | Images built from variables are skipped. |
| [pre-commit, dev containers and Copier](/ecosystems/developer-tools/) | `pre-commit`, `devcontainer`, `copier` | Newer Copier templates are only reported. |

## Start with a file

- Find a filename or path pattern in [Managers](/guide/managers/). Use a [custom extractor](/guide/extractors/) for a format the built-in managers miss.
- Check [Sources](/guide/sources/) for the package name and registry the Count queries.
- Look up the [lockfile command](/guide/lockfiles/#tools-by-lockfile) to reproduce a failed update.

If a dependency is missing from the report, [trace it from file discovery to the PR](/troubleshooting/missing-updates/).
