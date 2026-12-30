---
title: "Batching"
description: "Collect reviewed updates into one batch pull request by ticking a checkbox, then merge them together."
---
Collect reviewed updates in one PR per repository and base branch.
The batch keeps the versions you reviewed.
The batch PR skips [PR limits](/guide/pull-requests/#limits-and-holds).

## Adding an update

Tick **add to the batch** on an eligible PR or its [dashboard](/guide/dashboard/)
row. On the next run the Count moves it to `patchula/batch` and closes
the original with a link to the batch. This closure doesn't suppress updates.

A newer release can open a separate PR. Adding that PR replaces the
previous target for the same item. Two groups on different branches remain
separate items even if they propose the same version.

## How the batch is built

There is one batch per repository and base branch. It applies every item's edit
to the current base, and regenerates lockfiles once for the whole set, so a batch
of eight npm updates runs aube once, not eight times. Items whose targets the
base already meets, or has since moved past, drop out. A member that refers
to a [root entry](/guide/managers/#declarations-kept-at-a-root) moves only
through it, so when the root entry's target drops out, the member does too.

A reviewed version that has since been yanked or deprecated holds the whole
batch: the batch is left as it is, with the reason in the report, until that
item is taken out.

## Taking things out

Each item in the batch body has its own checkbox, in a collapsed list below the
release notes. Tick it and the update goes
back to its own pull request, on its original branch. If nothing is left, the
batch PR closes. Closing the batch PR without merging sends every item back.

## Merging

The batch uses `defaults.commitPrefix`, giving a title such as
`chore(deps): batch of 3 updates`. Adding a security fix leaves that prefix
in place and adds no `[security]` suffix.

Auto-merge for the batch is off by default. Enable it with `prs.batchMerge`.
Individual `merge` rules, including `security.apply.merge`, have no effect on
the batch.

```pkl
prs { batchMerge = true }
```

With it on, the batch merges behind the same [check gates](/guide/auto-merge/) as any other
update.

## Skipping redundant CI

When every update in the batch came from a Count-owned PR that passed the same
clean-and-green check as [auto-merge](/guide/auto-merge/) on the exact base
commit the batch builds on, every item touched a disjoint set of files, the
batch commit writes the exact blob SHAs those source PRs tested, and no
lockfile is pending, the Count adds a trailer to the batch commit:

```text
Patchula-Batch-Green: true
```

The trailer is omitted if any item joined without clean green checks on that
base, if two items touch the same file (such as a shared `Cargo.lock` or
`mise.lock` regenerated together), if the batch commit differs from the tested
blobs, or once the batch rebases onto a new base. GitHub must report each
source PR's mergeability as `clean`, so in repositories that require an
approving review before merge, unapproved source PRs won't qualify and CI runs
on the batch as usual. Note that under the default `rebase = "conflicts"`, a
batch without lockfile jobs stays on its old base when the default branch
moves, and source PRs must be green on the current base tip to qualify.

On its own the trailer does nothing; a repository's workflow can inspect it in
a job-level `if:` so skipped jobs still report as `skipped` (satisfying
required status checks, unlike `[skip ci]`):

- Check that the PR comes from the same repository (not a fork), targets the
  batch branch, and was opened by your Count Patchula bot.
- Verify that the head commit has a single parent equal to the PR's base SHA,
  with `Patchula-Base` equal to that parent and `Patchula-Batch-Green: true`.
- If your repository enforces required workflows from protected refs, also
  verify the head commit's author login and GitHub signature
  (`verification.verified`) to guard against forks and unverified pushes. Keep
  in mind that each item's green proof is stored in the batch PR's hidden
  marker, so repository writers who can edit pull request descriptions are
  still within the trust boundary.

Two updates that pass on their own can still interact even when they touch
different files, so skipping batch CI is a workflow choice per repository.

## Details

The batch's items live in its body as a hidden marker, so any runner sees the
same batch without local state. The PRs it carries are listed under "Batched"
on the [dashboard](/guide/dashboard/), and their branches stay until the
batch merges.

A group can join the batch if its declarations and reviewed targets fit in
a 12,000-byte marker. Labels, body notes and advisory details stay out of
the marker. The `batch` branch name is reserved, so a group named `batch` is
a configuration error.
