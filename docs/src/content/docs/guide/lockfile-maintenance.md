---
title: "Lockfile updates"
description: "One pull request a day that refreshes committed lockfiles within the ranges their manifests declare, and one that adds the lockfiles a repository lacks."
---

Once a day, the Count refreshes a repository's committed lockfiles within the
ranges their manifests declare. It is on by default. All of them share one PR,
on the `patchula/lock-file-maintenance` branch: new releases of your direct
dependencies that their ranges allow, and of the packages only a lockfile
names. A release outside a range and a security fix get PRs of their own.

A refresh is the `lockfile` update type, so
[rules](/guide/rules/) decide the rest. This one merges the PR once its checks
pass and refreshes on Mondays instead of daily:

```pkl
rules {
  new Rule {
    select { updates { "lockfile" } }
    apply {
      merge = true
      windows { new Window { cron { "0 3 * * 1" } } }
    }
  }
}
```

To turn it off, set `active = false` in such a rule. Add `managers` to turn it
off for one manager's lockfiles:

```pkl
select { updates { "lockfile" }; managers { "cargo" } }
```

## Which rules apply

The shared PR names no package, so a rule that selects `packages`, `dependencies`,
`sources`, `kinds` or `current` never applies to it, and `files` matches the
lockfile's path. Rules without `updates` apply to it like any other update.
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
no effect on the shared PR.

npm, Yarn, pnpm and Bun lockfiles in one directory are refreshed together, so
a rule that selects one of them applies to all of them.

## Missing lockfiles {#missing-lockfiles}

A manifest that keeps its ranges needs a lockfile, or an in-range release
reaches the project without a PR. When a project could have a lockfile and the
repository has none, the Count makes one with the project's own tool and
proposes it. All the missing lockfiles of a repository share one PR, on the
`patchula/add-lockfiles` branch, apart from the daily refresh. Once it is
merged, the daily PR keeps them current.

| Project | Lockfile he adds |
|---|---|
| a Cargo workspace, or a package outside one | `Cargo.lock` at its root |
| a `package.json` with dependencies | [its package manager's](#node-lockfiles), at the workspace root |
| a `pyproject.toml` that uses uv: a `[tool.uv]` table, a `uv.toml`, the `uv_build` backend or a uv workspace | `uv.lock` at its root |
| the topmost `composer.json` | `composer.lock` |
| a Helm chart with dependencies | `Chart.lock`, or `requirements.lock` beside a `requirements.yaml` |
| a Pkl project | `PklProject.deps.json` |

He leaves a project alone when:

- its directory already holds a lockfile of the same ecosystem, even one he
  can't regenerate;
- the repository's `.gitignore` files ignore the lockfile, as many libraries
  do;
- a setting turns its lockfile off: `package-lock=false` or `lockfile=false` in
  `.npmrc`, `lockfile: false` in `pnpm-workspace.yaml`, `save = false` under
  `[install.lockfile]` in `bunfig.toml`, or `managed = false` in `[tool.uv]`;
- `exclude` covers its manifest, as the default does for examples and
  fixtures;
- a rule sets `active = false` for its `lockfile` updates.

**Closing the PR declines.** He doesn't open it again, even for a project
added later, until you tick it on the [dashboard](/guide/dashboard/). To
decline for one ecosystem and keep the rest, use a rule instead. This one also
stops the daily refresh of any `Cargo.lock` it covers:

```pkl
new Rule {
  select { updates { "lockfile" }; managers { "cargo" } }
  apply { active = false }
}
```

The PR never merges itself, whatever `merge` says, because a new lockfile
changes how a project installs: many tools and CI actions install exactly what
the lock records once one exists, and fail when the manifest has moved on
without it.

If one lockfile can't be made, the PR adds the others and the dashboard's
report names the one left out. He makes the open PR again once a day, which
tries that one again. The [release-age wait](#the-release-age-wait) covers a new
lockfile whole, so a release inside its wait holds the PR.

### Which Node lockfile {#node-lockfiles}

For a `package.json`, the first of these that applies names the package manager:

1. a `pnpm-workspace.yaml` that covers the project, unless `packageManager`
   beside it names another;
2. `packageManager`, or `devEngines.packageManager`, in the workspace root's
   `package.json` or the nearest one above it;
3. a `.yarnrc.yml` (Yarn) or `bunfig.toml` (Bun) at the workspace root;
4. the format of the repository's other lockfiles, if they share one. If they
   don't, he adds none;
5. npm.

He adds no lockfile for pnpm 8 or older, which reads an older format than he
writes, or for a pnpm project below a workspace that leaves it out, where pnpm
installs the workspace instead. If he picks the wrong one, set `packageManager`.

## A PR of its own {#a-pr-of-its-own}

For npm, Bun, Cargo, `pyproject.toml`, Bundler, Composer and mise, a rule that sets
`group` on a dependency's `lockfile` updates gives it a separate PR. A name
shares the PR with that group; `""` keeps the dependency alone:

```pkl
rules {
  new Rule {
    select { updates { "lockfile" }; packages { "tokio" } }
    apply { group = "" }
  }
}
```

The shared refresh runs each tool on the whole lockfile, so it can still move
that dependency first. Its own PR then closes. To hold a dependency back,
narrow the range in its manifest.

## When it runs

The first run of a UTC day, or the first after a window opens, does the
refresh. There is at most one a day. Later runs keep the open PR as it is, and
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
  and preserves entries it cannot reproduce.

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
