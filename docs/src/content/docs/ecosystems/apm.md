---
title: "APM"
description: "Update package references in apm.yml and keep apm.lock.yaml in sync."
---

`apm` reads the Git packages listed under `dependencies.apm` and
`devDependencies.apm` in an [APM](https://microsoft.github.io/apm/) manifest,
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
`apm lock`; see [lockfiles](/guide/lockfiles/).

## Regenerating apm.lock.yaml {#lockfile}

`apm lock` is APM's lock-only mode. It resolves every package and downloads it
into `apm_modules/` to record its commit and content hashes, but it deploys
nothing to agent directories such as `.github/` or `.claude/`, and runs no
package content: no scripts, hooks or MCP servers. Only `apm.lock.yaml` is
kept; `apm_modules/` never enters the commit. Git may use the `file`
protocol as well as `https` in this run, because APM clones each package from
its own local cache. APM reads only `apm.yml`, so a manifest named
`apm.yaml` gets no lockfile refresh.
