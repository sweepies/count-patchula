---
title: "Image SBOM advisories"
description: "How the Count compares container image SBOMs through OSV.dev to find the advisories a digest update fixes."
---
When a pinned image's digest is replaced, the Count compares the OS packages and libraries
in the old and new digests' SBOMs through OSV.dev. The user-facing behavior is
in [container image rebuilds](/guide/security/#container-image-rebuilds);
this page covers how it is built.

OSV.dev supplies the package advisories. The source repository supplies application release advisories separately. No image layer is ever read, and
no package list is stored outside the HTTP cache.

## Where it runs

The engine's `image` phase runs after digests are resolved and before the
report is assembled, for repositories with `security.advisories` and
`security.images` on. For every pinned Docker or OCI dependency it collects the
current digest and each new digest a proposal will pin (a same-tag digest
update, or a tag update's `newDigest`), and reads one SBOM per digest and
platform in `security.imagePlatforms` (`linux/amd64` by default), 16 at a
time. The current digests are known before the lookup, so their SBOMs are read
alongside catalog lookups, including any fallback platform needed to
identify the application. The `image` phase reads new digests and any
additional platforms those digests require. If a digest has none of the
configured platforms, the Count reads the first platform listed in its
index across all the dependency's digests.

For proposed replacements, OSV's `querybatch` requests carry each package's
ecosystem (such as `Debian:12` or `Go`), name and version. OSV receives no
image digest or SBOM. The Count then reads full records by advisory ID
(see [Comparing](#comparing)).

The current digest is read even without a replacement, so the dashboard can
list an image whose SBOM gives nothing to compare before its first rebuild.

## Reading an SBOM

`patchula_datasource::Client::image_sbom` (`crates/datasource/src/images.rs`)
returns `Found`, `Missing`, `NoPlatform` (the index has no such platform; it
carries the first platform the index does list, skipping attestations) or
`Gone` (the registry answers 404 for the digest). Docker Official Images, and
most images built with `docker buildx --sbom`, keep their SBOM in a BuildKit
attestation in the image index. `actions/attest-sbom` pushes a referrer.
The sources are tried in this order:

1. GET the manifest by digest and check its SHA-256. An index is searched for
   the platform's manifest and for the attestation manifests whose
   `vnd.docker.reference.digest` is that manifest, each in turn; a layer with
   `in-toto.io/predicate-type` naming SPDX 2.x (`https://spdx.dev/Document` or
   `https://spdx.dev/Document/v2.*`) is the SBOM. A single manifest has no
   platform list, so its config blob is read, checked against its digest and
   reduced to its `os`, `architecture` and `variant`; one that differs from the
   requested platform is `NoPlatform`.
2. Otherwise OCI 1.1 referrers: `GET /v2/<repo>/referrers/<digest>` for the
   platform digest and the index digest at once (following same-origin
   `Link: rel="next"` pages). When a registry answers 400, 404, 405 or 501
   (GHCR returns 404), the OCI 1.1 fallback tag `sha256-<digest>` joins the
   cosign HEAD batch below. Each candidate descriptor in a referrers index is
   filtered by its predicate-type annotation or artifact type (Sigstore bundles
   with `dsse-envelope` content, direct SPDX artifacts, or in-toto/DSSE
   referrers; non-SBOM bundles such as SLSA provenance are skipped without
   fetching their manifests). Each matching referrer manifest is checked against
   its digest and its `subject.digest`, and any attestation layer (Sigstore
   bundle, DSSE or in-toto) must name the digest it was found for in its in-toto
   `subject`.
3. Otherwise the cosign tags: `sha256-<digest>.att` for the platform digest,
   then the index digest, then `.sbom` for both. A HEAD comes first, so a
   missing tag costs nothing against pull limits. Any OCI 1.1 fallback tag
   HEADs and the four cosign HEADs are sent at once, since most tags are
   missing, and their answers are taken in order: referrers (platform, then
   index), then `.att`, then `.sbom`. The first source that yields an SBOM
   wins, and an error ahead of it fails the read. A tag's manifest is read by
   the digest in `Docker-Content-Digest` (from the HEAD, or else from the GET)
   and checked against it; a registry that sends neither has its tag skipped.
   An `.att` layer must be an SPDX in-toto statement, optionally in a DSSE
   envelope or Sigstore bundle, whose subject is the digest it was found for.
4. Each blob's SHA-256 is checked against its digest.

Every manifest and blob above that is addressed by digest is read through
`Client::content`. A tag's manifest read by GET, when the HEAD named no
digest, stays on the registry. For a public Docker Hub image, `content` tries `mirror.gcr.io` first, and Docker Hub
when the mirror answers 429 (it hasn't fetched the content yet), 404, any
other error, or bytes that don't hash to the digest. Because every byte is
checked against its digest, the mirror can't change what is read. Referrers
and the HEADs of fallback and cosign tags go to Docker Hub. An operator entry
for Docker Hub turns the mirror off; see [Docker Hub
mirror](/internals/cache/#docker-hub-mirror). Registry tokens, retries and
rate limits go through the same client as every other registry read.

SPDX 2.x is read on its own, in an in-toto statement, in a DSSE envelope
around one, or in a Sigstore bundle (`dsseEnvelope`) around that. An in-toto
predicate may also hold the document serialized as a JSON string, as cosign's
attestations (distroless's among them) do. The blob is
reduced once, when fetched, by the `sbom-packages` derived representation of the
[HTTP cache](/internals/cache/). A blob that holds no SPDX 2.x document is
stored as just its digest, so it is never downloaded again to learn the same;
one that does keeps its digest, in-toto subjects, generator (SPDX
`creationInfo.creators`), the count of OS packages, the package types and
namespace (preferring a distro namespace over `unknown`), the distro, and the
set of source packages and application library coordinates to query. File entries, which make up most of a Docker
Scout SBOM, are never stored.

## Source packages

OSV's Debian and Ubuntu records name source packages, and Alpine's and Wolfi's
the origin. The reducer takes, for each `deb`, `apk` or `rpm` package URL:

- nothing, when the package is the `spdxElementId` of a `GENERATED_FROM`
  relationship, because its source is an entry of its own (Docker Scout, and
  apko's top-level entries paired with installed-DB `origin` entries);
- the `upstream` (syft) or `origin` (apko) qualifier, `name@version` or just
  `name`;
- otherwise its own name and version.

The distro comes from `os_name` and `os_version`, or from `distro=name-version`
(or a rolling `distro=name`, such as `distro=wolfi`).
The Debian source `linux` is dropped: OSV lists every kernel advisory against
it, and a container doesn't run the image's kernel.

Measured against osv-scanner's full image scans, this finds the same OSV IDs on
debian:bookworm, a 2025 bookworm digest, ubuntu:24.04, an older noble digest,
alpine:3.20 and alpine:3.20.3, and on a syft SBOM of a Debian 13 image.

An SBOM is `sources_known` when it has a `GENERATED_FROM` relationship, an
`upstream` or `origin` qualifier, or comes from Docker Scout. Otherwise it is
`partial-sources`, and its packages are queried under their own names.

## Ecosystems

| Package type and namespace | OSV ecosystem |
|---|---|
| `deb/debian` | `Debian:<major>` |
| `deb/ubuntu` | `Ubuntu:<year>.<month>`, with `:LTS` for even-year April releases |
| `apk/alpine` | `Alpine:v<major>.<minor>` |
| `apk/wolfi`, `apk/chainguard` | `Wolfi`, `Chainguard` |

OS packages from other distributions and mixed OS package types are
`os-not-covered`. Versioned library package URLs contribute their own
queries independently. Go preserves module path case and drops the version's
leading `v`. Scoped npm names are decoded and Maven uses `group:artifact`.
An explicit alternative repository or VCS URL prevents a public lookup.
Library identities from a registry read outside the public cache scope stay
out of OSV requests.

## Comparing

`patchula_lookup::images::compare` works per platform present in both
digests, on the advisory IDs of OSV's batch answer. An advisory is fixed when
OSV lists it for one of the old SBOM's queries and for none of the new one's. It
gets one row for each source package of the old SBOM that OSV lists it for,
each with the new image's version of that package, or none when the package is
gone. Only matching OS ecosystems with the same source identification can
establish removals. Libraries are compared by ecosystem and package name
across both inventories, including every listed version. Advisories
only the new image has are `introduced` for comparable packages. The result's state is the worst of its
platforms, in this order: `unreadable`, `previous-unavailable`, `no-sbom`,
`sbom-without-os`, `os-not-covered`, `partial-sources`, `checked`,
`no-os-packages`. A digest pair with no platform in common is not checked.

An empty OS package list is trusted as "nothing to list" only from a generator
that catalogs whole images: Docker Scout, syft or apko. Any other generator's
empty list is `sbom-without-os`.

Every verified package fix appears under `image.fixed` and its advisory
joins `metadata.advisories`. The Count uses the original OSV ID or its
alias to associate the fix with the update in the PR and dashboard.

A high or critical fix can give a rebuild security priority through
`Evaluator::secure`. That requires `security.apply` to allow updates,
digests and the proposed tag. A publisher's release fix already has its
own policy. On a security update, `fixes` includes all confirmed fixes.
Routine updates keep their ordinary policy and show their fixes in the
collapsed advisory table.

The current digest's warning is `metadata.image`. The dashboard collapses
coverage warnings. A warning matched by `security.quietImages` carries the
reason in `silenced` and appears under "Silenced".

If the OSV call fails, comparisons with package queries become `unreadable`, so a failure never reads as "nothing
fixed".

Not built yet: an update held back by its release-age wait isn't compared, so
an image fix in it doesn't skip the wait the way a package fix does; and there
is no fallback to the distro's signed package index for SBOMs that give no
source packages.

## Cost

The [HTTP cache](/internals/cache/) treats a registry manifest or blob addressed
by digest as fresh for ten years once it has been read successfully, and stores
it even when the registry says `no-store` or `Vary` (quay.io does), since the
bytes are public and checked against their digest. The exception does not cover
a read made with an account's token or a [private
registry](/guide/private-registries/) entry's credentials, whose bytes
may be private; those follow the registry's `no-store`, and are cached under
their entry. A 404 for a digest, an OCI 1.1 `/referrers/` endpoint (whether the
registry lacks the endpoint or has no referrers yet), a `sha256-<hex>` referrer
tag, or a `.att`/`.sbom` tag is kept for a day, never longer. A referrer or
cosign tag's manifest is read by the digest its HEAD names, so only the HEAD
repeats. A found tag, like the listing of a registry that implements
`/referrers/`, is kept for `http.registryFreshnessSecs` and read again after
it, because more can be attached to an existing digest.

The image queries go to OSV in batches after the digest phase. The Count
reads every potential fix in full to exclude withdrawn advisories and
combine aliases. The batch response has no severity scores.
For introduced advisories, `images::most_severe` selects up to five IDs
for detailed reads, preferring IDs without `CVE-` and then higher numbers.
This heuristic does not determine security priority. The original
per-package IDs remain in `image.fixed`.

The following measurements predate the library checks and full verification
of fixes. They describe the original OS-only implementation.

Measured on five pinned images (`debian:bookworm`, `ubuntu:24.04`,
`alpine:3.20` at older digests, `node:22.11.0-bookworm-slim`, and a quay.io
image whose old digest is gone), on the default `linux/amd64`, with
`security.images` on and off, a cold cache, then warm (the run predates
`http.advisoryFreshnessSecs`, which now answers the batch locally inside its
window):

| | Requests, off | Requests, on | Time, off | Time, on |
|---|---|---|---|---|
| Cold | 76 | 165 | 2.6 s | 5.4 to 5.9 s |
| Warm | 12 | 16 | 0.2 s | 1.2 s |

The cold run's extra 89 requests are the manifest, SBOM and cosign reads, with
SBOM blobs redirected from mirror.gcr.io (one Ubuntu SBOM is 2.4 MB, a Debian
one 4.8 MB), about 20 OSV records, at most ten per image update, and the OSV
batch; all but the batch are cached after that. Adding `linux/arm64` costs 42
more cold requests and about a second (207 requests, 6.4 to 7.0 s) for the
same advisories on these images. Reading the record of every advisory the
rebuilds fix or bring in took 521 requests and 8.0 to 9.9 s. The warm run's four
requests are the OSV batch, which takes most of its 0.8 s, and three HEADs for
quay.io cosign tags. The tests corpus has no pinned images the Count extracts,
so it costs the same with the check on or off.

## Tests

- `crates/datasource/src/images.rs` unit tests: syft `upstream` and the
  kernel filter, Scout source entries, ecosystem names, DSSE subjects, Sigstore
  bundles with SPDX 2.3 predicates, and apko Wolfi `origin` and rolling distro
  reduction.
- `crates/datasource/tests/registry_protocol.rs`, simulated: an `.att` for
  another subject is skipped for the `.sbom` tag, an SBOM blob whose bytes
  don't match its digest is rejected, an SBOM attestation after a provenance
  one is found, a single manifest is matched to the platform in its config, a
  cosign manifest with no digest is not read, the cosign tags are asked about
  at once and taken in order, OCI 1.1 `/referrers/` (with pagination, Sigstore
  bundles, provenance skipping, direct SPDX artifacts, and subject checks) and
  the `sha256-<hex>` fallback tag layout (`actions/attest-sbom`) with error
  precedence; and for the Docker Hub mirror: a mirror hit asks Docker Hub for
  nothing, a mirror 429 or 404 falls back with no retry or cooldown, tampered
  mirror bytes fall back, an operator Docker Hub entry (credentials, none, or
  `mirrorOf`) never reaches the mirror, and tag reads and tag lists never go
  to it.
- `crates/lookup/src/images.rs` unit tests: fixed, removed and introduced
  advisories across platforms, an advisory listed for two packages, state
  precedence, and which current-digest states are warnings.
- `crates/lookup/tests/images.rs` replays recordings: two `alpine:3.20` digests
  from mirror.gcr.io and OSV.dev, where the newer one fixes 29 advisories
  (`fixtures/engine/sboms-alpine.json`); and a Chainguard `.att`, a BuildKit
  SBOM without OS packages (`busybox`), an image without an SBOM, and Count
  Patchula's own GHCR `actions/attest-sbom` OCI referrer Sigstore bundle
  (`fixtures/engine/sboms-registries.json`).
- `crates/engine/tests/advisories.rs` checks publisher matches, platform
  fallback, OSV verification and withdrawal of a critical record when
  lower-rated fixes remain.
- `crates/update/src/pr/view/tests.rs` checks PR limits for routine fixes.
  `crates/update/src/dashboard/model.rs` checks that one pin produces one
  coverage warning.

Registry bodies are checked against their digests, so the recorder keeps a
body whose SHA-256 is a digest it was asked for (even after a redirect) byte
for byte instead of reformatting it as JSON, and the redactor leaves a URL's
bytes alone unless it redacts something in it.
