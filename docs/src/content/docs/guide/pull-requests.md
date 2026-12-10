---
title: "Branches and PRs"
description: "Branch names, commits and PR bodies, what the Count owns in a description, closing PRs, limits, holds and repeat runs."
---
Each update gets a branch, a single commit and a pull request. The Count owns
what he creates and leaves everything else alone.

## Branch names

Branches start with `prs.branch` (`patchula/` by default) and name the
dependency and the line it moves along:

| Update | Branch |
|---|---|
| a dependency on its 4.x line | `patchula/hono-4.x` |
| a container variant | `patchula/python-3.x-slim` |
| a group | `patchula/eslint`, and `patchula/major-eslint` for its majors |
| a [Pkl package's repository](/guide/managers/#pkl-packages-move-with-their-repositorys-other-dependencies) | `patchula/jdx-hk`, and `patchula/major-jdx-hk` for its majors |
| new pins and digests | `patchula/pin-dependencies` |
| lockfile maintenance | `patchula/lock-file-maintenance` |
| the batch | `patchula/batch` |

Registry-qualified packages use the package name, not the registry URL, so a
Helm chart from `https://stefanprodan.github.io/podinfo` gets
`patchula/podinfo-6.x`. When two managers produce the same name, the manager is
added to tell them apart. Names that still match, because they differ only in
case or punctuation (`github.com/Sirupsen/logrus` and
`github.com/sirupsen/logrus`, or groups `Linters` and `linters`), each get a
short hash of what the branch updates, such as
`patchula/go-go-github-com-sirupsen-logrus-1.x-3f2a9c01`. The hash stays
the same from run to run.

A member that refers to a [root
entry](/guide/managers/#declarations-kept-at-a-root), such as a Cargo
`workspace = true` or a `catalog:` specifier, has no branch of its own: it
moves on the root entry's branch, so several members on one entry make one
update, not one each.

`prs.branch` may be at most 200 characters, so every branch name stays within
Git's limits; a longer prefix is refused when the config loads.

## The commit

Every branch holds exactly one commit on top of its base, created through the
GitHub API so GitHub signs it. Updating a branch replaces that commit. Writes
use an atomic ref lease on the branch, so a concurrent push makes the write
fail instead of overwriting someone's work. The base is checked when it is
read, not leased: a base that moves in between leaves the branch behind, and
the next run treats it like any other moved base, by your `rebase` setting
below. A branch carrying commits that are not the Count's own verified
commits is [tainted](#tainted-branches): he will not rebase it, update it,
close its PR or delete it.

`rebase = "conflicts"` (the default) leaves a branch on an older base while it
still applies cleanly. `"behind"` rebases whenever the base moves. Branches with
regenerated lockfiles are rebuilt whenever the base changes, since a moved base
can change what the tool resolves.

### The rebasing banner

While a rebuild takes long enough to notice, the PR description says so. A
note at the top of the Count's part of the description, with a small animated
image, reads "The Count is sinking his teeth into this branch", says what he is
doing and asks you to hold off merging until he is done:

- re-checking the PR against its base, once its re-check box is ticked;
- rebuilding the branch on its base and regenerating its lockfiles, when a
  rebuild runs the lockfile tools.

GitHub's "edited" note on the description says how long ago it went up. A
plain rebuild without either of those writes no banner: the description is
written once, at the end, as before. The banner is a write like any other and
counts against the Count's [write pacing](/internals/github-client/#writes),
so a slow rebuild costs one extra description write when its result
rewrites the description anyway, and two when it would otherwise have left
the description alone.

The rewrite that ends the rebuild takes the banner down. If the rebuild fails
or is held, the banner comes down and the PR keeps its usual description, with
the reason on the dashboard and in the report. If the run fails before it
rebuilds anything, the banner comes down and a ticked re-check box stays
ticked for the next run. When the Count closes a PR, as obsolete or moved to
the batch, the closed description carries no banner, and a PR someone closes
or merges mid-rebuild loses its banner in one more description write,
whether this run put the banner up or the server did.

A banner the Count could not take down fails the repository's run rather
than passing as a warning, so the next run, or the server's retry, tries
again; the server's scheduled sweep runs the repository in full rather than
skipping it on an earlier run's answer. That holds for a run killed partway
through too: before the first banner goes up, the run forgets the earlier
answer the sweep would have skipped the repository with. A run that stops partway through leaves the banner up only until the
next run, which rewrites that PR's description even when nothing else in it
changed; the other PRs in the repository still settle from their records.

The image comes from this repository on `raw.githubusercontent.com`, pinned to
the release that wrote the banner, so old PRs keep showing theirs. Where
GitHub can't load it, such as on GitHub Enterprise Server without access to
github.com or offline, the alt text "🦷 rebasing…" stands in for it.

### Tainted branches

A branch is tainted when someone else has taken it from the Count:

- it carries commits that are not his own verified commits, such as a push
  from a person or another bot;
- its tip was replaced, so it no longer records a base he wrote, or records
  one that is not a commit in the repository.

He stops updating, rebasing and closing a tainted branch's PR, and never
deletes the branch. He says so once, in a caution callout at the top of his
part of the PR description: the branch is tainted, why, and how to hand it
back. The rest of his part stays as it is on GitHub, since the branch no
longer holds what he would render, and text outside his part is kept as
always. The callout records the branch head he found tainted, and a later
run writes the description again only when the reason or that head
changes, so repeat runs on a branch that stays tainted write nothing. A
tainted branch with no open PR gets no callout.

An update that is no longer needed normally has its PR
[closed](#closing-a-pr). When its branch is tainted, the PR stays open
instead, with a callout saying the update is no longer needed but he won't
close it.

The callout ends in a box. To hand the branch back, tick **Take this branch
back**: his next run rebuilds the branch from scratch as one commit of his
own on the base, and every commit on it that isn't his is discarded. Under
[the server](/guide/server/) the tick starts that run straight away. The
tick counts only for the head the callout names. The ref update is leased
on that head, so a push after the tick, before the run or during it, makes
the rewrite fail rather than be lost: the branch keeps the push, and the
callout goes up again for the new head with its box clear. He also reads
the description again right before the ref moves, so unticking the box
until then stops the rewrite. The rewrite
renders his part of the description afresh, without the callout or its
box. A ticked box on a branch that is his again does nothing, and his next
write of the description drops it with the callout.

You can also remove the commits that aren't his yourself; the next run
treats the branch as his again, and his next write of the description drops
the callout. Closing the PR yourself works like closing any update PR: the
update is suppressed until a newer version. Deleting the branch closes its
PR too.

On an update no longer needed, the box reads **Close this PR anyway**
instead, and its tick never rebuilds the branch, even if the update is
wanted again later. Ticking it has him close the PR as he closes any obsolete one,
leasing on the head the callout names, and leave the branch with its
commits as they are: no plan wants the branch, so rebuilding it would
discard someone's work only to close the PR, and he never deletes a branch
that isn't wholly his. Delete the branch yourself once you no longer need
those commits. Removing the commits that aren't his also lets him close the
PR and delete the branch on his own.

A tainted branch is not a failure. The report lists the branch and its PR as
`tainted` with the reason, the repository's run still completes, and the
server records no failure, so a [quiet sweep](/guide/server/#quiet-sweeps) can
skip the repository once the callout is up. A branch he leaves alone for
another reason, such as another account's PR open on it or a list of the
repository's pull requests that did not read in full, is `protected` and
still fails the run.

## The PR

The title and commit message are
`<commitPrefix> update <dependency> to <version>`, or
`<commitPrefix> pin dependencies` for pin branches. `commitPrefix` is
`chore(deps):` by default and `fix(deps):` for an update that fixes an
advisory.

Everything needed to decide on the PR is visible without expanding anything;
longer material is collapsed. From the top, the body holds:

- any [tooling warnings](/guide/auto-merge/#tooling-warnings) for a PR set to
  merge itself;
- for a security fix, one line saying how many known vulnerabilities it fixes,
  their severities and the packages they are in. For a pinned image's new
  digest, the same line for what the Count found comparing its old and new
  SBOMs, a warning when he can't tell whether the rebuild fixes anything
  (unless you silenced it with `security.quietImages`), or a note when he
  couldn't read an SBOM on this run (see
  [container image rebuilds](/guide/security/#container-image-rebuilds));
- a table of every update on the branch: the package, linked to its source
  repository; the version change, linked to the compare view; the update type
  (and `security` for a fix); and the files. Updates that move one package
  from the same version to the same target share a row that lists each file.
  A package whose source is private, unresolved or past the eight release-note
  fetches a body makes is shown without links;
- the advisories fixed, collapsed into a table sorted by severity with the
  version each is fixed in;
- any `bodyNotes` you configured;
- the release notes, collapsed into one block per package (see
  [release notes](/guide/release-notes/#how-notes-are-rendered));
- on the batch PR, the collapsed list of updates it carries, each with a box
  that sends it back to its own PR;
- a footer saying the Count opened the PR, then the checkboxes.

The checkboxes are:

- re-check, which forces the branch through verification and regeneration on
  the next run, or straight away under the [server](/guide/server/). Either
  way the [rebasing banner](#the-rebasing-banner) shows while it runs: the
  server puts it up as soon as the tick arrives, and a CLI or GitHub Action
  run puts it up when it reaches the PR;
- add to the batch, which moves the update into the [batch PR](/guide/batch/).

The Count reads hidden markers, not visible text, so editing the wording does
not confuse him. Labels come from `labels`, `dependencies` by default.

### What the Count owns in the description

The Count owns the part of the description between his start marker
(`<!-- patchula-begin -->`, the first line he writes) and his ownership marker
(`<!-- patchula:… -->`, the last). The rest of the description is left alone: a
person's note above it, or a block that a summary or linking tool added or
rewrote in place, before or after. Whenever he writes the body he keeps that
text exactly as it is on GitHub at that moment. When nothing he renders has
changed he doesn't write the body at all, whatever else it holds, so repeated
runs leave it as it is. The exceptions are a [rebasing
banner](#the-rebasing-banner) still up, and a [tainted
callout](#tainted-branches) once the branch is his again: either always
counts as a change.

If someone or something edits text *inside* his part, his next rewrite wins for
that part. Descriptions written before the start marker existed are his from
their first byte, once.

The body limit is GitHub's 65,536 characters. His part stays under 32,000
bytes, so about 30,000 bytes of other text fit beside it. Past 65,000 bytes in
all, the Count drops the text around his part rather than fail.

Advisory summaries, batch item titles and release-note prose are made inert:
mentions get a zero-width joiner, and links to GitHub issues go through
`redirect.github.com`. Package names in the table and your `bodyNotes` stay
exactly as they are.

## Closing a PR

Close an update PR without merging and the Count takes the hint: that target is
suppressed, and a new PR only appears when a newer version is available. Reopen
it to undo. Suppression belongs to the PR's branch: a closed PR for the same
update on any other branch is ignored, so closing one group's PR
leaves the same update on another group's branch alone. Renaming a group
starts its branch afresh, and changing `prs.branch` does the same for every
branch, so updates closed before the change can come back once. The [dashboard](/guide/dashboard/) lists closed targets with a box to
recreate one.

When an update is no longer needed (merged elsewhere, dependency removed,
target superseded), its branch and PR are closed and deleted, with a lease on
the branch head so nothing unfamiliar is lost. A PR whose branch is
[tainted](#tainted-branches) stays open and says why. Cleanup waits for the next run
if the default branch moved since it was read. A PR, and its branch, stays
open in a run where something it depends on is uncertain:

- its package's lookup failed or warned, such as a private registry that
  answered 401 or stale data after rate limiting;
- a file in its file's directory or a directory above it failed to parse or
  could not be read, so a file that failed to parse never makes its updates
  look obsolete;
- every lookup of its source is uncertain, such as npm behind an `.npmrc`
  registry that needs an environment variable, or every Gradle dependency
  whose version is a variable when a Gradle script or `gradle.properties`
  could not be read, or a Gradle script could not be parsed, or every mise tool when a mise config that may include
  task files could not be read or parsed;
- its image's SBOM, or OSV.dev's advisories for the image, could not be
  read, so the Count cannot tell what a rebuild fixes;
- something repository-wide is uncertain, such as an advisory lookup on
  OSV.dev that failed.

What a PR depends on is read from the targets it records in its own body, so
a PR whose dependency was removed, or whose file was deleted, still closes
while an unrelated lookup fails. A group PR stays open while any member it
lists is uncertain, and also while any file the Count reads failed to read or
parse, or any source's lookups are all uncertain, since a missing member
can't be ruled out. The batch PR depends on everything its items depend on,
including that whole-extraction rule for an item that came from a group PR,
and lockfile
maintenance on extraction alone. A PR whose recorded targets cannot be read,
and a branch with no open PR, wait for a run in which nothing is uncertain.
A warning from lockfile generation, or about the run's own caches, is no
evidence about the repository and holds nothing.
A warm run reads only the branches under `prs.branch`. If a branch the
receipts name is absent from that walk — GitHub's branch rename keeps its
pull request open at the new name — the run takes the full write path,
which lists every branch and open pull request itself and handles the
renamed copy as before. A branch a person made by copying one of the
Count's to a name outside the prefix has no receipt, so it stays invisible
to a warm run: it is deleted by the next run that reads every branch — a
first run, a cold cache or a run after the prefix changed.

## Limits and holds

`concurrent` caps open PRs, at 10 by default, and `perHour` caps PRs created in
the last hour, with no cap by default. An update that is held waits for the
condition that holds it, and no other:

- `concurrent`: until an open PR merges or closes, which frees a slot at once;
- `perHour`: until the PRs created in the last hour age out. A PR still counts
  after it merges or closes, so merging or closing it frees no hourly capacity;
- a schedule window: until the next window opens;
- the release-age wait: until the release is old enough.

The [dashboard](/guide/dashboard/) shows each held update with its reason and a
box to create it now; without the dashboard the updates wait silently. The box
lifts only these waits: an update that is also blocked, such as one whose
target digest is unavailable, shows that reason instead and has no box. A
release-age box, once ticked, lasts while that version is held back. A first
run on a repository with many outdated dependencies opens ten ordinary PRs and
lists the rest, and later runs open more as slots free up.

A security fix skips the `concurrent` and `perHour` checks: it is opened even
when ten PRs are open or the hourly cap is reached, so the total can pass 10.
Skipping the check does not take it out of the count. While it is open it is one
of the open PRs for `concurrent`, and for the hour after it is created it is one
of the PRs created in the last hour for `perHour`, even once merged or closed, so
it can leave less room for the ordinary updates that follow.
`security.apply` can still hold a fix by other means, such as `active`,
`waitHours` or `windows`. `concurrent = null` removes the cap.

The batch PR skips both checks too. It replaces the PRs it carries, which close
once it is open, so it never adds to the number of open PRs. Like a security
fix it is still counted: it is one of the PRs created in the last hour for
`perHour` for an hour after it opens, and the PRs it closes keep counting there
until their own hour is up.

## Repeat runs

After a successful write the Count stores a receipt: the commit and tree, the
inputs that produced them, and the PR's state. On the next run one GraphQL
inventory asks GitHub for the branches under `prs.branch` and the open PRs —
without a receipt it reads every branch head instead — and a matching
receipt skips the branch entirely. Change the base, the plan, the PR title,
body or labels, and that branch is reconciled again. Everything else stays
skipped.
