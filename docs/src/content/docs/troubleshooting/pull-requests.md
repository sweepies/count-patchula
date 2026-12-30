---
title: "Stuck pull requests"
description: "Find out why a PR has not opened, stopped updating, stayed open or failed to merge."
---

First check the [dependency dashboard](/guide/dashboard/). If the package has no proposed update, start with [Missing updates](/troubleshooting/missing-updates/). Otherwise, follow the symptom below.

## The PR never opened

| Symptom | Cause | Action |
|---|---|---|
| The update is pending | A [limit or wait](/guide/pull-requests/#limits-and-holds) | Wait, or [create it now](/guide/dashboard/#create-a-held-back-update-now). A committed Cargo cooldown has to expire |
| Listed under **Updates you closed** | Closing a PR suppresses that target on its branch | Reopen the original, or use the box on the dashboard |
| Another PR covers it | A [group](/guide/grouping/) or [batch](/guide/batch/) | Check that PR |
| `lockfile pending` | A lock the Count does not regenerate | See [what is refused](/troubleshooting/lockfiles/#what-is-refused) |
| Generation failed | A lockfile tool failed | Resolve the [lockfile failure](/troubleshooting/lockfiles/), then recheck |

## An image PR looks routine despite a security fix

**Cause.** A moderate, low or unrated fix for a package inside an image does not
get [security priority](/guide/security/#which-fixes-get-priority). The PR keeps
its ordinary title, schedule and limits, and still lists the fix. An application
release named in the publisher's advisory gets priority at any severity.

**Action.** Run `patchula lookup --json owner/repo` and find the image in the
[report](/reference/report/#dependencies).

- For an **application release**, look for the advisory ID or an alias in
  `metadata.advisories`. If it's missing, check the [source repository,
  product and tag requirements](/guide/security/#container-image-releases)
  and any lookup warnings.
- For a **package inside the image**, check the proposed update's
  `image.state` and `image.fixed`. If a high or critical fix appears only
  in `image.fixed`, check whether [`security.apply` excludes the update](/guide/security/#read-an-image-comparison).

A nonempty `fixes` list on the update means it received security priority, even
if you disabled the label with `security.label = ""`. A batch PR has no
`[security]` suffix whatever its items fix.

## The branch stopped updating

Check the [action and reason](/reference/report/#actions).

| Result | Cause | Action |
|---|---|---|
| `tainted` | The branch holds work the Count cannot replace | Review the changes and the callout on the PR, then [hand the branch back](/guide/pull-requests/#tainted-branches) |
| `protected` | He could not establish that it was safe to proceed | Read the reason, such as another account's PR on the branch |

## A PR was closed or is obsolete

| Symptom | Cause | Action |
|---|---|---|
| You closed the PR and it has not come back | The target is suppressed until a newer version | Reopen it, or [recreate it from the dashboard](/guide/dashboard/#checkboxes) |
| It closed with a link to the batch | The update moved to the [batch PR](/guide/batch/) | Follow the link |
| An obsolete PR stays open | A [cleanup delay](/guide/pull-requests/#when-cleanup-waits), such as a failed lookup or unreadable file | Fix the failure and recheck |
| An obsolete PR stays open with a tainted callout | He won't close work that isn't his | Tick **Close this PR anyway**, or see [tainted branches](/guide/pull-requests/#tainted-branches) |

## Checks passed but the PR is still open

| Cause | Action |
|---|---|
| Some update on the branch lacks `merge = true` | Check [auto-merge policy](/guide/auto-merge/). One member stops a group |
| It is a batch PR | Set [`prs.batchMerge`](/guide/batch/#merging) |
| The lockfile is pending | Regenerate the lock. Such a branch never merges |
| Required review, branch protection, conflicts or a behind base | Satisfy GitHub's requirement |
| Native auto-merge is off | The Count [merges on a later run](/guide/auto-merge/#when-native-auto-merge-is-off), and needs at least one check or status |
| Obsolete PR | See [cleanup delays](/guide/pull-requests/#when-cleanup-waits) |
