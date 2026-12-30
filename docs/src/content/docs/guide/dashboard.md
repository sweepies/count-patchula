---
title: "Dependency dashboard"
description: "The dependency dashboard issue: what it lists, the checkboxes that act on updates, and how to turn it off."
---
Open **Count Patchula's dependency dashboard** in your repository's issues
to see what needs attention. You can rename the issue. The Count recognizes
his own issue by its author and hidden marker.

If GitHub Issues is disabled, the Count skips the dashboard and reports a
warning. He still updates pull requests. When you enable Issues again, the
next run can create or update the dashboard. If you plan to leave Issues
off, set `prs { dashboard = false }` to silence the warning.

## What it shows

| If you want to… | Look for |
|---|---|
| Prioritize fixes | Vulnerabilities sorted by [severity](/guide/security/#severity), with affected files, advisory links and the PR, version or digest that fixes each one |
| Check whether auto-merge is appropriate | [Tooling warnings](/guide/auto-merge/#tooling-warnings) and affected PRs |
| Investigate missing image evidence | Collapsed [image coverage gaps](/guide/security/#container-image-rebuilds) and the reason a comparison failed |
| Spot tools to replace | **Deprecated packages**: each dependency whose source marks the whole package deprecated, such as a [mise tool](/guide/mise/#mise-lookups) its registry renamed, with the file and the source's own message |
| Track work | Open PRs, updates in the [batch](/guide/batch/) and merged PRs |
| [Find out why a PR hasn't opened](/troubleshooting/pull-requests/) | Pending updates grouped by release age, cooldown, schedule, PR limits or another hold |
| Find updates that need a manual edit | [Copier templates](/ecosystems/developer-tools/#copier), blocked version constraints and skipped declarations with file and line |
| Restore a target | **Updates you closed** |
| [Diagnose a lookup](/troubleshooting/failed-lookups/) | Errors, stale results and warnings matched by package and source. Each retry covers one manager, package and source across files. |
| [Check discovery](/troubleshooting/missing-updates/) | Report warnings and detected dependencies grouped by manager and file |

The vulnerability summary lists up to five files per package and version.
Expand the details for the advisories. Silenced tooling and image warnings
stay available under **Silenced**. Warnings about whole files or sources
and unmatched package warnings stay in the report section.

### Why a checkbox might be missing

A checkbox cannot waive a committed [Cargo cooldown](/guide/lookup-policy/#cargos-cooldown). The dashboard names the config and eligibility time. Once the
cooldown expires, a remaining release-age wait has a checkbox again.

For [lockfile failures](/troubleshooting/lockfiles/), expand the error for up to ten lines starting at the
first error. See the CLI log or JSON report for the captured output.

## Checkboxes

With the [GitHub App server](/guide/server/), ticking a box sends a
webhook that queues the repository ahead of scheduled work. The box
stays ticked until the Count processes it. With the GitHub Action or
CLI, checked actions wait for the next live run.

- Re-check this repository: look everything up again and regenerate or
  rebase its branches. Release age, limits and your closures still apply to new
  updates.
- Add an open PR to the batch: move that open update PR into the
  [batch PR](/guide/batch/) and close the original, the same as ticking the box
  on the PR itself.
- [Create a held-back update now](#create-a-held-back-update-now).
- Recreate a closed update: open a new PR for the same target and leave the old
  one closed.
- Retry a failed lookup: fetch the source again despite cached freshness.

Each box is unticked once its action is done, or disappears when its row is
resolved. Boxes are read on live runs only; `lookup` and `--dry-run` never
consume them. Box wording says when the click takes effect; see
[`--recheck`](/reference/cli/).

A box only counts when the Count's own hidden action marker is on that line and
the issue is his. Copies made by someone else, duplicate actions and examples in
code fences are ignored.

### Create a held-back update now

The box skips the release-age wait, [PR limit](/guide/pull-requests/#limits-and-holds)
or schedule window for that one update. Digest pins, lockfile generation and
ownership checks still apply. An update that is also blocked, such as one whose
target digest is unavailable, shows that reason and has no box.

A ticked release-age box lasts while that version is held back. A release-age
target you create early is remembered, in the cache and in a marker on the
resulting PR, so a later run does not revert it while its wait is still
running.

## Issue updates

The Count compares the rendered dashboard with the live issue body so
he notices clicks and edits. A change to the footer's release alone
doesn't trigger a rewrite. The body respects GitHub's size limit.
The Count escapes mentions and issue references in external text and
routes GitHub issue and PR links through `redirect.github.com`.

Turn off the dashboard to close the issue. Enabling it again opens a new one.

```pkl
prs { dashboard = false }
```
