---
title: "Branches and PRs"
description: "Branch names, commits and PR bodies, what the Count owns in a description, closing PRs, limits, holds and repeat runs."
---
A pull request contains one commit on a managed branch. Several updates
can share that commit through a [group](/guide/grouping/), a [shared declaration](/guide/managers/#declarations-kept-at-a-root) or a [batch](/guide/batch/).
See [limits and holds](#limits-and-holds) if an expected PR is missing.

## Branch names

Branches start with `prs.branch` (`patchula/` by default) and name the
dependency and the line it moves along:

| Update | Branch |
|---|---|
| a dependency on its 4.x line | `patchula/hono-4.x` |
| a container variant | `patchula/python-3.x-slim` |
| a group | `patchula/eslint`, and `patchula/major-eslint` for its majors |
| a [Pkl package's repository](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies) | `patchula/jdx-hk`, and `patchula/major-jdx-hk` for its majors |
| new pins and digests | `patchula/pin-dependencies` |
| a pin that fixes an advisory, or pins [reference data](/guide/configuration/#reference-data) | `patchula/pin-lodash` |
| [lockfile maintenance](/guide/lockfile-maintenance/) | `patchula/lock-file-maintenance` |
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
close its PR or delete it. Commits marked as [fixups](#fixup-commits) are the
exception.

`rebase = "conflicts"` (the default) leaves a branch on an older base while it
still applies cleanly. `"behind"` rebases whenever the base moves. Branches with
regenerated lockfiles are rebuilt whenever the base changes, since a moved base
can change what the tool resolves. Lockfile maintenance is rebuilt only
when the base changes a file it writes.

### The rebasing banner

If the PR says **The Count is sinking his teeth into this branch**, wait
before merging. The Count is rechecking the PR or rebuilding its lockfiles.
A simple rebase without a recheck or lockfile work needs no banner.

- **Finished or held.** The banner disappears. Check the dashboard or
  report for a failure or hold. A recheck that never started stays ticked.
- **Interrupted.** The next run removes a leftover banner even if nothing
  else changed. Failure to remove it fails the run so the server retries.
- **Closed or merged while rebuilding.** The Count removes the banner
  from the closed description too.

The banner uses a release-pinned image with alt text "🦷 rebasing…".
It costs one extra [description write](/internals/github-client/#writes)
if the PR needed a rewrite anyway, otherwise two.

### Fixup commits

Some updates need a follow-up commit, such as regenerated code. A CI job, or
you, can push it to the Count's branch without tainting it. End the commit
message with a trailer naming the branch:

```text
Regenerate the client

Patchula-Fixup: patchula/hono-4.x
```

In a workflow, `git commit --trailer "Patchula-Fixup: $GITHUB_HEAD_REF"` adds
it. The trailer lets the Count throw the commit away:

- While his own commit needs no change, he leaves the fixups on the branch.
- When he rewrites the branch, for a newer version or a rebase, he replaces
  the fixups along with his commit, and the job has to push them again. He
  also rebuilds the branch when the base changes a file only a fixup changes.
- When the update is no longer needed, he closes the PR and deletes the
  branch, fixups included.

[Auto-merge](/guide/auto-merge/) works as on any other PR, for the head with
the fixups on it. Push with an App or personal access token: GitHub starts no
workflows for a push made with a workflow's own `GITHUB_TOKEN`, so checks
would never report on the new head.

Fixups sit on top of the Count's commit, at most 20 of them, each with one
parent. A merge commit, a commit without the trailer or a trailer naming
another branch [taints](#tainted-branches) the branch.

### Tainted branches

A branch is tainted when someone else has taken it from the Count:

- it carries commits that are neither his own verified commits nor
  [fixups](#fixup-commits), such as a push from a person or another bot;
- its tip was replaced, so it no longer records a base he wrote, or records
  one that is not a commit in the repository.

A branch left behind after its PR merged is not tainted, even with your
commits on it. While it still points at the commit that merged into the default
branch, everything on it was merged, so he starts it afresh for the next update.
A push after the merge taints it as usual.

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
server records no failure, so a [quiet sweep](/server/events/#quiet-sweeps) can
skip the repository once the callout is up. A branch he leaves alone for
another reason, such as another account's PR open on it or a list of the
repository's pull requests that did not read in full, is `protected` and
still fails the run.

## The PR

The title and commit message use `<commitPrefix> update <dependency> to <version>`
or `<commitPrefix> pin dependencies`. The defaults are `chore(deps):` for
ordinary updates and `fix(deps):` for security fixes. The default label
is `dependencies`.

Start with the [tooling warnings](/guide/auto-merge/#tooling-warnings),
[security summary](/guide/security/) and update table. When the source
marks an updated package deprecated, such as a
[mise tool](/guide/mise/#mise-lookups) its registry renamed, a warning above
the table quotes the source's message. Each row lists the
files moving between the same versions. Source and comparison links can
be missing for private or unresolved packages and after the first eight
release-note lookups.

Expand the advisory details, [release notes](/guide/release-notes/#how-notes-are-rendered)
or batch items as needed. Use `bodyNotes` to add your own instructions.

- **Re-check** verifies and regenerates the branch on the next run.
  The [rebasing banner](#the-rebasing-banner) shows progress.
- **Add to the batch** moves the update into the [batch PR](/guide/batch/).
  Each item there has a checkbox to send it back.

### What the Count owns in the description

Keep notes outside the block between `<!-- patchula-begin -->` and
`<!-- patchula:… -->`. On a rewrite the Count replaces everything inside
and preserves the current text around it. Older descriptions without the
start marker are managed from their first byte until rewritten.

An unchanged block needs no write. Removing a stale banner or resolved
[tainted callout](#tainted-branches) counts as a change. Hidden markers
identify checkbox actions even if you edit the visible wording.

GitHub allows 65,536 characters. The Count limits his block to 32,000
bytes and drops surrounding text if the combined body exceeds 65,000 bytes.
Advisory summaries, batch titles and release notes escape mentions and
redirect GitHub issue links. Package names and `bodyNotes` stay as written.

## Closing a PR

Close an update PR without merging to suppress that target on its branch.
A newer version can still get a PR. Reopen the original to undo your choice
or use the [dashboard](/guide/dashboard/) to request a new PR. Renaming a
group or changing `prs.branch` creates a different branch identity, so a
previously closed target can appear again.

### When cleanup waits

If the dependency disappears, the target is superseded or the change lands
elsewhere, the Count can close the obsolete PR and delete its branch.
He checks the branch head and stops cleanup if the base moves.
[Tainted branches](#tainted-branches) stay protected.

A PR records its targets so the Count can distinguish a removed dependency
from a failed lookup. An unrelated lookup failure needn't block cleanup.

| What failed | What stays open |
|---|---|
| Package lookup, rate-limited stale data or an image comparison | PRs for that package and source |
| Reading a file | PRs affected by that directory or its descendants |
| A source-wide check, such as registry discovery | PRs using that source |
| A repository-wide check, such as advisory lookup | All affected PRs |

Groups also wait for file and source problems anywhere in the extraction
because an unseen member might belong to the group. Batches inherit every
item's requirements. The lockfile update depends on extraction alone. An unreadable
target marker or a branch without a PR requires a clear result across the
repository. Tool and cache warnings from the write itself don't change
[cleanup evidence](/internals/engine/#decide-when-cleanup-and-merging-are-safe).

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

A rule with `skipPrLimits = true` lets the updates it selects skip both checks
in the same way, and their PRs count like a security fix's. A PR with several
updates skips the checks only when every one of them has it. Use it for updates
that must not queue behind the others, such as
[your own images](/guide/auto-merge/#your-own-images).

The batch PR skips both checks too. It replaces the PRs it carries, which close
once it is open, so it never adds to the number of open PRs. Like a security
fix it is still counted: it is one of the PRs created in the last hour for
`perHour` for an hour after it opens, and the PRs it closes keep counting there
until their own hour is up.

## Repeat runs

After publishing a branch the Count saves a receipt for its commit, tree,
plan and PR state. On the next run a fresh GitHub inventory can confirm
those receipts in one GraphQL query. A matching branch skips verification
reads and tool runs. Changes to the base, plan, title, body or labels can
require reconciliation.

The inventory can narrow to `prs.branch` after a full scan confirms the
prefix covers the Count's branches. A missing branch can mean a rename
and triggers a wider check. A copy outside the prefix has no receipt and
may remain undiscovered until a full scan, for example after a cache reset
or prefix change. See [write receipts](/internals/cache/#write-receipts).
