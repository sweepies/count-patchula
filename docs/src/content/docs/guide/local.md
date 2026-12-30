---
title: "Running locally"
description: "Choose a CLI command to list updates, review them, apply them locally or publish them on GitHub."
---

Start in your checkout with a read-only lookup. You need
[the CLI](/installation/) and a [GitHub token](#tokens).

```sh
patchula lookup --default-config
```

He lists updates and explains skips. `--default-config` uses the defaults when
there is no `patchula.pkl`. Without the flag, he [prompts you in a
terminal](/guide/configuration/#where-the-config-lives). For missing results,
[trace a dependency through the report](/troubleshooting/missing-updates/).

## Choose what to change

| Goal | Command | Reads |
|---|---|---|
| List updates in your checkout | `patchula lookup` | Working tree |
| Preview local edits | `patchula apply --dry-run` | Working tree |
| Pick updates one by one | [`patchula tui`](/guide/tui/) | Working tree |
| Write updates locally, then review `git diff` | [`patchula apply`](/guide/apply/) | Working tree |
| Preview PRs with local changes | `patchula run --dry-run --dir .` | Local directory with `patchula.pkl` |
| List updates in a GitHub repository | `patchula lookup acme/my-app` | Default branch |
| Preview PRs on GitHub | `patchula run --dry-run` | Default branch |
| Publish branches and PRs | `patchula run` | Default branch |

Before publishing, push your config changes and check them with
`patchula run --dry-run`. `patchula run` without `--dry-run` writes to GitHub
and needs a [GitHub App installation token](/server/app/) for signed commits.
For ongoing updates, we recommend the [GitHub App server](/guide/server/).

## Working tree or GitHub

Without a repository argument, `run` uses the checkout's `origin` or its only
remote. Use `--all-repos` with `run` or `lookup` to scan every repository the
token can access. To include uncommitted changes, use a working-tree command.
You can narrow `apply` to a particular `--manager` or update `--type`.

Local scans include tracked files and untracked files that Git doesn't
ignore. Outside a checkout the Count reads the directory except for `.git`.
Your `exclude` rules still apply, and lookups still contact registries.
Reports identify the checkout as `local/<directory name>`. For names that
aren't valid repository names the Count uses the SHA-256 of the name instead.

## Tokens

`run` and `lookup` take the first of these that is set and not empty:

1. `PATCHULA_TOKEN`
2. `GITHUB_TOKEN`
3. `GH_TOKEN`
4. the token of a GitHub CLI signed in with `gh auth login`, read with
   `gh auth token --hostname github.com`

For GitHub API access the Count asks `gh` for github.com regardless of its
default host. If `gh` is not installed, is not signed in, fails, or
does not answer within 10 seconds, he carries on without it and the error
names all four sources. The token is never printed or logged.
