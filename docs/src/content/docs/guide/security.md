---
title: "Security advisories"
description: "How the Count checks dependencies against OSV.dev and container images against their source repositories' advisories, and marks security updates."
---
The Count compares installed versions with advisories from
[OSV.dev](https://osv.dev) and checks image releases against their publishers'
GitHub advisories. He reports every confirmed fix. The kind and severity of
the finding decide which updates get security priority.

## Which fixes get priority

| What the update fixes | Security priority |
|---|---|
| A direct dependency or lockfile-only package | Any severity |
| The application release named in the image publisher's advisory | Any severity |
| An OS package or library inside an image, identified through its SBOM | High or critical |

By default, a single qualifying fix puts the whole update under `security.apply`.
An image update that fixes only moderate, low or unrated package advisories keeps its
ordinary group, wait, schedule and PR limits. For example, a moderate advisory
for the application moves a tag update ahead of the queue, while a moderate
fix in a bundled library alone leaves it in the queue. See
[how to check an image PR's priority](/troubleshooting/pull-requests/#an-image-pr-looks-routine-despite-a-security-fix).

## Security updates go first

The Count applies `security.apply` after your rules. By default an update with
security priority

- skips the ordinary release-age wait and schedule windows
- leaves its group
- uses `fix(deps):` in the commit and PR title, including for transitive fixes,
  image rebuilds and branches where only some occurrences of a package need
  the fix
- bypasses [`prs.concurrent` and `prs.perHour`](/guide/pull-requests/#limits-and-holds)

A new pin with security priority gets
[a branch of its own](/guide/pull-requests/#branch-names), so no other pin can
hold it back. The Count refreshes the vulnerable package's release list so a
new fix can appear immediately.

You can still set a security-specific wait or window. To enable a fix for a
disabled update type, set `active = true` in `security.apply`. Set
`merge = true` there to request [auto-merge](/guide/auto-merge/). A fix added
to a batch merges according to [`prs.batchMerge`](/guide/batch/#merging).

## The lowest fix

Your rules may hold every fix back: a `permitted` filter that stops below the
fixed release, or an LTS `channel` that the fix is not on. When no proposal
fixes as many advisories as some release could, the Count also proposes the
lowest release that fixes the most, and ignores `permitted` and `channel` to do
it. `active` and the release-age wait from `security.apply` still apply.

Say `permitted = "semver:<4.17.21"` keeps lodash at 4.17.20, which fixes one of
your two advisories, and 4.17.21 fixes both. The Count proposes 4.17.21. In the
same update track, the update that fixes more wins the branch. If the newest
permitted release already fixes everything, nothing extra is proposed.
`lowestFix = false` turns this off.

## What a security update looks like

The Count reports every confirmed fix, including a moderate, low or unrated
image package fix that leaves its update routine. Such a fix still appears
in the PR's collapsed advisory table, on the dashboard and in the report.

An update fixes an advisory when the current version is affected and the
target is not, judged from the advisory's affected ranges for that package. An
advisory whose ranges the Count cannot evaluate is never claimed as fixed.

- **Security PRs** open with a count of the vulnerabilities they fix and
  their severities. The collapsed table lists advisories by severity, with
  CVE IDs, summaries and fixed versions where available. The commit message
  ends in `[security]`. By default the PR also gets the `security` label.
  A [batch commit](/guide/batch/#merging) keeps its default prefix and has no suffix.
- **The dashboard** lists every known vulnerability first, with the update that
  fixes it or the release that would.
- **The CLI and dashboard** identify a same-tag rebuild by its new digest
  when listing the proposed fix.
- **The report** lists the advisories affecting each dependency under
  `metadata.advisories`. Security updates list their fixes in `fixes`. All
  image package fixes appear in `image.fixed`, including routine ones. See the
  [report reference](/reference/report/).
- **The terminal UI** marks security updates in red and names what they fix.

### Severity

The Count uses the advisory database's rating first. For example, he
reports Ubuntu's `medium` as moderate. If an OSV record has no rating, he
uses its CVSS vector. The score bands are low (0.1–3.9), moderate (4.0–6.9),
high (7.0–8.9) and critical (9.0–10.0).

- A record with vectors of several CVSS versions is scored by the newest:
  4.0, then 3.1 or 3.0, then 2.0.
- CVSS 2.0 has no critical band: 7.0–10.0 is high.
- A vector that doesn't parse is ignored. A score of 0.0 (CVSS's "none") has
  no severity, in any CVSS version.
- An advisory with no rating and no usable vector has no severity: the
  terminal shows it as `unknown`, PR tables as `unrated`, and the dashboard and
  report leave it out. It sorts after every rated advisory on the dashboard.

Severity orders the dashboard's vulnerabilities, most severe first. Only
the priority of image package fixes depends on severity.

The terminal lists each advisory once per package and version, with the
manifests that declare that version (named up to two, counted past that), so
a crate two workspace members depend on takes a single line.

## What gets checked

For a direct dependency the Count needs a supported public source and an
exact version. The table shows where he finds that version.

| Ecosystem | Packages |
|---|---|
| npm and Bun | registry packages, at the lockfile version or an exact declaration |
| Cargo | crates, at the `Cargo.lock` version |
| Go | modules, and the standard library at the `toolchain` line's version |
| PyPI | packages, at the lockfile version or an `==` pin |
| Maven, NuGet, RubyGems, Packagist | packages with an exact or locked version |
| GitHub Actions | actions pinned to a full version, such as `@v4.2.2` or a SHA with a `# v4.2.2` comment |
| mise | Go, and [tools from a package registry](#mise-tools), at the `mise.lock` version or a full declared version such as `3.0.0` |

The lower bound of a range can differ from the installed version.
Without a lockfile, a range alone gives no advisory result. Floating action
tags like `@v4`, other mise tools and Terraform providers are outside these
checks.

For container images the Count checks [release advisories](#container-image-releases)
from the source repository. For pinned images he also compares the OS packages
and libraries in the builds' [software bills of materials](#container-image-rebuilds) (SBOMs).

### mise tools

A tool installed with mise's `npm:`, `cargo:`, `pipx:`, `pypi:`, `gem:`,
`dotnet:` or `go:` backend is checked as the package it installs. So is a
short name when mise's registry lists one of those backends for it: `pnpm` is
checked as the npm package, even where mise downloads it from GitHub. Go
itself is checked as Go's standard library.

These tools have no advisory result:

- tools with none of those backends, such as `node` or `github:org/tool`
- `latest`, or a partial version such as `3` or `3.0`, unless `mise.lock`
  [records its version](/guide/mise/#partial-versions-and-latest)
- a tool with an option that can change which versions mise lists
- a tool the [project's settings](/guide/mise/#package-backends-and-the-projects-settings)
  could install from another registry
- a `go:` command outside its module's `cmd` directory, unless its path is the
  module itself or names the major version, as in
  `github.com/onsi/ginkgo/v2/ginkgo`

## Lockfile-only packages

A vulnerable registry package can appear in the lock without a declaration
of its own. The report, dashboard and TUI show these packages as
`transitive` with the direct dependencies that pull them in
(`via` in the [JSON report](/reference/report/)).

| Lock | What the Count can do |
|---|---|
| `Cargo.lock` | Propose a lockfile-only fix |
| `package-lock.json` | Propose a lockfile-only fix for supported formats. Registry packages must resolve from public npm or the registry selected by `.npmrc`. |
| `aube-lock.yaml` | Report the vulnerability and available fix. The lock lacks the ranges needed to verify the move. |

For [lockfile-only fixes](/guide/lockfiles/#lockfile-only-packages) the
Count chooses the lowest non-breaking version that fixes the most advisories,
skipping releases the registry marks yanked or deprecated. It also skips
update types your rules turn off and releases still inside a wait set in
`security.apply`, so a PR may fix only some of the advisories until the
fuller fix is allowed.
If a dependent's range excludes it or only a breaking release fixes the
issue, update the dependent first. Other transitive updates arrive through
a direct dependency or [lockfile maintenance](/guide/lockfile-maintenance/).

To report these vulnerabilities without proposing fixes, select
`kinds { "transitive" }` and set `apply { active = false }`.

## Container image releases

An application fix can appear in the publisher's GitHub advisories even
when OSV.dev has no record for the image. For the `docker` source with
Docker versioning, the Count looks for a newer tag of the same variant.
He identifies the GitHub repository from the current image's
`org.opencontainers.image.source` label or annotation, or from the project
behind a Docker Official Image. He then checks the tag in use against that
repository's published advisories. This check also works without a digest pin.

The Count matches the affected product to the image name or the project's
Go module. For a Go module below the repository root, the pinned image's
SBOM must also list that module. If the registry has removed the pinned
image, the Count never substitutes the source label of a later rebuild.
A shared repository and release numbers alone do not establish a match.

The tag must name one release. A tag like `3` can move between releases
when the publisher also tags `3.4.0`. The affected range must include the
current tag, and the publisher must offer the stated fix for the same image
variant. Each release line needs an unambiguous affected range and fix.
For example, `<= 3.4.0` fixed in `3.5.0` says nothing about `3.4.1`.
The Count skips the advisory if any range for this product is unclear,
since that range could include the proposed release. These checks also
run when only `security.apply` enables version updates.

Helm charts and other OCI artifacts are not checked this way. Answers stay
fresh for `http.advisoryFreshnessSecs`, as OSV's do. If GitHub returns
`404`, the Count has no advisory results for that repository. Other lookup
failures produce a warning on the image.

## Container image rebuilds

The Count reads the SBOM (software bill of materials) the publisher attached to
each digest and asks OSV.dev about the packages in each image. A fix requires
an active advisory for the old version that no longer applies in the new image.

The Count compares digests for proposed updates, whether the tag stays the
same or changes. A first pin has no previous digest to compare. A package
fix found through an SBOM can give a proposed update priority, but cannot
create a proposal for a version your rules already excluded.

SBOMs can be BuildKit attestations, OCI referrers or cosign attachments. The
Count checks every manifest and SBOM against its digest and never downloads
image layers. See [how SBOMs are found](/internals/image-sboms/#reading-an-sbom).

**OS packages.** The Count compares Debian, Ubuntu, Alpine, Wolfi and
Chainguard packages. He asks OSV.dev about the source package each binary
package comes from, or the package's own name when the SBOM gives no source.
The kernel source package (`linux`, from `linux-libc-dev`) is left out,
because a container never runs the image's kernel. RPM packages are not
compared yet.

**Application libraries.** The Count reads versioned package URLs for Go,
npm, Cargo, PyPI, Maven, NuGet, RubyGems and Composer from public image SBOMs.
This works even when the OS is unknown or the image has no OS packages.
A library must appear in both inventories under the same ecosystem and name.
A missing entry alone cannot establish that the publisher removed it.
A vulnerable copy left in the new image still counts as affected.

SBOMs are per platform. By default the Count compares `linux/amd64` only.
Add `linux/arm64` or any other platform to `security.imagePlatforms` to compare
it too, where both digests have it. With several platforms the state is the
worst of them. A fix on one platform counts unless the comparison is
`unreadable`. An image with none of the listed platforms, such as an
arm64-only build, is compared on the first platform its index lists instead,
on both digests.

### Read an image comparison

The PR lists confirmed fixes together, including the application's own
advisories, and flags newly introduced advisories. The Count combines
duplicate records before counting fixes. The report keeps package versions,
platforms and individual OSV IDs in `image.fixed`.

When the SBOM is the only evidence of a fix, a confirmed, active high or
critical OSV advisory can give the update [security priority](#which-fixes-get-priority).
If `security.apply` disables updates or digests, or its `permitted` filter
excludes the target tag, the update stays routine. The Count still reports
the comparison and leaves the ordinary schedule, group and PR limits in place.

| State | Meaning |
|---|---|
| `checked` | Both SBOMs read and the OS package lists compared |
| `partial-sources` | As `checked`, but the SBOM names no source packages |
| `no-os-packages` | The SBOM comes from Docker Scout, syft or apko and lists no OS packages |
| `no-sbom` | No SBOM for the old or the new digest (a warning) |
| `sbom-without-os` | The SBOM lists no OS packages, and its generator doesn't look for them (a warning) |
| `previous-unavailable` | The old digest, or its SBOM, is gone from the registry (a warning) |
| `os-not-covered` | The OS is one OSV.dev has no advisories for (a warning) |
| `unreadable` | A transient failure, such as a registry rate limit; retried next run |

The dashboard keeps image coverage gaps in a collapsed section under
"Images the Count can't vouch for". Each pin gets one reason, even when
the old digest is unavailable and the package list is missing. A gap can
appear before the first rebuild and does not block an update.

## Privacy

OSV.dev receives package names and versions, in batches. For images it never
receives a digest or an SBOM.

- A mise tool that the project's settings could install from another registry
  is never named to OSV.dev.
- Library names from credentialed registries or operator mirrors are not sent
  to OSV.dev.
- For public Docker Hub images, reads by digest try `mirror.gcr.io`, Google's
  mirror of Docker Hub, first. This spares Docker Hub's anonymous pull limit.
  Docker Hub is asked when the mirror lacks the content or answers with other
  bytes. An image covered by an operator
  [registry entry](/guide/private-registries/) never uses the mirror.

## Limits

- OSV listings stay fresh for `http.advisoryFreshnessSecs` (one hour by
  default), so a newly published advisory can go unseen during that interval.
  Set it to `0` to query on every run. The Count fetches details again when
  OSV reports a change.
- If OSV.dev is unavailable the run continues with a warning.
- An advisory whose affected ranges the Count cannot evaluate is never claimed
  as fixed.

### Request costs

Each platform adds manifest and SBOM requests on first use. The cache
retains package data by digest. Warm runs refresh stale OSV listings
and, after `http.registryFreshnessSecs` (one hour by default), referrer
listings and attestation tags. Missing digests,
referrer endpoints and attestation tags are retried after a day.

The Count fetches every potential fix in full to exclude withdrawn records
and combine aliases. He fetches details for up to five newly introduced
advisories.

## Configuration

```pkl
security {
  advisories = true    // check for known vulnerabilities
  label = "security"   // added to security PRs, "" adds none
  apply {              // overrides for updates with security priority
    waitHours = 0
    windows = new Listing {}
    group = ""
    commitPrefix = "fix(deps):"
  }
  lowestFix = true     // propose the lowest full fix past permitted and channel
  images = true        // compare pinned images' old and new SBOMs
  imagePlatforms = new Listing { "linux/amd64" }   // add "linux/arm64" to compare it too
  quietImages = new Mapping {   // image pattern = reason to silence its dashboard warning
    ["ghcr.io/acme/internal-*"] = "built from our own Wolfi base, scanned in CI"
  }
}
```

`advisories = false` turns off all advisory checks for a repository.
Even when another repository checks the same package and version in the
same run, this repository gets no advisory findings, security priority
or OSV warnings. This includes packages found only in a lockfile.

`images = false` turns off SBOM reads. The Count still checks the publisher's
release advisories, except for nested Go modules that require SBOM evidence.
With `images` on, `imagePlatforms` must list at least one platform. An image in
`quietImages`, matched like a dependency pattern, appears under "Silenced"
on the dashboard with your reason.
