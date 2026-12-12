---
title: "Dependency dashboard"
description: "The dependency dashboard issue: what it lists, the checkboxes that act on updates, and how to turn it off."
---
The dashboard is on by default. To turn it off:

```pkl
prs { dashboard = false }
```

With the dashboard on, the Count keeps one issue per repository, titled
"Count Patchula's dependency dashboard" to begin with. Rename it if you like: he finds it by a
hidden marker and by who wrote it, not by title. Turning the dashboard off
closes the issue; turning it on again opens a new one.

## What it shows

In order:

1. known vulnerabilities, most severe first: a summary callout, a table with
   one row per package and version (listing the first five files it appears in
   and a count of the rest, its advisories as links, and the fix once: the
   open PR or batch PR that fixes it, "fixed in X, whose PR was closed",
   "fixed in X, not proposed", or "no fixed release yet"), and a collapsed
   advisory details table. A severity badge shows only when the advisory
   carries a rating or a CVSS vector (see
   [severity](/guide/security/#severity));
2. tooling warnings: caution callouts for updates set to merge in a repository
   whose CI, required checks or delivery don't back that up, with the open PRs
   each affects, and the ones you silenced with `warnings.quiet` collapsed
   under "Silenced" (see
   [tooling warnings](/guide/auto-merge/#tooling-warnings)); the section goes
   once the condition clears;
3. images the Count can't vouch for: a warning callout and table of pinned
   images whose SBOM can't show what a rebuild fixes, with the reason, and the
   ones you silenced with `security.quietImages` collapsed under "Silenced"
   (see [container image rebuilds](/guide/security/#container-image-rebuilds));
4. open PRs, with their update-type badges and a checkbox on each batchable
   update PR to add it to the [batch PR](/guide/batch/), followed by updates
   carried in the batch ("Batched") and the ones he merged ("Merged");
5. pending updates, grouped by why they wait, each group collapsed with its
   count: release age, the repository's cooldown, schedule windows,
   `prs.concurrent`, `prs.perHour`, and other reasons. A group says its reason
   once, and whether ticking a box creates the update now; each line names
   only the update and what is its own, such as the time a release-age hold
   becomes eligible ("eligible 31 Oct 08:29 UTC"). An update held by the
   repository's committed [Cargo
   cooldown](/guide/lookup-policy/#cargos-cooldown) names the config file and
   the eligible time, with no box to tick — not even the Count can create it
   early. Once past the floor but still inside `waitHours`, it moves to the
   release-age group and its box returns. Under other reasons, a held
   update's lockfile or tool failure shows a short reason, with the decisive
   lines of the tool's output (from its first error, at most 10 lines) in a
   collapsed block. The full output stays in the CLI log and the JSON report;
6. template updates, which have no PR or checkbox
   ([Copier](/guide/managers/#copier)), and, under "Newer versions not proposed",
   releases whose declaration cannot be rewritten to allow them without
   guessing, each with the specific constraint that blocks it;
7. updates you closed ("Updates you closed"), with a box to recreate each
   suppressed target;
8. lookup warnings, errors and stale results. Each retry box covers one
   manager, package and source across files. The Count matches warnings by
   package and source, so two packages can share a display name without
   sharing warnings.
9. report warnings, including warnings about a whole file or source and
   package warnings that could not be matched to a declaration.
10. skipped declarations ("Skipped"): versions a manager found but does not
    keep current, such as a tool version in a workflow step's `with:`
    ([version inputs](/guide/managers/#version-inputs)), each with its file and
    line and why, so you can move it somewhere the Count tracks;
11. every detected dependency, collapsed by manager and file.

Package names are code. Text that comes from outside the Count (tool output,
registry errors, advisory summaries, PR titles) is written so that GitHub
doesn't read a mention or an issue reference in it: an `@` or `#` followed by
a name or number gets an invisible zero-width joiner, and links to GitHub
issues and pull requests go through `redirect.github.com`. Nobody is
notified, and nothing is linked back, by what a tool printed. The same goes
for PR bodies.

The issue body is bounded to GitHub's size limit. An unchanged dashboard is not
rewritten: the Count compares the rendered content with the issue's actual
body, so ticks and edits are noticed even when his own records say nothing
changed. The footer's avatar names the release that wrote it and is left out
of the comparison, so a new release alone rewrites no dashboard; the next real
change brings the footer up to date.

## Checkboxes

Ticking a box asks for one thing:

- Re-check this repository: look everything up again and regenerate or
  rebase its branches. Release age, limits and your closures still apply to new
  updates.
- Add an open PR to the batch: move that open update PR into the
  [batch PR](/guide/batch/) and close the original, the same as ticking the box
  on the PR itself.
- Create a held-back update now: skip the release-age wait, PR limit or
  schedule window for that one update. Everything else, digest pins, lockfile
  generation and ownership checks, still applies — and a hold by a committed
  Cargo cooldown is the wait a tick cannot waive, so it carries no box.
- Recreate a closed update: open a new PR for the same target and leave the old
  one closed.
- Retry a failed lookup: fetch the source again despite cached freshness.

Each box is unticked once its action is done, or disappears when its row is
resolved. Boxes are read on live runs only; `lookup` and `--dry-run` never
consume them. Box wording says when the click takes effect; see
[`--recheck`](/reference/cli/).

A box only counts when the Count's own hidden action marker is on that line and
the issue is his. Copies made by someone else, duplicate actions and examples in
code fences are ignored.

A release-age target you create early is remembered, in the cache and in a
marker on the resulting PR, so a later run does not revert it while its wait is
still running.
