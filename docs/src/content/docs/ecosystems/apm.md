---
title: "APM"
description: "Update package references in apm.yml and keep apm.lock.yaml and the files APM deploys in sync."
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

When `apm.lock.yaml` sits beside `apm.yml`, the Count runs `apm install`
and commits the lock together with the files APM deploys; see
[what the pull request holds](#lockfile).

## Regenerating apm.lock.yaml and the deployed files {#lockfile}

`apm.lock.yaml` records the hash of every file APM deployed, so a lock that
moves without those files fails `apm install --frozen` and `apm audit --ci`.
The Count therefore does what APM asks of an update bot. In the directory of
each `apm.yml` he runs:

1. `apm install --no-frozen` for an update, or `apm install --update` for
   [lockfile maintenance](/guide/lockfile-maintenance/), never with `--force`.
2. `apm compile --check`, and `apm compile` only when the check reports that
   a compiled file APM owns (`AGENTS.md`, `CLAUDE.md` and the like) is out of
   date.

Both run with `APM_NO_SCRIPTS=1`, so no lifecycle script of the project
runs. APM copies what a package ships and starts none of it: no hook, MCP
server or executable. Git may use the `file` protocol as well as `https` in
this run, because APM clones each package from its own local cache.

### What the pull request holds

The commit takes every change `git add` would stage in the project's
directory after the run:

- `apm.lock.yaml`;
- the files APM deployed, updated or removed in agent folders such as
  `.claude/`, `.github/` and `.agents/`, with their executable bit, text or
  not;
- MCP server configurations APM wrote;
- compiled files, when step 2 rewrote them;
- APM's blocks in `.gitignore`, and in the repository root's
  `.gitattributes` when the repository marks deployed files as generated.

A file the repository ignores stays out, as it would for you, and so do
`apm_modules/` and `.apm-local/`. A file APM removed is deleted.

Review these pull requests as you would review code. A package's hooks, MCP
servers and scripts arrive as files in the diff, and your agents run them
once the pull request merges. Nothing merges by default; a rule with
`merge = true` for `managers { "apm" }` requests
[auto-merge](/guide/auto-merge/) for hooks nobody read.

The first pull request after the Count starts committing deployed files can
be large. It brings the repository in line with what `apm install` produces
today: files that were never committed, files a package has since retired,
and a lock rewritten in APM's current format.

### When an update is held

The Count holds the update, with the reason on the dashboard and in the
report, when:

- **A local package is outside the checkout.** A package named by path
  (`./packages/x`, `../x`, an absolute or home path, a `replace` or
  marketplace `source` path) must be a directory inside the repository,
  reached through no symbolic link or submodule. The same goes for the local
  packages a local package names in its own `apm.yml`.
- **APM keeps a deployed file.** APM does not overwrite a deployed file that
  was edited by hand, or one whose local package changed without a new
  `apm install`. The reason quotes the files APM named. Run `apm install`
  yourself and commit the result, or restore the files.
- **A deployed file belongs to another manager.** When the run changes a
  file another manager reads, such as a `package.json` or a workflow that a
  package ships inside a skill, the Count refuses to commit it: his next run
  would treat it as a manifest to update.

### Limits

- APM runs in a work tree of the base commit that holds the project's
  directory and its local packages, not the whole repository, and has no
  Git remote. APM finds an organization's `apm-policy.yml` through the
  remote, so the Count's run applies no organization policy. Enforce it
  where you already do, with `apm audit --ci` on the pull request.
- Symbolic links and submodules are not checked out. A run in which APM
  writes at such a path fails.
- MCP servers named by registry are looked up in the registry the manifest
  chooses, or APM's default.
