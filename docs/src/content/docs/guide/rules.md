---
title: "Rules and selectors"
description: "Choose dependencies by file, package, manager or update type and override the defaults in patchula.pkl."
---

Rules adjust policy for the dependencies they select. [Precedence](#precedence)
explains how they combine with defaults and security overrides.

```pkl
rules {
  new Rule {
    note = "Patch updates merge themselves once checks pass."
    select { updates { "patch" } }
    apply { merge = true }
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

## Precedence

The Count works out policy for each dependency and update type. Later steps
override earlier ones.

1. **Defaults.** The schema's [`defaults`](/guide/configuration/#defaults),
   with your amendments.
2. **Loose declarations.** Runtime constraints (`engines.node`, Terraform
   `required_version`) and mise tools at a
   [partial version, `latest` or `lts`](/guide/mise/#partial-versions-and-latest)
   start at `versions = "preserve"`, whatever `defaults.versions` says.
3. **Built-in rules.** These fast-track
   [reference data](/guide/configuration/#reference-data), set `preserve` for
   npm, Bun, Cargo, pyproject, Bundler and Composer, and turn
   [lockfile maintenance](/guide/lockfile-maintenance/) off.
4. **Your rules,** in declaration order. They can change anything above,
   including pinning a loose declaration with `versions = "exact"`.
5. **`security.apply`,** for updates with
   [security priority](/guide/security/#which-fixes-get-priority).

After matching your rules, the Count handles two special cases.

- **Peer dependencies** ignore `versions` from defaults and rules. A peer
  range [widens at a new major](/guide/versioning/#the-default-depends-on-the-ecosystem),
  and an exact peer is bumped in place.
- **Pkl repository groups** apply only when no rule or default has set `group`.
  See [Pkl packages](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies).

A committed [Cargo cooldown](/guide/lookup-policy/#cargos-cooldown) can also
raise `waitHours`. Security fixes are exempt from it.

### Replacing and clearing values

- A field left at `null` in `apply` changes nothing, so a later rule cannot
  use `null` to clear an earlier value.
- In `defaults`, `labels { "bot" }` appends to the existing list. In a new
  rule's `apply`, `labels`, `windows` and `bodyNotes` start at `null`. Assign
  a list with `labels = new Listing { "frontend" }`.
- Each value you set in a rule replaces the previous value, including whole
  lists. For example, `windows = new Listing {}` clears earlier schedule windows.
- `group = ""` forces a separate PR.
- Writing `rules { ... }` appends your rules after the built-in ones.
  Assigning `rules = new Listing { ... }` removes the built-in rules.

### A worked example

```pkl
defaults {
  waitHours = 48
  labels { "bot" } // added to the default "dependencies"
}
rules {
  new Rule {
    select { packages { "lodash" } }
    apply {
      waitHours = 72
      group = "utils"
      labels = new Listing { "frontend" }
    }
  }
}
```

For a direct npm dependency on `lodash`, the built-in npm rule keeps the range
and your rule sets the wait, group and labels.

| Setting | From defaults | After rules | With security priority |
|---|---|---|---|
| `versions` | `exact` | `preserve` (built-in npm rule) | `preserve` |
| `waitHours` | 48 | 72 | 0 |
| `group` | unset | `utils` | `""`, its own PR |
| `labels` | `dependencies`, `bot` | `frontend` | `frontend`, plus `security` |
| `commitPrefix` | `chore(deps):` | `chore(deps):` | `fix(deps):` |

The `security` label comes from `security.label`. The default `security.apply`
also clears schedule `windows`. To keep a rule's value for a security fix,
amend that one field. `security { apply { group = null } }` lets the fix join
`utils`.

## What a rule can change

| Field | Effect |
|---|---|
| `active` | `false` stops updates for the selected dependencies |
| [`versions`](/guide/versioning/#version-policies) | `exact` pins, `preserve` keeps or shifts ranges, `widen` extends ranges to include the target |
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
