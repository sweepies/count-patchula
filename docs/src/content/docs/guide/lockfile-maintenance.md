---
title: "Lockfile maintenance"
description: "Schedule a weekly refresh of committed lockfiles within existing version ranges."
---

The Count uses one `patchula/lock-file-maintenance` branch to refresh
committed locks within the manifests’ ranges.

Add this block to `patchula.pkl` to enable weekly maintenance with a minimum of seven days between successful refreshes.

```pkl
lockfiles {
  refresh = true
  waitHours = 168
}
```

| Setting | Effect |
|---|---|
| `refresh = true` | Enable at most one refresh per ISO week |
| `waitHours` | Minimum time since the last successful refresh |
| Update windows | Replace the default Monday 00:00–04:00 UTC window |

The first run after a scheduled time picks up the refresh. Failed attempts
don’t count as completed refreshes. Closing the PR allows another next week.
An [unsupported lock](/troubleshooting/lockfiles/#what-is-refused) can hold maintenance.

- **Cargo** uses the strictest active release wait across update classes
  for the repository’s crates.io dependencies. If a rule cannot be evaluated,
  the error names the dependency and holds the job.
- **GitHub Actions** [relocks moved refs](/ecosystems/github-actions/#refreshing-moved-refs) without
  a release-age wait. If this fails while other locks change, the PR keeps
  those changes and reports a warning. Otherwise the branch fails.
- **mise** refreshes [declared entries](/guide/mise/#lockfile-maintenance)
  and preserves entries it cannot reproduce.

For Go updates, `tidyGo = true` substitutes `go mod tidy` for `go mod download`.

See [the tool for each lockfile](/guide/lockfiles/#tools-by-lockfile) and [diagnose a failed refresh](/troubleshooting/lockfiles/).
