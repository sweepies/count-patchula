---
title: "Missing updates"
description: "Trace a missing proposal from file discovery to version selection and publication."
---

Start with the default branch the Count sees on GitHub. Replace `acme/my-app` with your repository.

```sh
patchula lookup --json acme/my-app
```

Find the repository in the [report](/reference/report/#repositories). If its status is `skipped` or `error`, read `reason` first. Otherwise, search for the dependency's file path.

## The file is missing

| Symptom or cause | What to do |
|---|---|
| The file name is not one a manager reads | Check the [manager's file patterns](/guide/managers/), or add the path under [`files`](/guide/configuration/#choosing-files-and-managers). |
| Your `managers = new Listing` omits the manager | Add it to the list. Assigning replaces the defaults. |
| The path is excluded, as `tests` and `examples` are by default | Re-include it with a `!` entry in [`exclude`](/guide/configuration/#choosing-files-and-managers). |
| The file does not parse | Check `warnings` and fix the parse error. |
| The file exists only in your checkout | Push it to the default branch. `patchula lookup` in the checkout includes uncommitted changes, so you can compare. |

## The file is present but the package is missing

Look in `skipped` for the line number and reason.

| Symptom or cause | What to do |
|---|---|
| The declaration is listed in `skipped` | Follow its `reason`, and check the [ecosystem guide](/ecosystems/overview/) for unsupported declarations. |
| The version is [declared at the workspace root](/guide/managers/#declarations-kept-at-a-root) | Search for the root entry. Set policy there. |

## The package has no update

Find the dependency's entry and check [lookupFailures](/troubleshooting/failed-lookups/),
[warnings](/reference/report/#warnings), `notices` and its
[metadata](/reference/report/#dependency-metadata).

| Symptom | Likely cause | What to do |
|---|---|---|
| The lookup is in `lookupFailures` or a warning | The available versions are unknown | [Fix the lookup](/troubleshooting/failed-lookups/). |
| `heldBack` lists the update | The [release-age wait](/guide/lookup-policy/#the-release-age-wait) or a [Cargo cooldown](/guide/lookup-policy/#cargos-cooldown) | Wait until `eligibleAt`. Lowering `waitHours` alone can't shorten a Cargo cooldown. |
| The update type is disabled | The dependency matches `ignore`, or a rule sets `active` or `digest` to `false` | Check `ignore` and the [matching rules](/guide/rules/#precedence). |
| A newer release is never offered | `permitted`, `channel`, or the [prerelease policy](/guide/lookup-policy/#prereleases) | Change the filter or channel in the matching rule. |
| The release is in `notices` | The declaration cannot be rewritten without guessing | Edit the constraint yourself. |
| A range already allows the release | Under `preserve`, only a committed lockfile can move | Commit the lockfile, or [change the version policy](/guide/versioning/#version-policies). Runtime constraints stay as written. |
| A mise tool at `latest` or a partial version stays put | No `mise.lock` entry records the installed release | [Commit a `mise.lock`](/guide/mise/#partial-versions-and-latest). |
| The release is yanked or deprecated | The Count excludes it | Wait for a newer release. |

## The update is in the report but has no PR

Run `patchula run --dry-run acme/my-app` to preview publication.

| Cause | What to do |
|---|---|
| A [schedule window](/guide/rules/#what-a-rule-can-change) is closed | Wait for the next window. |
| `prs.concurrent` or `prs.perHour` is reached | Merge or close PRs, or wait for the hour to pass. See [limits and holds](/guide/pull-requests/#limits-and-holds). |
| You [closed the PR](/guide/pull-requests/#closing-a-pr) for this target | Reopen it, or request it from the [dashboard](/guide/dashboard/). |
| The update is in a [group](/guide/grouping/) | Look for the group's PR. |
| Someone else took the branch | See [stuck pull requests](/troubleshooting/pull-requests/). |

The [dashboard](/guide/dashboard/) shows held updates with their reasons, and can
create some of them early.
