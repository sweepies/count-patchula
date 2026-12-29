---
title: "Stuck pull requests"
description: "Find out why a PR has not opened, stopped updating, stayed open or failed to merge."
---

First check the [dependency dashboard](/guide/dashboard/). If the package has no proposed update, start with [Missing updates](/troubleshooting/missing-updates/). Otherwise, follow the symptom below.

## The PR never opened

- **Pending.** Check the [limit or wait](/guide/pull-requests/#limits-and-holds). Closing a PR frees a concurrent slot immediately. It still counts against the hourly limit. The dashboard can waive some waits, but a committed Cargo cooldown has to expire.
- **Previously closed.** Closing a PR suppresses that target on its branch. Reopen the original or use **Updates you closed** on the dashboard.
- **Already combined.** Check the [group branch](/guide/grouping/) and the [batch PR](/guide/batch/).
- **Generation failed.** Resolve the [lockfile failure](/troubleshooting/lockfiles/) before retrying.

## An image PR looks routine despite a security fix

Run `patchula lookup --json owner/repo` and find the image in the
[report](/reference/report/#dependencies).

- For an **application release**, look for the advisory ID or an alias in
  `metadata.advisories`. If it's missing, check the [source repository,
  product and tag requirements](/guide/security/#container-image-releases)
  and any lookup warnings.
- For a **package inside the image**, check the proposed update's
  `image.state` and `image.fixed`. A moderate, low or unrated fix can
  appear there while the PR keeps its ordinary schedule and limits.

A nonempty `fixes` list on the update means it received
[security priority](/guide/security/#which-fixes-get-priority), even if you
disabled the label with `security.label = ""`.

## The branch stopped updating

Check the [action and reason](/reference/report/#actions). A `tainted` branch contains work the Count cannot replace. Review the changes and the callout on the PR before [handing the branch back](/guide/pull-requests/#tainted-branches). A `protected` result means he could not establish that it was safe to proceed.

## Checks passed but the PR is still open

Check [auto-merge policy](/guide/auto-merge/) for every update on the branch. A single member without `merge = true` prevents a group from merging. Batches use `prs.batchMerge`. Also check required reviews, branch protection and pending lockfile work.

If the PR is obsolete, check for [warnings that delay cleanup](/guide/pull-requests/#when-cleanup-waits). An unreadable file or a failed lookup can leave the Count without enough information to close it.
