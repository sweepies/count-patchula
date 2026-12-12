---
title: "Release age and channels"
description: "How the Count picks the version to propose: update classes, the release-age wait, prereleases, ranges and Node release channels."
---
For each dependency, the Count considers major, minor and patch updates
separately. He picks the newest permitted release old enough to qualify,
excluding deprecated and yanked versions. See [security overrides](/guide/security/#the-lowest-fix)
for exceptions.

## Prereleases

The Count recognises prerelease versions (`2.0.0-rc.1`, `3.0rc1`,
`1.5-beta1`) and upstream prerelease flags. For container tags, suffixes
starting with `-rc`, `-alpha`, `-beta`, `-pre` or `-preview` identify a
prerelease. The [image variant](/guide/versioning/#docker-tags) stays
intact, so `1.0.0-rc.1-alpine` can move to `1.0.0-alpine`.

A stable version normally stays on stable releases. A `permitted` filter
can opt in explicitly.

| Filter | Opts in? |
|---|---|
| `regex:-rc\.` or `regex:nightly` | Yes, when removing the prerelease part removes the match |
| `regex:^2\.` or `regex:-alpine$` | No. Both can match the stable version too. |
| `semver:>=3.0.0-rc.1` or `semver:[1.0-beta1,2)` | Yes, for matching prereleases |
| `semver:^2`, `semver:[1,2)` or a negated filter | No |

A source flag alone has no prerelease text for a regex to match.

An npm prerelease that a stable release on its `major.minor` line has passed
is never a candidate: from `2.1.0-rc.1`, once `2.1.3` is out, `2.1.2-pre.7`
is not offered even while `2.1.3` waits out its release age. Prereleases of
the line's newest patch or later, those on a line with no stable release,
and those a dist-tag names stay candidates.

The current version comes from the lockfile when there is one. An npm range on
its own only tells the Count which class an update belongs to; he never
pretends the range's floor is what you have installed.

## The release-age wait

With the default `waitHours = 24`, a release published at 10:00 UTC today
becomes eligible at 10:00 UTC tomorrow. The next run can propose it.

- Releases the registry gives no date have no wait. `waitHours = 0` turns
  the wait off.
- A release whose date the Count could not read, because the request for it
  failed or the registry has not described it yet, waits until a later
  lookup reads one; the report lists it as a notice. Go, Maven and NuGet
  date releases one by one, not just the newest, so a new patch release on
  an older line waits like any other.
- [Reference data](/guide/configuration/#reference-data), such as CA root
  bundles, has no wait by default.
- Versions you already use, and versions pinned in lockfiles, are never held
  back by age.
- The report lists held-back releases with `publishedAt`, `eligibleAt` and
  `updateType`, even when nothing is eligible yet. The [dashboard](/guide/dashboard/)
  shows them too, with a box to create one early.
- One instant per batch decides eligibility, so every repository in a run sees
  the same answer.

### Cargo's cooldown

For crates.io updates, Cargo’s committed minimum publish age sets a floor
under `waitHours`. The Count reads `registry.global-min-publish-age`,
`registry.min-publish-age` and `registries.<name>.min-publish-age` from
applicable `.cargo/config.toml` and `.cargo/config` files. The strictest
duration wins, rounded up to hours. A month is 2,629,746 seconds.

- A dashboard click cannot waive the floor. A committed
  `resolver.incompatible-publish-age = "allow"` cannot lower it either.
- Unsupported includes, invalid TOML or invalid durations block affected
  crates.io lookups and lockfile jobs.
- Security fixes can bypass the floor. Only a job requiring that exception
  runs Cargo with `resolver.incompatible-publish-age = "allow"`.
- The Count passes the longer wait to Cargo for direct and transitive
  updates and maintenance. Rust before 1.100 ignores those variables.
  The Count still checks direct targets and warns about transitive crates.

### GitHub release dates

GitHub tags take their date from the matching release's publication time, then
from an annotated tag's tagger date. A lightweight tag with no release is
undated. Commit timestamps are never used: a commit made months ago and tagged
today is a release from today.

```pkl
rules {
  new Rule {
    note = "Our own packages can skip the wait."
    select { packages { "glob:@acme/*" } }
    apply { waitHours = 0 }
  }
}
```

## Ranges, peers and providers

How a declaration is rewritten, peer ranges, Cargo floors and Terraform
constraints included, is under [version policies](/guide/versioning/#version-policies).

## Release channels

Newest stable is the default. `channel = "lts"` follows the line the source's
catalog marks with an `lts` dist-tag. For mise's `node`, the Count reads the
LTS line from `mise ls-remote node lts`. Any other source whose catalog carries an
`lts` dist-tag works the same way:

```pkl
rules {
  new Rule {
    note = "Use Node LTS"
    select {
      managers { "mise" }
      packages { "node"; "core:node" }
      kinds { "tool" }
    }
    apply { channel = "lts" }
  }
}
```

Candidates stay on the `lts` tag's major line. The release-age wait and
`permitted` filters still apply. If the catalog has no `lts` dist-tag, or its
value does not parse as a version, the Count reports it rather than quietly
falling back to stable.

To stay on a fixed line for something that is not Node itself, such as
`@types/node`, say so with a filter:

```pkl
rules {
  new Rule {
    select { packages { "@types/node" } }
    apply { permitted = "semver:^24" }
  }
}
```
