---
title: "Lockfile maintenance"
description: "One pull request a week that refreshes committed lockfiles within the ranges their manifests declare."
---

Lockfile maintenance refreshes a repository's committed lockfiles within the
ranges their manifests declare, including the packages only a lockfile names.
All of them share one PR, on the `patchula/lock-file-maintenance` branch.

A refresh is the `lockfile` update type. It is off by default, and a
[rule](/guide/rules/) turns it on:

```pkl
rules {
  new Rule {
    select { updates { "lockfile" } }
    apply { active = true }
  }
}
```

It then runs weekly, on Mondays after 03:00 UTC, even if `defaults.windows` is
more frequent. Add `merge = true` to merge the PR once its checks pass, or
`windows` for another schedule. Add `managers` to turn it on for one manager's
lockfiles only:

```pkl
select { updates { "lockfile" }; managers { "cargo" } }
```

:::caution
Assigning `rules = new Listing { ... }` drops the built-in rule that turns
maintenance off, so it then runs, in the windows `defaults` has or daily
without any. Amend `rules` as above to keep the built-in ones.
:::

## Alongside regular updates {#alongside-regular-updates}

Maintenance does not replace
[in-range updates](/guide/lockfiles/#in-range-updates). A direct dependency
still gets its own `patch`, `minor` or `major` PR, with release notes, when a
release its range allows comes out. Weekly maintenance then picks up the rest,
mostly transitive packages.

A refresh also moves direct dependencies, so the two overlap. On a daily
schedule, the maintenance PR and the regular PRs propose the same releases at
the same time. Whichever merges first makes the others obsolete or rebuilds
them, so keep maintenance less frequent than regular updates.

## Which rules apply

A refresh names no package, so a rule that selects `packages`, `dependencies`,
`sources`, `kinds` or `current` never applies to it, and `files` matches the
lockfile's path. Rules without `updates` apply to it like any other update,
so one that sets `active = true` turns it on too.
An `ignore` entry or `permitted` filter does not hold a package back either:
narrow the range in its manifest instead.

Since the lockfiles share a PR, it combines what the rules say about each:

| Field | Effect |
|---|---|
| `active` | `false` leaves that lockfile alone |
| `merge` | the PR merges when every lockfile's rules allow it |
| `labels` | the PR gets all of them |
| `windows` | the refresh waits until each lockfile's windows have opened since the last one |
| `waitHours` | [each lockfile's own wait](#the-release-age-wait) |
| `commitPrefix` | the first lockfile's |

`group`, `versions`, `digest`, `channel`, `releaseNotes` and `bodyNotes` have
no effect.

npm, Yarn, pnpm and Bun lockfiles in one directory are refreshed together, so
a rule that selects one of them applies to all of them.

## When it runs

The first run after a window opens does the refresh. With an empty `windows`
list, the first run of each UTC day does. There is at most one a day. Later runs keep the open PR as it is, and
rebuild it only when the base branch changes one of its lockfiles, or on every
base change with `rebase = "behind"`. The PR closes when the base branch
already has what it changes.

A failed tool is tried again on the next run. A refusal, such as an
[unsupported lock](/troubleshooting/lockfiles/#what-is-refused) or a release
[inside its wait](#the-release-age-wait), stands until the next refresh. If you
close the PR, the next refresh opens another.

## What some tools do

- **GitHub Actions** [relocks moved refs](/ecosystems/github-actions/#refreshing-moved-refs) without
  a release-age wait. If this fails while other locks change, the PR keeps
  those changes and reports a warning. Otherwise the branch fails.
- **mise** refreshes [declared entries](/guide/mise/#lockfile-maintenance)
  and preserves entries it cannot reproduce. Only mise refreshes the sidecar
  lockfiles under `.mise/locks/` and `.config/mise/locks/`. They never trigger
  separate Node or Python refreshes.

## The release-age wait

A refresh moves packages no update names, so it follows the
[release-age wait](/guide/lookup-policy/#the-release-age-wait) too. Each
lockfile waits the longest `waitHours` your rules give the repository's
dependencies in its ecosystem for a `lockfile` update. Here, rules that select
packages count too. If a rule cannot be evaluated, the error names the
dependency and holds the refresh.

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
