---
title: "Poller"
description: "How the server re-reads watched inputs once for the fleet, wakes the repositories a change affects, runs due repositories, and probes for lost webhooks."
---
`patchula serve` keeps one row per catalog, OSV query, git ref, mutable tag,
image tag, mise listing and flake input any repository's answer was computed
from (the [watch and input rows](/internals/cache/#watch-and-input-rows)). A
poller re-reads each row once for the whole fleet, within its own bound (one
poll interval for catalogs and digests, `advisoryFreshnessSecs` for OSV
queries; see [what is watched](#what-is-watched)), and writes what it
read to the same `catalog` and `osv-listing` state a run would. Runs serve
fresh catalogs and OSV listings from the store, and read through when a row
is past its bound or its view lacks the versions a run needs. A replay
reads only the store: anything it cannot find there makes its repository
run in full. A changed row wakes the repositories that read it, a
[timer](#the-timer) runs repositories whose due time passed, and the
[catch-up probe](#the-catch-up-probe) finds what a lost webhook would have
said; nothing runs on a schedule of its own.

The CLI and the Action have no poller. They keep the reuse rules in [catalog
views](/internals/cache/#catalog-views-and-release-age) and the OSV
listing's freshness window, and write no watch rows.

## What is watched

| Input | Watched | Bound |
|---|---|---|
| Catalog | yes | one poll interval, `server.freshnessSecs` (an hour by default), whatever the dependents wait |
| Catalog a dependency with an open advisory reads | yes | `freshnessSecs`, or `http.advisoryFreshnessSecs` when that is shorter |
| OSV query (direct, lockfile and SBOM packages) | yes | `http.advisoryFreshnessSecs` |
| Git ref, mutable tag, image tag | yes | `freshnessSecs` |
| mise listing, flake input | yes | `freshnessSecs` |
| Forge ref | no | — (its forge's tag catalog carries it) |

The bound is uniform: a release-age wait no longer relaxes a catalog's
bound, so every watched catalog is confirmed within `freshnessSecs` and a
release is seen within the same time for every repository. A forge
action's catalog has that bound too.

A row's bound, `max_age_ms`, is the shortest among its dependents: each
input row carries the bound its own repository's run promises (for a
catalog, the vulnerable bound when one of the repository's dependencies on
it has an open advisory), and every settle that adds, drops or changes one
recomputes the row's. A repository that stops reading a key, or whose
advisory closes, relaxes the bound at its next complete run, and removing a
repository or its installation relaxes it at once.

A forge ref is answered from its forge's tag catalog, whose own row carries
the bound, so its row is not polled. An unwatched input is read by runs as
it was before the poller: its row is never polled, and a run never serves
it from the store. An OSV query is unwatched when `advisoryFreshnessSecs`
is 0.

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
  way. A row with no stored view to describe is left to the runs. mise
  listings and flake inputs are scoped rows, so their installation's own
  engine reads them, running mise or nix exactly as that installation's
  batch does, under the same sandbox and tool rules (see the [threat
  model](/internals/threat-model/#how-each-tool-keeps-to-it)). A mise
  listing whose key names an access other than the run's is made for a
  repository of the installation that lists the row and whose own lookup
  would have that access, with the token a batch would mint for it; a row
  none of its dependents can be made for is left to the runs.
- **OSV queries** go out in one `querybatch` per group (1,000 queries a
  request), through `advisory_listing`, and store `osv-listing` rows.
- **Git refs and mutable tags** go through the batched tag read a run uses
  for mutable tags (one GraphQL query per few dozen refs, with the REST
  commit lookup for what it leaves unresolved), under the installation's
  token. **Image tags** read their manifest digest from the registry, as a
  run does. A digest row's content is the digest itself.

Both read through the HTTP cache revalidating, as a manual retry does: the
poller is what keeps rows fresh now, so a freshness floor never answers it,
though a `304` still saves the body.

A success replaces the row's `content` (a hash of the answer, the same hash
a run's input records), sets `observed_at` to now and `changed_at` when the
content differs, resets `failures`, and schedules the next poll at the
row's phase: a slot fixed by a hash of its key in every period of its bound
less a margin (a twentieth of the bound, 30 seconds to five minutes). Each
row is re-read once per period whatever its observations, so requests to a
host spread evenly over the period instead of bunching where rows were
first read, lateness does not accumulate, and a run at any moment finds the
row fresh while the poller keeps up. A content change, in the same
transaction, queues every repository that read something else from the row
(`Upstream`), which the replay then re-evaluates. A failure keeps the content, counts the failure and retries after a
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
  stored and the poll fails. A public image tag is one whose run sent no
  credential (an anonymous registry pull token is none), so its digest is
  shared across installations. Git refs and tags are read with the
  installation token and are always scoped: a public git row fails.
- A **scoped** row (the owning installation and a digest of its credential
  scope and registry entries) is read by that installation's own polling
  engine, built from the same key as its batch engine (the `http` settings
  and its registry credentials), and only while that engine's digest matches
  the row's. Rotating or removing an entry therefore leaves the row to the
  runs, which read under the new scope. A row is never read through another
  installation's engine.

## Runs read the store

On the server, a queued batch's run serves a catalog from its stored view
when the view's watch row, under the same scope the view was read from,
holds content upstream confirmed within the shorter of the row's bound and
the run's own bound for the key (by the same rule its settle records), and
the view's candidates cover what the run needs. The reuse window a
release-age wait gives the CLI does not apply to a watched key there: past
its bound the run reads it through. The run's own bound counts because the
row's covers only dependents already settled: a repository that starts
reading a catalog, or gains an advisory on it, is never served by a bound
another reader set. Otherwise the run reads through exactly as before,
stores the view, and its settle records the observation, so a late or
stopped poller costs requests, never freshness. When it reads a key
through, the run describes the versions the stored view described as well
as its own, so readers whose floors differ do not take turns reading the
catalog through.

An OSV listing's `fetched_at` is the row's observation time and its window
is the row's bound, so a run that finds the listing inside
`advisoryFreshnessSecs` serves exactly what the watch row would; past it,
the run posts the query as before.

**The vulnerable second pass is bounded.** Once the advisories are in, a
run reads again the catalog of each dependency with an open advisory, and
of each forge action, whose first read came from the store. On the server
it serves the stored view when its watch row was confirmed within the
vulnerable bound (`freshnessSecs`, or `advisoryFreshnessSecs` when shorter; a
forge action's catalog keeps `freshnessSecs`) and reads through otherwise. The
first run after an advisory appears reads the catalog live unless its row
is already that fresh; its settle records the vulnerable bound, and the
poller keeps the row inside it from then on. A fix PR is still written from
a live read: the [live read before a
write](#the-live-read-before-a-write) re-reads every catalog the run served
from the store. The CLI and the Action read these catalogs live, as before.

A run reads its digests live, the hinted prefetch included, and only a
digest read live in that run is ever written into a pin. A digest the
store holds decides whether a quiet check runs the repository, never what
a PR pins.

Manual retries (rechecks, ticked boxes, dashboard controls) and remote runs
still read live.

A settle moves a watch row only on an observation at least as new as the
row's: a run that read the store, or an older view, leaves what the poller
wrote. An observation from the same instant as the row's was stored after
it, so it is what the store holds. A settle that moves a row to new content
wakes, after coalescing, every other repository that read something else
from it, as a poll would: the next poll finds the row as the run left it
and wakes nobody.
Likewise a poll's result is dropped for a row a run observed after the poll
started. A row the orphan pass stopped polling is scheduled again when a run
lists it, and removing a repository or an installation recomputes the bound
of every row it read.

## Quiet checks read only the store

A replay re-evaluates each candidate's lookup from its stored
extraction (see [the replay](/internals/engine/#the-replay)) and reads nothing
live. It takes catalogs from their stored views and OSV listings from
`osv-listing` state inside their bounds, advisory records from
`osv-advisory` state, SBOMs from what the HTTP cache holds fresh or
fetched within one poll interval (a referrers list's
`registryFreshnessSecs` or a registry's short cache-control would
otherwise expire under fresh watch rows; the next full run reads them
again), and git
refs, mutable tags and image tags from the watch rows its candidates' last
settles listed, confirmed within their bound. A public image row stands in
only where no operator entry of the installation covers the manifest URL,
as for a public catalog view.

A miss — a row past its bound, a row with no content (a failed read), a
key no settle listed, a manual retry
— makes every candidate whose inputs name it not quiet, and it runs in full.
A miss is not an error. So is a candidate whose replay read an input its
last settle did not list with the same content inside its bound. A forge
ref is the exception: it has no bound of its own, and it stands on the
same content alone, since its forge's tag catalog supplies it and that
catalog's row carries the bound. A miss no
candidate's inputs account for runs all of them. The replay writes nothing:
no hint, no catalog view, no checkbox state.

Test builds check it: straight after a complete run settles, a replay of
its repositories at the same instant sends no request, and one whose
settled rows are all inside their bound misses nothing. It runs where the
differential does, and the differential's switch turns it off too.

## The live read before a write

A catalog read from a stored view may have changed since: a release
published, yanked, deprecated or removed. Before a PR is opened or
updated, the write reads live the catalog of every version a planned
write carries (a proposal, or a batch target) where the lookup served that
catalog from a stored view, and compares it with the catalog the run
evaluated, by the same content hash a watch row keeps. The run keeps that
hash per reused catalog, so the write never compares against a view the
poller replaced meanwhile.

When any of them differs, the run settles and writes nothing derived from
the stale catalog: the repository's write stops there and it ends
[`stale`](/reference/report/#repositories), naming the catalogs that
changed. A stale repository records no schedule turn and no settled
answer, and the server runs it again after a minute, as it does for
any other race. The fresh views are stored when they can be, and the
catalogs that changed are remembered for the repository (`changed-catalogs`
state): its next run reads them live in its lookup, as a manual retry
does, so its own re-read has nothing of them left to find, and a run that
completes having read them all fresh, not from a registry's quota
fallback, forgets them. A catalog found changed therefore costs one extra
run: each rerun reads live every catalog an earlier re-read found changed,
and the set only grows until a run completes. A different catalog that
changes before the rerun's write costs another. After three requeues the
claim fails instead (`requeue-limit`) and retries with the failure backoff,
so a repository whose catalogs keep changing never retries every minute.

The change is recorded on the watch rows the repository reads, as a poll
that found it would: each row takes the new content and wakes, after
coalescing, every other repository that read the old content. Every other
repository of the same batch that read one of those catalogs ends `stale`
too, for the same reason, so no answer is settled from a catalog the batch
already knew changed.

Only plans about to be written are checked: an unchanged PR settled from
its receipt, a held plan or a dry run sends nothing. A catalog that cannot
be read again, or only from a registry's quota fallback, counts as
unchanged. This applies to every writing run, the CLI's included, where
`run` then exits 5; a catalog the run itself just read is not read again.
The one write before the re-read is closing obsolete PRs, those on
branches no plan of the run wants.

A batch target the run's catalog lists as yanked or deprecated holds the
batch, whether the catalog was read live or served from a stored view;
proposals never name such a release.

## Bounds

Every watched catalog and digest row's bound is the freshness interval F
(`freshnessSecs`; a vulnerable dependency's catalog takes
`advisoryFreshnessSecs` when that is shorter, and an OSV query has
`advisoryFreshnessSecs`), and a change wakes the repositories that read it
at once. A release, prerelease, deprecation or moved tag is therefore acted
on within F, whatever the repository waits, and an advisory within its own
bound. A release reaching its `waitHours`, a window opening and an hourly
quota freeing run at their due time. A lost webhook is found within F by
the probe.

A repository without a config reads no catalog or advisory. Once its
settled row says so, the replay settles it without a request (see [the replay](/internals/engine/#the-replay)),
so a config added by a push whose webhook was lost is acted on once the
probe sees it, within `freshnessSecs`; with the webhook it is
acted on at once when `triggers.push` is on.

## Causes

Each queued repository keeps its causes (`patchula_cache::queue::Cause`, in
`server_work_causes`), and a claim's entry is the strongest among them:

| Entry | Causes |
|---|---|
| Replay: re-evaluate from the store, run only if the plans ask | a due time, a changed watch row |
| Inventory: run | a push, a pull request or dashboard control, a check, the App adding the repository, discovery, the probe, the Count's own merge |
| Full: run with live reads | operator settings, a retry, recovered work, a manual run, an unwatched input, a stale store |

The queue's priority follows from the causes: a person's first, then checks,
his own merges and advisories, then everything else. A check event runs
the repository only when its settled answer reads checks (auto-merge or a
batch's green proofs) and one of its PRs is his; a repository nothing has
settled yet only needs the PR to be his. Of the Count's own
deliveries, a push to the default branch and the `closed` delivery of his
merged PR run the repository (`OwnWrite`) while `triggers.push` and
`triggers.pullRequestClosed` are on, and a run that merged a PR is
queued again with `OwnWrite` when its claim finishes. A run merges a PR
once, so none of these loops.

## The catch-up probe

A task of its own beside the poller, supervised the same way. Every ten
seconds it takes, per allowed installation, up to 200 of the settled
repositories whose `probe_at` has passed and that nothing has queued,
oldest first, and reads them in one
GraphQL query per 25 configured or 50 unconfigured repositories, with the
installation's client. Owner, name, branch prefix and the issue filter are
variables; nothing from a config is written into the query text. For a
configured repository it reads the default branch and its head, the
branches under the receipts' prefix with their tips and open PRs (number,
head and `updatedAt`), and his open issues with their `updatedAt`, and
compares them with the observation the last run left. A prefix ending in
`/` is asked for as a `refPrefix`, as many branches as the last run saw
plus one; any other prefix is its directory plus a search for the rest,
a page of 100, with the matches filtered by the prefix after. A repository without a config is asked only for
`HEAD:patchula.pkl`.

The same answer sets the next probe an interval (`server.freshnessSecs`) on.
Each tick takes at most twice the installation's share of the interval
(and never less than one full query), so a start with every repository due
spreads its first round instead of bursting. A
difference queues the repository with `Probe`, an inventory entry. A run
that wrote reads its repository again with the probe's own selection once
its writes are done (one GraphQL query, site `observe`) and leaves that as
its observation, so the probe compares GitHub with what the run left. When
that read fails, the run leaves no observation and its first probe queues
it to read what it left. A repository the probe cannot read twice in a row is
queued too. A repository the allowlist no longer admits is passed over
until its next probe time. A result is applied only to the row version it
read and only while the queue holds nothing for the repository. Each query reads
`rateLimit`; while an installation has less than half its GraphQL budget
left, the probe sends nothing more for it, that round's remaining batches
included, until the budget resets. A round that sends queries logs their
count and points at info level.

The probe does not see repository settings, checks or reviews; those wait
for the repository's next run.

## The timer

A task of its own, supervised like the poller and the probe (a timer that
stops stops the server), ticks every second. Each tick queues every
settled repository whose due time passed (`Due(reason)`, a replay entry,
which tells the replay what fired) and moves the due time an interval on;
the settle that follows writes the real one, and a claim that settles
nothing is not queued again every tick. Rows nothing has settled yet (a
first start, the first start after the upgrade) are spread over F at a
fixed per-repository offset instead of all running at once. When the
operator settings (less the queue's own) or the build differ from those a
settled answer was computed with, the timer makes that answer due within F
at its offset (`Due(Settings)`), and its replay runs it. It starts
each installation's discovery once per F at an offset of its own (at once
for an installation nothing is settled for, such as on a first start), and
discovery queues only repositories new to the installation: a known one
has its settled row, its own due times, the changes it reads and the
probe. It lists the App's installations at most once per F.

Due times come from the answer ([the replay](/internals/engine/#the-replay)):
a held-back release's eligibility, a lockfile defer, an hourly PR quota,
an interval on for an input nothing polls, and each schedule window's next
opening and closing. A window's edges move by a fixed per-repository offset
within `server.windowSpreadSecs`, so repositories sharing a window start
apart and in the same order every time; the settle at the closing records
the turn past the window's times, so a later release waits for the next
opening. Lockfile maintenance's default window opens on Monday at 00:00 UTC
plus an offset of up to four hours fixed by the repository's name, closing
at 04:00, for the CLI and the Action as well.

If the poller falls more than an interval behind on a watch row with
dependents and no failure to explain it, the timer queues those dependents
with `StaleStore`, a full entry that reads live, once per interval per row,
and logs a warning. A failing row is backing off, not behind: its
dependents read through it as a run always does.
