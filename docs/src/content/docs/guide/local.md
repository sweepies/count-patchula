---
title: "Running locally"
description: "Scan a checkout, preview the diff and decide whether to apply updates locally or publish them on GitHub."
---

Start in your checkout. These two commands leave your files unchanged.

```sh
patchula lookup
patchula apply --dry-run
```

The first lists updates and explains skips. The second shows the changes that `apply` can write. If this is your first run, see [how the Count finds your config](/guide/configuration/#where-the-config-lives).

If authentication fails, [check the token order](#tokens). For missing results, [trace a dependency through the report](/troubleshooting/missing-updates/).

## Choose what to change

- To review individual updates, open [the terminal UI](/guide/tui/) with `patchula tui`.
- To write the changes locally, run [`patchula apply`](/guide/apply/), then review `git diff`. Use `--manager` or `--type` to narrow the selection.
- To see the PRs a local policy change would produce, use `patchula run --dry-run --dir .` from a directory containing `patchula.pkl`.

Before publishing, push any config changes and run `patchula run --dry-run` to check the default branch. Running `patchula run` without `--dry-run` writes to GitHub.

## Working tree or GitHub

| Command | Files read | Where changes go |
|---|---|---|
| `patchula lookup` | Current working tree | Report only |
| `patchula apply` or `patchula tui` | Current working tree | Local files |
| `patchula lookup acme/my-app` | Default branch on GitHub | Report only |
| `patchula run` | Default branch of the checkout’s GitHub repository | GitHub |
| `patchula run --dry-run` | Same GitHub branch as `run` | Preview only |
| `patchula run --dry-run --dir .` | Local directory with `patchula.pkl` | Preview only |

Without a repository argument, `run` uses the checkout’s `origin` or its only
remote. To include uncommitted changes, use a working-tree command. For
`lookup`, [`apply`](/guide/apply/) and [`tui`](/guide/tui/), see
[local config discovery](/guide/configuration/#where-the-config-lives) if you
haven’t created a config yet.

Local scans include tracked files and untracked files that Git doesn’t
ignore. Outside a checkout the Count reads the directory except for `.git`.
Your `exclude` rules still apply, and lookups still contact registries.
Reports identify the checkout as `local/<directory name>`. For names that
aren’t valid repository names the Count uses the SHA-256 of the name instead.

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
