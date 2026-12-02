---
title: "Poller"
description: "How the server re-reads watched catalogs, OSV queries and digests once for the fleet, how runs read them from the store, and how a quiet check replays from it without a request."
---
`patchula serve` keeps one row per catalog, OSV query, git ref, mutable
tag and image tag any repository's answer was computed from (the [watch and
input rows](/internals/cache/#watch-and-input-rows)). A poller re-reads each
row once for the whole fleet, at the freshness the Count already promises,
and writes what it read to the same `catalog` and `osv-listing` state a run
would, or, for a digest, to the row itself. Runs serve fresh catalogs and
OSV listings from the store, and read through when a row is past its bound
or its view lacks the versions a run needs. A quiet check replays only from
the store, under a transport that refuses every request: a quiet
repository makes no request at all. The sweep still runs on `sweepCron`; a
change the poller finds only updates its row, and nothing is woken by it
yet.

The CLI and the Action have no poller. They keep the reuse rules in [catalog
views](/internals/cache/#catalog-views-and-release-age) and the OSV
listing's freshness window, and write no watch rows.

## What is watched

| Input | Watched | Bound |
|---|---|---|
| Catalog with a release-age wait | yes | `reuse_hours(wait)`: `clamp(waitHours - 1, 1, 24)` hours |
| Catalog with no wait | yes | one poll interval, `server.pollSecs` (an hour by default) |
| OSV query (direct, lockfile and SBOM packages) | yes | `http.advisoryFreshnessSecs` |
| Git refs, mutable tags, image tags | yes | one poll interval, `server.pollSecs` |
| mise listings and flake inputs | no | — |

A row's bound, `max_age_ms`, is the shortest among its dependents: each
input row carries the bound its own repository's run promises (for a
catalog, from the shortest wait among the repository's dependencies on it),
and every settle that adds, drops or changes one recomputes the row's. A
repository that stops reading a key, or starts waiting longer for it,
relaxes the bound at its next complete run, and removing a repository or
its installation relaxes it at once.

mise listings and flake inputs run tools under a repository's token; they
stay unwatched (a bound of 0). An unwatched input is read by runs as it was
before the poller: its row is never polled, a run never serves it from the
store, and a quiet check never replays a repository that reads one. An OSV
query is unwatched too when `advisoryFreshnessSecs` is 0.

A digest is small enough to be its row's content: the commit a ref or tag
points at, or an image tag's digest. Runs still read every digest they use
live; the store only lets a quiet check tell whether one moved.

## Polling

The poller is a task of its own beside the queue workers, supervised like
them: if it fails or panics, the server stops. It never takes an
installation's engine slot, so a long lockfile run does not hold polling
back. Every ten seconds, or straight away after a full batch, it reads up to
1,000 rows whose `poll_at` has passed, oldest first, groups them by kind and
scope, and re-reads each group:

- **Catalogs** go through the engine's catalog path, the one a run uses,
  with the candidates the stored view's lookup described, so the poller
  describes the same versions a batch would, and stores the view the same
  way. A row with no stored view to describe is left to the runs.
- **OSV queries** go out in one `querybatch` per group (1,000 queries a
  request), through `advisory_listing`, and store `osv-listing` rows.
- **Git refs and mutable tags** go through the batched tag read
  (`FreshTagDigests`), a few GraphQL requests for a whole installation's
  rows, falling back to a REST commit read only for a ref the query leaves
  unresolved. They are always scoped: the installation token reads them.
- **Image tags** are read from their registry, one manifest `HEAD` each,
  the way a run reads them.

All read through the HTTP cache revalidating, as a manual retry does: the
poller is what keeps rows fresh now, so a freshness floor never answers it,
though a `304` still saves the body.

A success replaces the row's `content` (a hash of the answer, the same hash
a run's input records), sets `observed_at` to now and `changed_at` when the
content differs, resets `failures`, and schedules the next poll inside the
bound: `now + max_age_ms`, less up to a tenth of it, spread by the row so
rows observed together are not all due in one tick. Polling slightly early
is what lets a run at any moment find the row fresh while the poller keeps
up. A failure keeps the content, counts the failure and retries after a
minute, doubling each time up to the row's bound (or a minute, for a bound
shorter than that). A row the poller cannot
read (its installation is no longer served, its scope no longer matches the
installation's entries, or it has no stored view) is polled again after its
bound, and the runs that list it read it themselves meanwhile. A row with no
dependents is not polled from the hourly pass that marks it.

Each tick logs, at debug level, the polls by kind, the changes found, the
failures and the deferred rows.

## Scopes

A row's scope decides which engine reads it, following the [threat
model](/internals/threat-model/):

- A **public** row (empty scope) is read by an engine built from the
  operator settings with no registry entries and GitHub credentials that
  never yield a token, so nothing it reads can carry a credential. A view it
  reads is stored public only when no request sent one; otherwise nothing is
  stored and the poll fails.
- A **scoped** row (the owning installation and a digest of its credential
  scope and registry entries) is read by that installation's own polling
  engine, built from the same key as its batch engine (the `http` settings
  and its registry credentials), and only while that engine's digest matches
  the row's. Rotating or removing an entry therefore leaves the row to the
  runs, which read under the new scope. A row is never read through another
  installation's engine.

An image digest follows the catalog rule: public when the read sent no
credential and no operator entry covered the manifest URL it asked for
(an anonymous Docker Hub or GHCR pull token is no credential). A public
image row is polled anonymously and shared; a poll that sent a credential
fails. Git refs and tags are never public in this version: sharing public
GitHub tags across installations needs a token that proves the repository
public.

## Runs read the store

On the server, a queued batch's run (full or quiet) serves a catalog from
its stored view when the view's watch row, under the same scope the view
was read from, holds content upstream confirmed within the shorter of the
row's bound and the run's own bound for the key (by the same rule its
settle records), and the view's candidates cover what the run needs. The
run's own bound counts because the row's covers only dependents already
settled: a repository that starts reading a catalog, or waits less for it,
is never served by a bound a slower reader set. Otherwise the run reads
through exactly as before (the stored view inside its reuse window, else a
lookup), stores the view, and its settle records the observation, so a late
or stopped poller costs requests, never freshness. When it reads a key
through, the run describes the versions the stored view described as well
as its own, so readers whose floors differ do not take turns reading the
catalog through.

An OSV listing's `fetched_at` is the row's observation time and its window
is the row's bound, so a run that finds the listing inside
`advisoryFreshnessSecs` serves exactly what the watch row would; past it,
the run posts the query as before.

Manual retries (rechecks, ticked boxes, dashboard controls), the
vulnerable-dependency second pass and remote runs still read live, and
every run reads its digests live: a pin is written only from a digest read
in that run. Store digests decide whether a repository runs, not what it
pins.

A settle moves a watch row only on a newer observation than the row holds:
a run that read the store, or an older view, leaves what the poller wrote.
Likewise a poll's result is dropped for a row a run observed after the poll
started. A row the orphan pass stopped polling is scheduled again when a run
lists it, and removing a repository or an installation recomputes the bound
of every row it read.

## Quiet checks replay from the store

A batch the sweep alone claimed first replays each candidate (a repository
with a stored answer, not due, and run in full within six hours) from its
cached extraction, as the [batch engine](/internals/engine/) describes. The
replay runs on an engine of its own over the same cache and scope: its
transport refuses every request, in every build, its GitHub credentials
never yield a token and it has no tool runner. It reads only:

- catalog views the store holds fresh (the rule [above](#runs-read-the-store));
  a catalog it does not hold fresh fails without a lookup;
- OSV listings stored inside `advisoryFreshnessSecs`, asking OSV nothing;
- digests from the candidates' own input rows, confirmed within the bound;
  a public image row only where no operator entry covers its manifest URL.

So the replay never reads through: a missing piece makes the lookup that
needed it fail, and the repository's answer differ. A candidate is quiet
when its rebuilt report row hashes as the stored one, and every input the
replay built for it is a row its last settle listed, holding the same
content, confirmed within the shorter of the row's bound and the input's.
An input past its bound, unwatched (a mise listing, a flake input, an OSV
query with `advisoryFreshnessSecs` at 0), a failed read or one its last
run did not list runs the repository in full. A repository with a known
vulnerability always runs in full, since the second pass reads its catalog
live.

Test builds check the replay with the run's completeness guard: what the
replay takes from the store is logged as a run's reads are, and a replay
whose repositories' inputs miss one panics. Every poller scenario follows
each complete run with a replay that must come out quiet with no request
and no refused read, except where the scenario names why not (a known
vulnerability, or a store a later read changed).

## The live read before a write

A version read from a stored view may have been yanked, deprecated or
removed since. Before a PR is opened or updated, the write reads live the
catalog of every version a planned write carries (a proposal, or an approved
batch target the run no longer proposes) where the lookup served that
catalog from a stored view. It holds the plan (a blocked skip, with the
reason in the report) when the version is yanked or deprecated in the live
catalog, or gone from it when the catalog the run used listed it. The run
keeps, per reused catalog, the hashes of the versions it listed for that
comparison, so the write never compares against a view the poller replaced
meanwhile. The fresh view is stored when it can be; the check reads what
was fetched either way. Only plans about to be written are checked: an
unchanged PR settled from its receipt, a held plan or a dry run sends
nothing. A catalog that cannot be read again, or only from a registry's
quota fallback, leaves its plan as it was. This applies to every writing
run, the CLI's included; a catalog the run itself just read is not read
again. Digests need no such check: a run never serves one from the store.

## Bounds

The poller keeps each bound the Count promised before it, with one interim
exception: a catalog with no release-age wait. A run before the poller read
such a catalog on every sweep, so a release was seen within one sweep. Now a
run serves the catalog the poller confirmed within `pollSecs`, and a change
the poller finds waits for the next sweep, since nothing wakes the
repository yet. A release, prerelease or deprecation of a no-wait package is
therefore acted on within `pollSecs` plus one sweep, up to two hours at the
defaults. This covers every repository whose rules give a package no wait,
including `security.apply.waitHours = 0`. It does not delay a fix for a
known advisory: while a dependency is vulnerable, the second pass reads its
catalog live on every run, so a fix release is seen at the next sweep as
before. Advisory listings keep their bound, `advisoryFreshnessSecs` plus one
sweep, which is what runs before the poller had, and catalogs with a wait
keep `reuse_hours(wait)` plus one sweep.

A moved tag or image digest has the same interim bound. A run before
the poller's digests read every hinted digest on each sweep, so a move was
seen within one sweep. Now the replay sees what the poller confirmed within
`pollSecs`, and the change waits for the next sweep: up to `pollSecs` plus
one sweep, two hours at the defaults.

Once a changed row wakes the repositories that read it, the no-wait and
digest bounds come back to about one poll interval plus the wake delay.

## Not yet

- A changed row wakes nothing: runs still come from `sweepCron`, so a
  change is acted on at the next sweep, and a no-wait catalog's or a
  digest's bound is `pollSecs` plus one sweep (see [bounds](#bounds)).
- Every repository still runs in full every six hours (`FULL_RUN`), and one
  without a config on every sweep.
- With the sweep still hourly, a run reads through any row past its bound.
  The guard that enqueues the fleet when the oldest overdue `poll_at` is more
  than two intervals late belongs with the timer that replaces the sweep.
