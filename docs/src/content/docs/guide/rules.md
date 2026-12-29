---
title: "Rules and selectors"
description: "Choose dependencies by file, package, manager or update type and override the defaults in patchula.pkl."
---

Rules adjust policy for the dependencies they select. They apply in order, and
a later rule's values replace an earlier one's, whole lists included. A field
left at `null` changes nothing.

```pkl
rules {
  new Rule {
    note = "Patch updates merge themselves once checks pass."
    select { updates { "patch" } }
    apply { merge = true }
  }
  new Rule {
    note = "One PR for the eslint family."
    select { packages { "eslint"; "glob:@eslint/*"; "glob:eslint-plugin-*" } }
    apply { group = "eslint" }
  }
  new Rule {
    note = "Leave the Kafka compatibility pins alone."
    select { files { "glob:compat/**" } }
    apply { active = false }
  }
}
```

A selector's fields combine with AND. Within one list, patterns combine with
OR. An empty list means "any".

| Selector | Matches |
|---|---|
| `packages` | registry identities, such as `@types/node` or `com.google.guava:guava` |
| `dependencies` | names as written in the file |
| `managers` | manager names, such as `npm` or `github-actions` |
| `files` | paths in the repository |
| `updates` | `major`, `minor`, `patch`, `lockfile`, `digest` or `pin` |
| `sources` | sources, such as `npm` or `docker` |
| `kinds` | dependency [kinds](/guide/managers/#kinds), such as `production`, `action` or `tool` |
| `current` | the current version, through `semver:` or `regex:` |

Patterns are case-sensitive, path-aware globs (`/` is a separator), optionally
written `glob:...`, or Rust regexes written `regex:...`. A leading `!` excludes.
A list made only of exclusions matches everything they do not exclude. Version
filters must say which syntax they use: `current = "semver:<2"` or
`current = "regex:^0\\."`. A `semver:` range is read in the dependency's own
versioning, so npm and Cargo ranges keep their own meanings, and a versioning
scheme without ranges, such as loose tags, rejects the filter. Manager, source,
update and kind values are closed lists, so a typo is an error.

Both adding a version pin and adding a digest count as `pin`. `lockfile` is
[lockfile maintenance](/guide/lockfile-maintenance/), a refresh of whole
lockfiles, which is off by default and which
[only some selectors match](/guide/lockfile-maintenance/#which-rules-apply).

## What a rule can change

| Field | Effect |
|---|---|
| `active` | `false` stops updates for the selected dependencies |
| `versions` | `exact` pins, `preserve` keeps and shifts ranges (and moves the lockfile alone for releases inside them), `widen` extends ranges to include the new version; the default is `exact`, with a built-in `preserve` rule for npm, Bun, Cargo, pyproject, Bundler and Composer |
| `channel` | `stable`, or `lts` for the line the source's catalog marks `lts` |
| `digest` | `false` opts out of digest pinning |
| `merge` | allow [auto-merge](/guide/auto-merge/) |
| [`group`](/guide/grouping/) | updates with the same group share a PR; `""` forces separate PRs, and keeps a dependency out of its [Pkl package's repository group](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies) |
| `labels`, `commitPrefix` | PR labels and commit message prefix |
| `releaseNotes`, `bodyNotes` | release notes in the PR body, and extra lines of your own |
| `waitHours` | release-age wait in whole hours; `0` turns it off |
| `windows` | when proposals may be created; an empty list means any time, or once a day for `lockfile` updates, which are [weekly by default](/guide/lockfile-maintenance/#when-it-runs) |
| `skipPrLimits` | `true` opens the PR even when [`prs.concurrent` or `prs.perHour`](/guide/pull-requests/#limits-and-holds) is reached; a PR with several updates needs it on all of them |
| `permitted` | a version filter targets must match, such as `"semver:^24"`. It replaces the [default prerelease policy](/guide/lookup-policy/#prereleases), so matching prereleases qualify too. |

Windows are five-field cron expressions in an IANA timezone; weekdays count
0 or 7 for Sunday and 1 for Monday. Each time an expression names opens a turn:

- The first run after that time proposes and updates PRs.
- Later runs hold them until the next time comes round, so `"0 3 * * *"` means
  once a day, after 03:00, however often the Count runs (server sweeps,
  webhooks or a CI schedule).
- An expression that covers a range, such as every minute of a morning, lets
  every run in that range propose.

Windows decide when updates are proposed, not when they merge: a PR whose
checks pass later still merges. A repository's first run, before the Count has
recorded one, proposes only if it falls on one of the window's minutes.

```pkl
defaults {
  windows {
    new Window {
      cron { "0 3 * * 1" }   // once a week, after 03:00 on Mondays
      zone = "Europe/London"
    }
  }
}
```

Preview the combined rules with `patchula run --dry-run --dir .`. If an expected update disappears, [check the matching rules and waits](/troubleshooting/missing-updates/).
