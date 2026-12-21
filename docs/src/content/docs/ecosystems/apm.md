---
title: "APM"
description: "Update package references in apm.yml and keep apm.lock.yaml in sync."
---

`apm` reads the Git packages listed under `dependencies.apm` and
`devDependencies.apm` in an [APM](https://microsoft.github.io/apm/) manifest,
`apm.yml` (APM reads no other name, so the Count ignores `apm.yaml`),
written `[host/]owner/repo[/path]#ref`. Packages without a host are on
GitHub and are looked up as GitHub tags; packages on GitLab, Codeberg, Gitea
and Forgejo hosts are looked up as forge tags. A virtual package's path is kept,
and the repository is the first two path segments.

These packages are agent instructions, so the Count treats them like actions.
By default a tag is pinned to its commit, with the tag kept in a comment
(`owner/repo#<sha> # v1.2.0`), and a commit pin with a tag comment is kept
current the same way. The release-age wait applies, and nothing merges by
default. A new tag is written exactly as upstream tagged it, so `v2.0` stays
`v2.0` and never becomes `2.0.0`. Set `defaults { actionDigests = false }`, or a rule with
`digest = false` for `managers { "apm" }`, to keep plain tags.

These entries are skipped:

- an entry with no `#ref`, which the lockfile pins;
- a branch, or a tag that is not a version, such as `#main`;
- a short commit, or a full commit with no tag comment;
- an entry in a flow-style list (`apm: [owner/repo#v1]`), where a tag comment
  would swallow the rest of the list;
- a full URL (`https://`, `ssh://`, `git@`), an object entry (`git:`), a
  registry or marketplace entry;
- a host with no tag source the Count can read, such as Bitbucket or Azure
  DevOps, or a host with a port.

Local paths are not dependencies. MCP and LSP servers are not read.

When `apm.lock.yaml` sits beside `apm.yml`, the Count refreshes it with
`apm install` and commits the files APM deploys; see
[lockfiles](/guide/lockfiles/).

## Regenerating apm.lock.yaml {#lockfile}

APM commits what it deploys: agent files in harness folders such as
`.github/` and `.claude/`, merged MCP and hook configurations such as
`.mcp.json` and `.claude/settings.json`, and its blocks in `.gitignore`. A
pull request that changed only the lock would fail `apm install --frozen` and
`apm audit --ci`, so the Count runs `apm install --no-frozen` for an update
and `apm install --update` for maintenance, as APM recommends for update
bots, and commits the lock with what the install changed.

- **What comes back.** Text files APM changed or removed in the project's own
  directory and its dot-directories. A new file comes back only where the
  repository's `.gitignore` files do not ignore it, so a repository that
  ignores its deployed files gets the lock alone. `apm_modules/` never enters
  the commit. A file another manager reads, such as a workflow or
  `package.json`, is never APM's to change: an install that changes one is
  held. So is one that writes a file that is not text, since the Count
  commits text only, and a new file is committed without its executable bit.
- **Nothing runs.** APM writes hooks, MCP servers and plugins without
  starting them, and lifecycle scripts stay off (`APM_NO_SCRIPTS=1`).
  Because hooks and MCP configurations arrive in the pull request, letting
  `apm` updates merge on their own lets them land unreviewed.
- **The tree it runs in.** APM runs in a tree of its own holding the
  project's files, its dot-directories, the `.gitignore` files above it,
  compiled `AGENTS.md`, `CLAUDE.md` and `GEMINI.md` files below it, and its
  local packages. It has no Git remote, so no organization `apm-policy.yml`
  applies, and APM's generated-file block in `.gitattributes` is not
  refreshed; `apm audit --ci` only warns about that block.
- **Local sources.** A local package, a `git` source, a `replace` target or
  a marketplace source that is a path must name one inside the repository,
  lexically and through no symlink or submodule, or the update is held
  before APM starts.
- **Compiled files.** `apm install` does not recompile `AGENTS.md`,
  `CLAUDE.md` or `GEMINI.md`, and `apm compile` places files by matching the
  project's sources, which the tree does not hold. Where APM compiled one of
  them, an install that changes more than the lock is held; run
  `apm install` and `apm compile` yourself.
- **Edited files.** APM refuses to replace a deployed file that was edited
  by hand, and the install fails with its message.

Git may use the `file` protocol as well as `https` in this run, because APM
clones each package from its own local cache.
