---
title: "Lockfile maintenance"
description: "Schedule a weekly refresh of committed lockfiles within existing version ranges."
---

The Count uses one `patchula/lock-file-maintenance` branch to refresh
committed locks within the manifests' ranges.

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
don't count as completed refreshes. Closing the PR allows another next week.
An [unsupported lock](/troubleshooting/lockfiles/#what-is-refused) can hold maintenance.

- **GitHub Actions** [relocks moved refs](/ecosystems/github-actions/#refreshing-moved-refs) without
  a release-age wait. If this fails while other locks change, the PR keeps
  those changes and reports a warning. Otherwise the branch fails.
- **mise** refreshes [declared entries](/guide/mise/#lockfile-maintenance)
  and preserves entries it cannot reproduce.

## The release-age wait

A refresh moves packages no update names, so it follows the
[release-age wait](/guide/lookup-policy/#the-release-age-wait) too. Each
lockfile waits the longest `waitHours` your rules give the repository's
dependencies in its ecosystem, in any update class. If a rule cannot be
evaluated, the error names the dependency and holds the refresh.

The Count tells each package manager that has such a setting to skip newer
releases:

| Tool | Setting | Since |
|---|---|---|
| Cargo | `registry.global-min-publish-age` | Cargo 1.100 |
| npm | `before` | |
| aube | `minimum-release-age` | |
| Yarn | `npmMinimalAgeGate` | Yarn 4.10 |
| Bun | `--minimum-release-age` | Bun 1.3 |
| uv | `exclude-newer`, which is not left in `uv.lock` | |
| Bundler | `cooldown`, rounded up to whole days | Bundler 4.0.13 |
| Composer | `policy.cooldown.period` | Composer 2.11 |
| mise | `--minimum-release-age` | |

A `npmMinimalAgeGate` in `.yarnrc.yml`, a `policy.cooldown` in `composer.json`
or an `exclude-newer` in `pyproject.toml` or `uv.toml` stays in charge of what
that tool picks.

He then reads the refreshed locks back and looks up when each release they
newly record was published. The PR is held, with the packages and times in the
reason, while:

- a new release is still inside the wait, such as with Helm, which has no such
  setting, or with an older tool than the table names;
- a package went back to an older release, and the release it left is still
  inside the wait. The wait is then the reason it went back. Any other step
  back goes through;
- the registry did not answer for a date. The next refresh asks again.

Releases [without a date](/guide/lookup-policy/#releases-without-a-date) have
no wait. Neither do the locks of Go, Terraform, Nix, APM and GitHub Actions.

See [the tool for each lockfile](/guide/lockfiles/#tools-by-lockfile) and [diagnose a failed refresh](/troubleshooting/lockfiles/).
