---
title: "Batch engine"
description: "How the engine reads repositories, looks up updates, builds the report and writes branches."
---
The CLI and server use the same `Engine`. The caller supplies credentials,
a SQLite cache, a concurrency limit and a transport. Tests substitute
[cassette replay](/internals/http-testing/) for the network.

| Stage | Reads | Produces |
|---|---|---|
| [Discovery](#reading-a-repository) | Repository arguments or accessible repositories, default branch and tree | A snapshot at one commit |
| [Extraction](#configuration-and-extraction) | Pkl modules, manager files and includes | Declarations, locations and lockfile relationships |
| [Lookup](#catalogs-and-advisories) | Source keys, access scope and cached hints | Catalogs, advisories and digests |
| [Evaluation](#release-dates-and-policy) | Catalogs, rules, time and dashboard actions | Proposals, holds and evidence |
| [Reporting](#report-and-exit-codes) | Results for each repository | A versioned report and scoped warnings |
| [Writing](#branch-write-path) | Plans, inventory, receipts and live checks | Branch, PR and dashboard actions |

Stages can overlap. A server sweep can also [reuse a previous result](#quiet-sweeps).

## Reading a repository

Discovery accepts named repositories or lists them through `user/repos`
or the App installation endpoint. Repositories share a GitHub governor.
On a cold scan one GraphQL snapshot supplies the default branch, commit
and tree. The engine [lists the complete tree](/internals/github-client/#trees)
and requests selected blobs in [batches](/internals/github-client/#conditional-reads).

### Anchor the scan

For a write, the engine reads the control and write inventory first and scans
the head it returned. The first page anchors later pages. The branch prefix
comes from a config override, then the last receipts, then the default.
If the scanned config changes the prefix, the engine repeats the inventory
at the scanned head. A head change between reads makes the result `stale`.

If the inventory fails, the scan reads the head directly and retries the
inventory for configured repositories. A repository previously missing
`patchula.pkl` also starts with a head read unless `--config` or `--config-dir`
supplies an override. Finding a new config triggers an inventory read.

Remote `lookup` and dry runs read the head themselves, in one query that
names the default branch and its commit. A repository's first scan also asks
for the tree at `HEAD` beside it, and keeps the answer only when it is that
commit's tree. Other inventory fields can change during a
scan. The writer checks the base and leases the refs at publication, and
rereads the dashboard before patching it.

## Configuration and extraction

`repo_config.rs` discovers `patchula.pkl` and its local `amends` and `import`
targets. The evaluator accepts literal paths inside the repository and
supplies `PatchulaConfig.pkl` when the repository doesn't vendor it.
A local `--config` override is evaluated before network access.
`config check` uses the same evaluator.

The [repository cache](/internals/cache/#repository-state) can answer an
unchanged commit without listing the tree or reading blobs. A new commit
requires a current tree, including paths and unsupported files. Blob hashes
and content keys let the engine reuse evaluation and extraction when the
selected inputs haven't changed.

### Missing and unreadable files

| Condition | Result |
|---|---|
| Selected blob cannot be fetched or decoded | Repository error in the ordinary case |
| Unreadable registry settings | Affected lookups fail to prevent a public fallback |
| Binary or oversized file with an ambiguous extension, such as a Python pickle matching `.pkl` | Omitted when only such managers selected it. The size limit is 1 MiB. |
| Symlink or unreadable file discovered in a later include round | Recorded as unreadable. Local scans omit descendants of symlinked directories. |
| Cargo configuration linked inside the repository | Follow up to eight links in the tree. Absolute paths, escapes and non-text targets stay unreadable. |

The Cargo exception lets the checkout and extraction use the same registry
settings. The resolved file supplies text without a snapshot blob.

## Catalogs and advisories

The engine shares compatible catalog, digest and ref requests across the
batch. Forge tag histories and mise listings have separate concurrency
limits so serial date pages and first-time tool installs can start alongside
registry requests.

1. **Prefetch.** Saved hints start reads of current refs, mutable GitHub
   tags and image tags beside extraction. Speculative GitHub reads use at
   most three quarters of the [governor](/internals/github-client/#rate-limits).
   Validated declarations and policy decide which results to keep. A manual
   retry fetches the answer again.
2. **Plan reads.** When extraction finishes, start catalog reads and OSV
   queries, with up to sixteen chunks of 250 queries in flight. Each
   repository records its eligible queries before the batch combines them.
   A dependency gets a query only when the engine and repository enable
   checks, policy includes it and OSV covers its version. The same record
   identifies the lockfile entries to promote, the repository's advisory
   inputs and which repositories to warn if the batch fails.

   Current refs wait for prefetch so they can reuse its results. Go modules
   and images advance independently. A Go module's dates follow its listing
   without waiting for OSV, and an image's digests and SBOMs follow its tag
   list without waiting for the other registries.
3. **Revisit vulnerable packages.** Once advisories arrive, promote affected
   lockfile-only packages and read vulnerable dependencies' catalogs live.
   This lets a new fix appear while a cached listing is still fresh. Dates a
   Go module settled before its advisories arrived are settled again when it
   turns out to be vulnerable.

   Before those live reads, images whose catalog holds a newer tag are
   checked against the
   [advisories their source repositories publish](/guide/security/#container-image-releases),
   and an affected one counts as vulnerable too. This needs the catalogs, so
   it can't run beside them; the image configs it reads are kept by digest,
   and the advisories for the freshness window. The current SBOMs arrive
   alongside the catalogs. A nested Go module must be present in this
   pin's inventory. Matches stay with each dependency, even when another
   repository uses the same image tag at a different digest.

On the server, [confirmed catalog views](/internals/scheduler/#runs-read-the-store)
can supply versions when the access scope, freshness bound and coverage
agree. Before publishing a version selected from a stored view, the writer
[checks its catalog live](/internals/scheduler/#the-live-read-before-a-write).
If it changed, the repository ends `stale` and the next run reads those
catalogs live. Closure of obsolete PRs can precede this check.

## Release dates and policy

A Go listing gives version names. The proxy's `.info` response establishes
whether it can serve a version and when it was published. Fetching that
for every version would turn a single listing into many requests.

`patchula-lookup` evaluates candidates against the repository's rules,
advisories and dashboard controls. When a decision needs an unresolved
date, `EvaluationError::NeedsDates` returns the versions to fetch without
producing proposals. The engine combines requests by catalog and reevaluates
affected dependencies as their catalogs change.

For each update class the evaluator normally scans newest first until a
release clears the wait. A lowest fix, an edit that cannot express the
preferred version or a remaining hold can require older candidates.
The [date cache](/internals/cache/#release-dates) stores answers separately.
Only evaluation and reporting see the dated copies. Catalog fingerprints
for the poller and write checks use the original listing. Failed date reads
leave an input without content so the next run evaluates it again.

The evaluator records selected versions, holds and reasons for rejecting
candidates. The writer reuses the repository's evaluator for regular plans,
batches and Cargo maintenance. The [dashboard](/guide/dashboard/) model
matches package warnings by source and package before rendering Markdown.
Retry actions also identify the manager.

The Count records which dependencies each retry action should refresh
from the ordinary branch plans, before batching and maintenance. A
read-only lookup projects the same actions without editing files.
Manifest-only testing also uses that projection because allowing a
pending lockfile can change branch grouping.

## Quiet sweeps

Only a batch claimed solely by the scheduled sweep can take this shortcut.
A complete run saves a `quiet-run` row per repository and credential scope.
It includes the branch and head, inventory, login, receipts after writes,
a stable report hash and `next_due`. The hash excludes timing, statistics,
tooling and catalog evidence. The earliest release eligibility, schedule
window, lockfile deferral or hourly PR slot sets the next time to reconsider.

The server removes incomplete state, including before showing the first
[rebasing banner](/guide/pull-requests/#the-rebasing-banner). It checks
the batch in one [GitHub probe](/internals/scheduler/#lost-webhooks) for
missed changes. A changed probe requires a full run. A repository that
still has no config needs no further work.

### When can the server skip evaluation?

All of the following checks must pass to reuse a configured repository's
answer directly.

| Check | Evidence |
|---|---|
| Context | Same build, credential and registry scope, HTTP and GitHub settings, versions host, advisory settings and polling interval |
| Inputs | The [input and watch rows](/internals/cache/#watch-and-input-rows) match the saved fingerprint of kind, scope, key, content and bound. Each watch confirms that content within the shorter applicable bound. |
| Digests | Recheck mutable tags, refs and image tags in the shared prefetch. A ref resolved entirely from a forge catalog relies on that catalog's content. |
| Images | The verified index fixes the attestation by digest or proves that the platform is absent. A referrer, cosign tag or missing SBOM can change independently. |
| Time | `next_due` has yet to pass and the last rebuild is less than a day old. |

The engine withholds the fingerprint for failed reads, zero-bound inputs
other than digests, live second-pass catalogs, unresolved catalog changes
and image evidence that can change under the same digest. A report with
advisories, fixes, a committed cooldown or a registry quota fallback also
requires reevaluation. Inputs with a zero bound include mise and flake
lookups, plus OSV and GitHub advisory listings when `advisoryFreshnessSecs`
is zero.

A stored view can advance before its watch row settles. Until confirmation,
the sweep can rely on the older content within the [polling bound](/internals/scheduler/#bounds).

### When does a full run follow?

If the shortcut lacks evidence, rebuild the report from the saved config,
extraction, prefetched digests and current catalogs. A matching report
before `next_due` saves the new input fingerprint with the claim. This lets
a catalog change that leaves proposals unchanged cost one rebuild. Missing
state, a failed rebuild, a changed answer or an elapsed deadline triggers a
full run. Test builds compare skipped evaluations with the corresponding
rebuild.

## Report and exit codes

The report carries the branch and commit, warnings, sources, kinds and
locations, per-update policy, request and cache counters, and phase timings.
`extraction` includes repository metadata latency even on a warm hit, `lookup`
includes source prefetch and catalog work, `policy` is CPU selection and report
assembly, and `digest` is any remaining ref wave. `lookup` overlaps
`extraction`, so phase times must not be summed.

Each warning specifies a scope. Producers must choose `Repository`,
`File`, `Source`, `Package` or `Run` explicitly. The dashboard and
[cleanup checks](#decide-when-cleanup-and-merging-are-safe) use that scope.

The CLI prints the report to stdout as text or JSON (`--json`).
`-v` adds counters and phase timings on stderr. Batch and repository
errors take precedence over stale results. A failed source lookup alone
exits 4 for `lookup` and can still exit 0 for `run`. See the
[CLI reference](/reference/cli/) for all exit codes.

## Branch write path

### Plan the edits

The extraction records file paths, modes, Git blob IDs and the direct
dependencies that reach each lockfile package. [Stored texts](/internals/cache/#repository-state)
supply editable files, workflows, `actions.lock` and tooling evidence.
A missing required text holds the plan or leaves the evidence unknown.
A dry run keeps the text needed to show diffs.

Planning matches reports to declarations and derives a branch identity for
pins, groups, flake inputs or individual updates. A reference that inherits
a Cargo workspace version, a catalog entry or a central NuGet version joins
the root declaration's branch. Only the root needs an edit.

Renderers handle npm aliases, action refs and comments, and Go directive
prefixes. They check overlaps and UTF-8 boundaries before applying edits in
descending byte order. A scalar that cannot be rewritten safely is reported
as skipped. [Lockfile tools](/guide/lockfiles/) must finish before publication.

### Verify the commit

Before creating objects, the writer re-reads the default head and
tree and checks each extracted blob SHA and content hash; a moved base or stale
blob refuses publication. One replacement commit has the default commit as its
only parent. No author, committer or signature is supplied, and GitHub must
return `verification.verified = true` before a ref is published (see
[bot signing](https://docs.github.com/en/authentication/managing-commit-signature-verification/about-commit-signature-verification#signature-verification-for-bots)).

### Check branch ownership

The writer reads the branch ref and tip, compares the branch against
the base recorded in the tip and, when the plan might already be present,
checks the tree. Each commit outside the base must satisfy three conditions.

- The authenticated actor authored it.
- The bot or GitHub committed it and GitHub verified it.
- It carries the Count's version and identity trailers.

[Fixups](/guide/pull-requests/#fixup-commits) on top of that history are
followed down, one parent at a time, to the commit these checks and the plan
are compared with. The receipt then records the fixup's commit and tree. A
moved base always takes the full check, which rewrites the branch if the base
changed a file only the fixups change.

When the check fails, the writer lists the branch's PRs. If one of the
Count's own merged into the default branch with exactly this head, and none is
open, the branch is a leftover and is rewritten as a fresh commit on the base.
Otherwise it is left [tainted](/guide/pull-requests/#tainted-branches).
The PR offers a take-back action tied to that exact head. Accepting it
permits a fresh replacement commit with a lease on the observed head.
See [branch ownership](/internals/threat-model/#branch-ownership).

A [write receipt](/internals/cache/#write-receipts) can replace history
and tree reads when the inventory is complete and the identity, commit,
tree and trailers match. The saved tree must cover every relevant plan
path to prove the edit is already present. Missing paths, incomplete PRs
or unreadable labels require the full check.

On a moved base, `rebase = "behind"` rebuilds the branch.
`rebase = "conflicts"` can reuse a matching plan on its older base when
the relevant paths and fingerprint still agree.

### Publish refs

The GraphQL [`updateRefs` mutation](https://docs.github.com/en/graphql/reference/git#updaterefs)
uses a `beforeOid` lease for each branch. The writer checks the default
branch separately. Including it in the mutation could violate repository
rules that require pull requests. If the base subsequently advances, the
next run applies the rebase policy.

A rejected mutation moves none of the refs. For a generic error or missing
reason the writer rereads the named heads.

| Observation | Outcome |
|---|---|
| Someone else changed a branch | Mark the affected branch tainted when ownership no longer holds |
| A managed branch moved or disappeared | Mark it stale, along with branches waiting on the rejected update |
| No head moved, a reread failed or GitHub gave a specific refusal | Report the GitHub errors for each affected branch |

Writes bypass the read cache. A transport or server failure leaves
reconciliation to the next run. Cleanup proves ownership before deletion
and rechecks the base before each deletion. A failed ownership probe stops
cleanup before the first deletion.

### Handle races

`Error::Raced` records a state change during inventory, publication, PR
closure, cleanup or the dashboard's final check. The write either stopped
before using stale information or can safely repeat its effects.

The affected action becomes `stale`. The repository takes that status unless
an error or stronger protection takes precedence. A stale result consumes
no schedule turn. The server requeues the repository without backoff.

### Decide when cleanup and merging are safe

Closing an obsolete PR, deleting a branch or merging a PR requires a
`Certain` proof from `Evidence::certain`. Full writes and receipt reuse
share one snapshot of warnings, lookup failures and unreadable image
comparisons taken before writes. Later tool and cache warnings cannot
change that snapshot.

| Decision depends on | What makes the evidence uncertain |
|---|---|
| One target | A repository warning, its source warning, a warning or failure for its source and package, or a file warning in the same directory or an ancestor |
| Extraction, including lockfile maintenance | A repository or file warning |
| Grouped targets | Any member's uncertainty, plus any file or source warning because an unseen member could be missing |
| Everything | Any warning scope except `Run` |

Plans include every published or removed file, including lockfile outputs
and files restored from receipts. Open PRs carry `patchula-targets` or a
batch marker, so a package can disappear from the new extraction without
losing its identity. An unreadable marker requires evidence for everything.
`patchula-grouped` adds the whole-extraction check. Older PRs without it
remain ungrouped until rewritten. A batch combines the targets and grouping
requirements of every item.

### Regenerate lockfiles

Tools run through mise in disposable trees backed by a partial clone.
A failure blocks the branch. `--allow-lockfile-pending` permits
manifest-only test branches for binary Bun locks. See
[Lockfiles](/guide/lockfiles/) and [Running mise](/internals/mise/).

### Reuse write receipts

Compare [write receipts](/internals/cache/#write-receipts) with the live
inventory. An exact match can skip history, tree and PR reads and tool
runs. A plan held by `prs.concurrent` remains held only while the plan
matches, its branch has no open PR, no bypass applies and open PRs on
wanted branches still fill the limit.

For a full write, the updater requests the history each decision needs.

- **Open PRs and branches.** Use the inventory if the branch walk covers
  the Count's branches, every ref decoded and its open PRs and labels are
  complete. Otherwise list open PRs and branches over REST. The
  [prefix rules](/internals/cache/#when-the-branch-inventory-can-narrow)
  determine when a narrower walk is enough.
- **Hourly limits.** Walk the REST listing newest first until a page
  ends before the start of the last hour.
- **Closed targets.** Batch GraphQL `pullRequests` reads for branches a
  plan could publish on, paginating each branch. Unreadable history protects
  the plan from accidentally recreating a PR.

The writer still refreshes each PR before patching and leases closures
and deletions. After a failed deletion lease it rereads the head.
A missing or unowned branch is left alone. A moved branch still owned by
the Count makes the run stale.

### Return open PRs to the server

`Engine::run_settled_at` also returns the Count's remaining open PRs
through `patchula_update::open`. Receipt reuse starts from the inventory
and applies changes such as enabling auto-merge. A full write uses the
lifecycle's listing and replaces entries with each write's result. Only
unchanged heads retain mergeability from the inventory.

The view excludes closed and merged PRs and deleted branches. An incomplete
lookup can still supply a complete inventory. When no reliable view remains,
the server lists the PRs directly. Draft status, timestamps, mergeability
and merge state in this view serve the [repository API](/server/api/).

## Tests and measurements

Recorded tests replay a public two-repository batch (jdx/usage and
jdx/mr-boxington) and the npm, Cargo, Go and GitHub sources. The benchmarks
replay those recordings, so they say nothing about a live batch.

```sh
mise run benchmarks:lookup
mise run benchmarks:lookup-release
GH_TOKEN=$(mise exec -- gh auth token) mise run fixtures:record-lookup
mise run fixtures:check
# A live batch: run twice against the same private cache.
mise run lookup:release --config examples/renovate-migration.pkl \
  --cache /tmp/patchula-runner --concurrency 8 --json \
  owner/repo > /tmp/patchula-runner-report.json
# Median phases of five warm `lookup -v` runs against live GitHub.
mise run benchmarks:live --cache /tmp/patchula-runner owner/repo
```

:::caution
Cache rows include repository identities and manifest contents. Keep private
run caches and reports outside this repository.
:::
