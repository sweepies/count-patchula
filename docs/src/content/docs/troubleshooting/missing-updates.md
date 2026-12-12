---
title: "Missing updates"
description: "Trace a missing proposal from file discovery to version selection and publication."
---

Start with the default branch the Count sees on GitHub. Replace `acme/my-app` with your repository.

```sh
patchula lookup --json acme/my-app
```

Find the repository in the [report](/reference/report/#repositories). If its status is `skipped` or `error`, read `reason` first. Otherwise, search for the dependency’s file path.

## The file is missing

Check the [manager’s file patterns](/guide/managers/) and [file selection](/guide/configuration/#choosing-files-and-managers). A `managers` list replaces the defaults. Directories such as `tests` and `examples` are excluded by default. Check `warnings` for a parse error.

If the file exists only in your checkout, compare the result with `patchula lookup` there. That command includes uncommitted local changes.

## The file is present but the package is missing

Look in `skipped` for the line number and reason. A version may be [declared at the workspace root](/guide/managers/#declarations-kept-at-a-root). Search for the root entry and check the [ecosystem guide](/ecosystems/overview/) for unsupported declarations.

## The package has no update

1. Check [lookupFailures](/troubleshooting/failed-lookups/) and [warnings](/reference/report/#warnings). A failed lookup leaves the available versions unknown.
2. Read [matching rules](/guide/rules/) in order. Check `active`, `permitted` and `channel`, then check whether the release is a [prerelease](/guide/lookup-policy/#prereleases).
3. Look for `heldBack` in [dependency metadata](/reference/report/#dependency-metadata). The `eligibleAt` time tells you when to check again.

If the update appears in the report, use `patchula run --dry-run acme/my-app` to preview publication. See [stuck pull requests](/troubleshooting/pull-requests/) for limits, closed targets and branch ownership.
