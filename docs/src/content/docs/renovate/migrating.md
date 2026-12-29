---
title: "Migrating a config"
description: "Translate a renovate.json into a patchula.pkl by hand: presets that are already defaults, and the equivalent of common rules."
---
There is no automated converter. Most `renovate.json` files consist of a few
presets and rules, and those presets largely match the Count's defaults.
Translate the options you need by hand using the table below.

## Start from the defaults

`config:recommended`, `:semanticCommits`, `:dependencyDashboard`, `:pinAllExceptPeerDependencies`,
`helpers:pinGitHubActionDigests` and `docker:pinDigests` mostly describe what
the Count does without being asked: exact pins (npm, Bun, Cargo, `pyproject.toml`, Bundler and Composer default to `preserve` instead, and move the lockfile for releases a range already allows), digest pins for actions and
images, semantic commit prefixes, the dependency dashboard and one PR per
update, except that a Pkl package
[shares one](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies)
with its repository's other dependencies. A config with nothing in it is close.

```pkl
// patchula.pkl
amends "PatchulaConfig.pkl"
```

Read through the [defaults](/guide/configuration/#defaults) and keep what you
actually rely on. [Departures](/renovate/departures/) lists the defaults that
differ from Renovate's, such as the 24-hour release-age wait and digest pins.

## Option by option

| Renovate | Count Patchula |
|---|---|
| `extends` | `amends "org.pkl"` or `import` |
| `enabledManagers` | `managers` (Renovate names differ: `gomod` is `go`, `docker-compose` is `compose`, `pep621` and `poetry` are `pyproject` (`pip_requirements` has no equivalent), `helmv3` is `helm`) |
| `ignoreDeps` | `ignore`, with globs and regexes |
| `ignorePaths` | `exclude` |
| `managerFilePatterns` | `files` (adds to the manager's built-in files, as Renovate does; narrow with `exclude`) |
| `packageRules` | `rules` |
| `matchPackageNames` | `select { packages { ... } }` |
| `matchDepNames` | `select { dependencies { ... } }` |
| `matchManagers`, `matchDatasources` | `select { managers }`, `select { sources }` |
| `matchFileNames` | `select { files }` |
| `matchUpdateTypes` | `select { updates }` (`pinDigest` is `pin`) |
| `matchDepTypes` | `select { kinds }` |
| `matchCurrentVersion` | `select { current = "semver:..." }` |
| `allowedVersions` | `apply { permitted = "semver:..." }`. Check whether the filter [allows prereleases](/guide/lookup-policy/#prereleases) before enabling auto-merge. |
| `enabled: false` | `apply { active = false }` |
| `groupName` | `apply { group = "..." }` |
| `automerge` | `apply { merge = true }` |
| `rangeStrategy` | `apply { versions = "exact" \| "preserve" \| "widen" }` |
| `pinDigests: false` | `apply { digest = false }` |
| `minimumReleaseAge` | `apply { waitHours = 72 }` |
| `schedule`, `timezone` | `windows { new Window { cron { ... } zone = "..." } }` |
| `labels`, `addLabels` | `labels` |
| `semanticCommitType`, `commitMessagePrefix` | `commitPrefix` |
| `prBodyNotes` | `bodyNotes` |
| `fetchChangeLogs: "off"` | `releaseNotes = false` |
| `prConcurrentLimit`, `prHourlyLimit` | `prs { concurrent; perHour }` |
| `branchPrefix` | `prs { branch }` |
| `rebaseWhen` | `prs { rebase = "conflicts" \| "behind" }` |
| `dependencyDashboard` | `prs { dashboard = false }` turns off the dashboard, which is on by default |
| `lockFileMaintenance` | a rule that turns on the [`lockfile` update type](/guide/lockfile-maintenance/) |
| `postUpdateOptions: ["gomodTidy"]` | nothing: the Count [always tidies](/ecosystems/go/#gosum) |
| `customManagers` (regex) | `extractors` |
| `regexManagers` capture `depName` | capture `dependency` |
| `currentValue` | `current` |
| `currentDigest` | `digest` |
| `extractVersion` | `extract` |
| `datasourceTemplate`, `depNameTemplate`, `packageNameTemplate`, `versioningTemplate` | `source`, `dependency`, `package`, `scheme` |

Watch for these when translating (the [configuration guide](/guide/configuration/)
has the details):

- A later rule replaces an earlier one's lists instead of merging them.
- Empty `group` means separate PRs.
- Zero is never "unlimited"; use `null`.
- `concurrent` is 10 by default, so the first run on a neglected repository
  opens ten ordinary PRs and lists the rest on the dashboard. Updates with
  [security priority](/guide/security/#which-fixes-get-priority) bypass this
  limit, so a first run can open more than ten.

## A worked example

```json title="renovate.json"
{
  "extends": ["config:recommended"],
  "schedule": ["before 6am on monday"],
  "packageRules": [
    {
      "matchUpdateTypes": ["minor", "patch"],
      "matchCurrentVersion": "!/^0/",
      "automerge": true
    },
    {
      "matchPackageNames": ["/^@vitest//", "vitest"],
      "groupName": "vitest"
    }
  ]
}
```

becomes

```pkl title="patchula.pkl"
amends "PatchulaConfig.pkl"

defaults {
  windows {
    new Window { cron { "* 0-5 * * 1" } }
  }
}
rules {
  new Rule {
    select {
      updates { "minor"; "patch" }
      current = "!semver:<1"
    }
    apply { merge = true }
  }
  new Rule {
    select { packages { "vitest"; "glob:@vitest/*" } }
    apply { group = "vitest" }
  }
}
```

Then check it:

```sh
patchula config check .
patchula run --dry-run owner/repo
```

The [examples](https://github.com/sweepies/count-patchula/tree/main/examples)
directory has a dozen real configs translated this way.

## Things that do not carry over

Presets, onboarding, config migration, `postUpgradeTasks`, replacement PRs and
platforms other than GitHub have no equivalent. Of `hostRules`, only the
credentials for supported lookups carry over, as operator
[`registries`](/guide/private-registries/) in the settings file rather
than the repository config. Renovate's `vulnerabilityAlerts` reads Dependabot
alerts. The Count checks [OSV.dev and image publishers' GitHub advisories](/guide/security/)
by default. The [compatibility matrix](/renovate/compatibility/) lists
everything. A `# renovate:` comment used by a regex manager can stay in your
files. Your Pkl extractor can match it.
