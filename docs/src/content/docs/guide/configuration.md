---
title: "Configuration basics"
description: "Configure Count Patchula with patchula.pkl: where the config lives, sharing policy across repositories, defaults, rules and custom extractors."
---
The Count reads [Pkl](https://pkl-lang.org), evaluated in process. A repository's
config amends the `PatchulaConfig.pkl` schema, and every field it leaves
alone keeps the schema's default. There is no JSON reader, no preset system and
no migration tool. If you are coming from Renovate, see [migrating a
config](/renovate/migrating/).

## Where the config lives

For GitHub runs, commit `patchula.pkl` at the repository root on the default
branch. This opts the repository in for named lookups and runs, `--all-repos`
and the server.

For a local `lookup`, `tui` or `apply` without that file, an interactive
terminal offers three choices. Use the defaults once, write a starter file
or quit. In automation, supply `--default-config` or create `patchula.pkl`
first. A local `run --dry-run --dir` needs the file.

```pkl
// patchula.pkl
amends "PatchulaConfig.pkl"

prs {
  concurrent = 5
}
defaults {
  labels { "bot" } // added to the default "dependencies"
}
```

Amending an existing list, as in `defaults { labels { "bot" } }`, adds to it.
In a [rule's `apply` block](/guide/rules/#replacing-and-clearing-values),
assign a new list with `labels = new Listing { "bot" }`.

The schema does not have to be committed. When the Count evaluates a config he
supplies `PatchulaConfig.pkl` himself. Vendor it for completion in an editor;
a vendored copy is the one that gets evaluated, so keep it current with the
Count you run:

```sh
patchula config schema > PatchulaConfig.pkl
patchula config check .            # a file or a repository directory
patchula config check --json .     # a versioned validation envelope
```

Configuration errors exit 2; the [CLI reference](/reference/cli/) lists every exit code.

## Sharing policy across repositories

Organization policy is ordinary Pkl composition: one module amends the schema,
and repositories amend that module.

```pkl
// org.pkl
amends "PatchulaConfig.pkl"

prs { concurrent = 8 }
defaults { releaseNotes = false }
```

```pkl
// patchula.pkl
amends "org.pkl"

prs { perHour = 2 }
```

Local `import` works too. Remote imports, package imports, environment
variables and other external reads are disabled, so validation needs no
network and no Pkl executable, and two machines always agree on what a config
means.

## Defaults

A minimal config inherits the [schema defaults](/reference/configuration/).

| Setting | Default behavior |
|---|---|
| Discovery | All managers use their built-in file patterns. |
| [Versions](/guide/versioning/#the-default-depends-on-the-ecosystem) | Most versions are pinned exactly. npm, Bun, Cargo, pyproject, Bundler and Composer keep ranges. npm peer ranges can widen. Runtime constraints and mise requests such as `3.0`, `latest` and `lts` stay flexible. |
| Digests | Pin actions (`actionDigests`), images and OCI charts (`imageDigests`). |
| [Release age](/guide/lookup-policy/) | Wait 24 hours for dated releases. |
| [Branches](/guide/pull-requests/) | Use `patchula/` and rebase on conflicts. Updates usually get separate PRs. Pins and [Pkl packages](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies) can share branches. |
| PR contents | Include release notes, label `dependencies` and prefix commits with `chore(deps):` or `fix(deps):` for updates with security priority. |
| [Limits](/guide/pull-requests/#limits-and-holds) | Up to 10 ordinary PRs open at once, no hourly cap or schedule window. Updates with [security priority](/guide/security/#which-fixes-get-priority) bypass the caps but still follow `security.apply`. |
| [Auto-merge](/guide/auto-merge/) | Only [reference data](#reference-data) such as CA root bundles, which also skips the age wait. |
| [Dashboard](/guide/dashboard/) | Enabled. Set `prs { dashboard = false }` to turn it off. |

The Count excludes `node_modules`, `bower_components`, `vendor`, `.git`,
`test`, `tests`, `__tests__`, `__fixtures__`, `fixtures` and `examples`
at any depth.

## Rules

Use [rules and selectors](/guide/rules/) to change policy for matching dependencies. [Precedence](/guide/rules/#precedence) explains how defaults, built-in rules, your rules and `security.apply` combine. For example, you can [group related packages](/guide/grouping/), choose a [release channel](/guide/lookup-policy/#release-channels) or enable [auto-merge](/guide/auto-merge/).

[See all fields a rule can change](/guide/rules/#what-a-rule-can-change).

## Reference data

Some packages ship data rather than code: CA root bundles, the time zone
database and the public suffix list. They only help while they are current.
When a certificate authority is distrusted, a client that bundles its own roots
keeps trusting it until that package is updated.

So these packages also have the kind `reference-data`, and the schema's first
rule fast-tracks them: no release-age wait, no schedule window, a PR of their
own, and [auto-merge](/guide/auto-merge/) once checks pass. Failing checks,
required reviews and branch protection still stop the merge.

| Ecosystem | Packages |
|---|---|
| Python | `certifi`, `tzdata`, `pytz`, `publicsuffixlist` |
| Rust | `webpki-roots`, `webpki-root-certs`, `chrono-tz`, `psl` |
| Go | `golang.org/x/crypto/x509roots/fallback` |
| npm | `psl`, `tldts` |
| Ruby | `tzinfo-data`, `public_suffix` |
| PHP | `composer/ca-bundle` |

Your rules [apply after it](/guide/rules/#precedence) and can change it.

```pkl
rules {
  new Rule {
    note = "Review root bundle updates by hand."
    select { kinds { "reference-data" } }
    apply { merge = false; waitHours = 24 }
  }
}
```

:::caution
Assigning `rules = new Listing { ... }` [removes every built-in
rule](/guide/rules/#replacing-and-clearing-values): this one, the `preserve`
default for npm, Bun, Cargo, pyproject, Bundler and Composer, and the one that
keeps [lockfile maintenance](/guide/lockfile-maintenance/) off.
:::

Root certificates inside container images come from the image's
operating system packages; the Count only sees the image's digest change, so
those are not covered.

## Pull requests and lockfiles

```pkl
prs {
  concurrent = 10        // open PRs at once (10 by default); null is unlimited
  perHour = 4            // new PRs per hour; null (the default) is unlimited
  dashboard = true       // keep a Dependency Dashboard issue (on by default)
  branch = "patchula/"   // branch prefix
  rebase = "behind"      // rebase whenever the base moves, not only on conflict
  batchMerge = false     // let the batch PR auto-merge
}
lockfiles {
  npmEngine = "aube"     // or "npm" for package-lock.json
}
```

:::tip
Limits are positive integers or `null`. Zero is rejected, because zero meaning
"unlimited" is a trap.
:::

See [branches and PRs](/guide/pull-requests/),
[batching](/guide/batch/), [lockfiles](/guide/lockfiles/) and
[lockfile maintenance](/guide/lockfile-maintenance/).

## Choosing files and managers

`managers` lists the active managers and `exclude` the excluded paths. Both
start out full, so assign a `new Listing` to replace them: amending with
`managers { ... }` adds to the defaults instead. A `files` entry adds paths to
one manager's built-in file selection: the manager reads the files it finds on
its own plus the ones listed. `ignore` lists dependency names to leave alone,
with the same pattern syntax.

```pkl
managers = new Listing { "npm"; "github-actions"; "mise" }
exclude { "generated/**" }
files {
  new FileSet {
    manager = "dockerfile"
    paths { "docker/*.Dockerfile" }
  }
}
ignore { "glob:@internal/*" }
```

To read a directory the defaults exclude, such as a real app under
`examples/`, amend `exclude` with a `!` entry. It keeps every default and
re-includes only the paths it matches:

```pkl
exclude { "!examples/app/**" }
```

Assigning `exclude = new Listing { ... }` drops the defaults, so list any you
still want.

`exclude` wins over `files`: a path that `exclude` matches is read by no
manager, even when a `files` entry lists it. To narrow a manager's built-in
selection, exclude the paths it should skip:

```pkl
exclude { "legacy/**/Dockerfile" }
```

`useVersionsHost = false` skips the public
[mise-versions](/guide/sources/#mise-versions-host) mirror, for GitHub releases and
tags and for the mise lookups that mise runs, and reads every catalog from its
upstream.

## Custom extractors

For versions in files the built-in managers miss, [define a custom extractor](/guide/extractors/).

## Diagnostics

Every field is checked. Pkl catches type errors; the Count then validates enum
values, regexes, globs, templates, version filters, cron expressions,
timezones, branch prefixes and limits. Errors name the file and field, and
point at the exact assignment when it is in the checked file.

The Count evaluates Pkl as strictly as `pkl` itself. If a config fails with
`Cannot find property` or a type error, `pkl eval` on the same file rejects it
too. If you keep a copy of `PatchulaConfig.pkl` or `PatchulaSettings.pkl` beside
your config, replace it when you upgrade the Count: the copy overrides the
built-in schema, and an old one can reject settings the new version accepts.

:::caution[One pklr quirk]
Inside listings, write the class explicitly (`new Rule`,
`new Extractor`, `new FileSet`, `new Window`). An anonymous `new { ... }` does
not always pick up the class's defaults.
:::

## Examples

The [examples directory](https://github.com/sweepies/count-patchula/tree/main/examples)
holds configs translated from real repositories' Renovate setups, written by
hand from their own `renovate.json` files. Opaque preset names were not
expanded, so they show the Count's defaults wherever a source only named a
preset.
