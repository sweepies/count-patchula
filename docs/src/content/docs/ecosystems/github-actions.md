---
title: "GitHub Actions dependencies"
description: "Update workflow and action references, tool inputs and actions.lock on GitHub, Forgejo and Gitea."
---

To schedule the Count in a workflow, see [Run with GitHub Actions](/guide/github-actions/). This page covers the dependencies he updates inside workflows.

Workflow steps, reusable workflows, job containers, services and composite
action steps, found through the file's YAML structure. `run:` text, even a
line in it that looks like a step, expressions and local `./` actions are
ignored.
Actions and images are pinned to digests by default, keeping the version in a
comment. A SHA pin with a version comment (`@8e5e7e5... # v4.2.2`) upgrades
both. The pin is named by the tag its commit carries in the action's tag
catalog, not by the comment's text: a comment may leave out or add the `v`
(`# 7.0.6` on the commit of `v7.0.6`, `# v2.40.0` on that of `2.40.0`), and an
annotated tag counts as the commit it points to. An update writes the comment
the way the pin spells it (`# 7.0.7`). When the commit carries another release
than the comment names (`v7.0.8` under `# v7.0.6`), the comment is stale: the
pin is that release, the next update rewrites the comment, and a warning says
so; if that release's tag moves, the pin follows it and the comment is
rewritten then. When the comment's tag points at another commit and no version
tag at the pin's own, the tag has moved, and the pin moves to it. A comment that names no
tag, on a commit no version tag points at, leaves the pin put with a warning.
A pin without a comment is named by the version tags pointing at its commit,
the most specific when several do (`v4.2.2` over `v4.2` and `v4`), and
upgrades the same way, gaining the comment. When the tags there name it in
different forms, such as `v4.2.2` and `2024.06.01`, the form most of the
repository's tags have wins, since that is the scheme it releases under; when
no form leads, the pin stays put with a warning. A commit no version tag points
at, such as a branch commit, stays put with a warning. Branch refs keep the
branch and only refresh the digest.
An action in a subdirectory of a monorepo
(`owner/repo/actions/deploy@8e5e7e5...`) is often released under tags
prefixed with its directory's name (`deploy/v1.3.1`), as release-please and
changesets tag each package. When the pin's commit carries such a tag, or
carries no version tag and the comment names one, the action follows its own
tags and only those: `deploy/v1.3.2`, never the repository's `v2.0.0` or
another action's tags. The comment keeps its form, `# v1.3.1` becoming
`# v1.3.2` and `# deploy/v1.3.1` becoming `# deploy/v1.3.2`; a pin without
a comment gains the whole tag. A comment with a prefix the repository has no
tags under (`# ghost/v1.3.1`) is stale: the pin follows the tag its commit
carries, with a warning, and the next update drops the prefix. A ref written as such a tag without a pin
(`@deploy/v1.3.1`) is read as a branch: it is pinned with the tag as its
comment, and then follows its tags.
A short tag such as `v4` keeps its precision when it moves to a release
(`v5`), but a prerelease target is written whole (`v5.0.0-rc.1`), since no
short alias points at it.
Hosted runner labels in `runs-on`, such as `ubuntu-24.04`, upgrade within
their OS and architecture family; `ubuntu-latest` floats and is left alone.
A ref, image or runner label reached through a YAML alias is one dependency,
edited at its anchor; an anchor whose aliases use it with different meanings,
such as a reusable workflow and a step, is skipped with the reason. One inside
a flow collection (`- {uses: actions/checkout@v4}`) is edited in place, and a
pin there gains no version comment, which would swallow the closing bracket;
the tag at its commit names it on the next run.

## Tool versions in action inputs {#version-inputs}

The Count reads no action's inputs: what an input means is up to each action,
so a tool version written into the `with:` of a step or a reusable workflow
call is never updated. Each one he
finds, any `version` input or one ending in `-version` or `_version` with a
literal value, is listed as skipped with what to do instead. Keep the version
in `.tool-versions` (or the tool's own file, such as `.nvmrc` or `go.mod`) and
point the action's version-file input at it; the `mise` and other managers keep
that file current:

```yaml
- uses: actions/setup-node@v6
  with:
    node-version-file: .tool-versions
```

Most setup actions take such an input, usually named after the version input
with `-file` added (`node-version-file`, `go-version-file`, `version-file`). An
action with none needs support for `.tool-versions` from its maintainers, or a
[custom extractor](/guide/extractors/) for the input; an
input an extractor reads is not listed as skipped. Better still, install the
tools with mise, so `mise.lock` pins each one by checksum too.

An input whose value reads the job's build matrix, such as
`node-version: ${{ matrix.node }}` (or `matrix.node || '22'`, or
`matrix['node']`), is listed through the matrix: each literal entry of
`strategy.matrix.node`, and each `include` entry that sets `node`, is skipped
at its own line, once even when jobs share the list through a YAML anchor. A
custom extractor can track them; a matrix of one version is better kept in a
version file. An expression that reads no matrix key, and a matrix built by
one (`${{ fromJSON(...) }}`), is not listed.

## actions.lock {#actions-lock}

A repository keeping `.github/workflows/actions.lock` (made by `gh
actions-lock`) gets it regenerated in the same commit as an update to an
action in a workflow the lockfile lists; if it cannot be regenerated, the
update is held with the reason rather than opening a PR whose lock would be
stale. [Lockfile maintenance](/guide/lockfile-maintenance/) also
relocks the refs that moved upstream in the workflows it lists. The Count
never adds a workflow or an action to the lockfile, and repositories without
the file — and workflows it does not list — are unchanged. In a listed workflow he adds no new step-level SHA pin, since
the lockfile is the pin; an existing pin still upgrades, and reusable
workflows still pin. See
[the lockfile run](#lockfile) for how the tool is
invoked and [the departure](/renovate/departures/#actions-lock-pinning) for
why pinning differs there.

## Forgejo and Gitea Actions

Workflows in `.forgejo/workflows/` and `.gitea/workflows/` at the repository
root are read the same way, by the same `github-actions` manager, and pinned
and updated the same way. An action can be named by URL there, such as
`https://code.forgejo.org/actions/setup-forgejo@v3`. A URL on `github.com` is
looked up as GitHub tags; a URL on a Gitea or Forgejo host is looked up as
`forge-tags` on that host, and the Count keeps the URL when he rewrites the
ref. Hosts are recognised by name: `codeberg.org`, `gitea.com`, and hosts
with a `gitea` or `forgejo` label such as `code.forgejo.org` or
`git.forgejo.example.com`. Actions on other hosts are skipped.

A bare `owner/repo` ref is resolved by the runner against the instance's
default action host, which only the instance's `app.ini` knows. The Count
uses each project's documented default:

| File | Bare `owner/repo` looked up on |
|---|---|
| `.github/workflows/`, `.gitea/workflows/`, `action.yml` | GitHub, Gitea's default (`DEFAULT_ACTIONS_URL = github`) |
| `.forgejo/workflows/`, `.forgejo/**/action.yml` | `data.forgejo.org`, Forgejo's default |

If your instance changes `DEFAULT_ACTIONS_URL`, write the actions it should
not resolve this way as URLs. That is what Forgejo recommends anyway. Forge
digests come from the host's tag list, so only tag refs are pinned there:
a branch ref such as `@main` on a forge is left alone. Runner labels in
`.forgejo/` and `.gitea/` workflows name the instance's own runners, so they
are not updated.

## Verifying actions.lock with gh-actions-lock {#lockfile}

The Count keeps the existing coverage of `.github/workflows/actions.lock`.
`--no-onboard` prevents adding workflows and actions. `--no-narrow` preserves
the way refs are written, including SHA pins.

| What changed | What gets relocked |
|---|---|
| Workflow already in the lock | That workflow |
| Unlisted workflow or local `./` composite | No lock change |
| Same-repository `$/<dir>` composite | Every listed workflow that reaches it, including nested calls |
| Reusable workflow at `jobs.<id>.uses` | Outside the tool’s step-level coverage |

An unreadable workflow or composite can make the caller set unknown.
The Count holds the affected update. Symlinked workflow and action files
stay out of the tool’s checkout. A private action needs a token that can
read it. Rate limits and outages make the update wait.

The tool receives `GH_TOKEN`, `GH_HOST` and `GH_REPO` for github.com.
The App server supplies a scoped installation token. CLI and Action runs
use their run token. Neither `gh` nor `git` is on the tool’s `PATH`.

### How verification works

1. Run the offline `--verify-local` check over the same workflows.
2. Check every covered step’s `uses:` under its workflow, using lowercase
   owner and repository without the subpath. A pinned SHA must match the
   recorded commit.
3. Run `--no-fix` online to check action manifests at their locked commits.
   An omitted composite dependency blocks publication. Only `actions.lock`
   may change.

### Refreshing moved refs

[Maintenance](/guide/lockfile-maintenance/) runs `--relock` across the whole
workflow directory. Floating refs and moved tags advance only when the old
commit is in the new history. There’s no age cutoff. The PR lists the old
and new commits under each affected workflow.

A broken ref or invalid file can stop this pass even in an unlisted workflow.
If a listed workflow uses a new action, run `gh actions-lock` to add it
first. Maintenance removes deleted workflows and deletes the lock when
the last listed workflow disappears. The remaining coverage must match
the surviving listed workflows and pass both verification steps.
