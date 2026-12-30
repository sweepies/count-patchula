---
title: "Migrating a config"
description: "Translate a renovate.json into a patchula.pkl by hand: presets that are already defaults, and the equivalent of common rules."
---
There is no automated converter. Check that the Count can run on your
repository, then translate the options you use by hand.

## Preflight

- **Platform.** The Count opens pull requests on GitHub.com only. The
  [CLI](/guide/local/) can update a local checkout from anywhere else.
- **Managers and lockfiles.** Find each one you use in the supported
  [managers](/renovate/compatibility/#managers) and
  [lockfiles](/renovate/compatibility/#lockfiles). Some lockfiles can't be
  regenerated, including `poetry.lock` and `packages.lock.json`.
- **Registries.** Check [registry selection](/renovate/compatibility/#registry-selection)
  for your ecosystems. Private registry credentials move to the operator's
  [`registries`](/guide/private-registries/) settings.
- **Committed credentials.** A repository that commits a recognized registry
  credential is refused as a whole, with no lookups and no branches. Examples
  include a literal `_authToken` in `.npmrc` and a registry URL containing a
  user and password. Remove these first, using the
  [list of checked files and keys](/guide/private-registries/).

## Start from the defaults

`config:recommended`, `:semanticCommits`, `:dependencyDashboard`,
`:pinAllExceptPeerDependencies`, `helpers:pinGitHubActionDigests` and
`docker:pinDigests` mostly describe what the Count already does, so an empty
config is close. Keep what you rely on from the
[defaults](/guide/configuration/#defaults), and check the
[departures](/renovate/departures/#explicit-defaults) that change your pull
requests.

```pkl
// patchula.pkl
amends "PatchulaConfig.pkl"
```

## Option by option

The [compatibility matrix](/renovate/compatibility/) lists manager, datasource
and versioning names, and features with no direct option.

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
| `ignoreUnstable: false` | `apply { permitted = "regex:.*" }`, which [allows prereleases](/guide/lookup-policy/#prereleases) |
| `separateMajorMinor` and friends | nothing, one PR per update line is the default |
| `pinDigests: false` | `apply { digest = false }` |
| `minimumReleaseAge` | `apply { waitHours = 72 }` |
| `schedule`, `timezone` | Use [`defaults.windows`](#a-worked-example) for the repository or [`apply.windows`](#a-schedule-for-one-rule) for a package rule. |
| `labels`, `addLabels` | Append with `defaults { labels { "bot" } }`. A rule replaces the list with `apply { labels = new Listing { "frontend" } }`. |
| `semanticCommitType`, `commitMessagePrefix` | `commitPrefix` |
| `prBodyNotes` | `apply { bodyNotes = new Listing { "Check the release notes." } }` |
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
| `currentDigest` | [`digest`](/guide/extractors/#digests), an image digest or the commit of a GitHub or forge tag |
| `extractVersion` | `extract` |
| `datasourceTemplate`, `depNameTemplate`, `packageNameTemplate`, `versioningTemplate` | `source`, `dependency`, `package`, `scheme` |

Check these [defaults](/guide/configuration/#defaults) when translating.

- A later rule [replaces an earlier rule's lists](/guide/rules/#replacing-and-clearing-values).
- Empty `group` means separate PRs.
- Set a PR limit to `null` for unlimited. Zero is invalid.
- `waitHours` is 24 by default. `windows` take cron expressions, with no
  natural-language schedules.
- `perHour` is unlimited by default. A rule skips both PR limits with
  `skipPrLimits`.
- `pinDigests` is `digest`, on by default for actions and images. Workflows
  listed in [`actions.lock`](/renovate/departures/#actions-lock-pinning) get
  no new step-level SHA pin.
- `concurrent` is 10 by default, so the first run on a neglected repository
  opens ten ordinary PRs and lists the rest on the dashboard. Updates with
  [security priority](/guide/security/#which-fixes-get-priority) bypass this
  limit, so a first run can open more than ten.

### A schedule for one rule

To schedule only Vitest updates, put the window in the rule's `apply` block.
This window opens each Monday at 03:00 London time. The Count proposes
updates on the [first run after it opens](/guide/rules/#what-a-rule-can-change).

```pkl
rules {
  new Rule {
    select { packages { "vitest"; "glob:@vitest/*" } }
    apply {
      windows = new Listing {
        new Window {
          cron { "0 3 * * 1" }
          zone = "Europe/London"
        }
      }
    }
  }
}
```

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
[`registries`](/guide/private-registries/) in the settings file. Renovate's
`vulnerabilityAlerts` reads Dependabot alerts, while the Count checks
[OSV.dev and image publishers' GitHub advisories](/guide/security/) by default.
A `# renovate:` comment used by a regex manager can stay in your files, and a
Pkl extractor can match it.
