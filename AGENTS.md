# AGENTS.md

Count Patchula is a dependency update bot for GitHub, written in Rust. The
binary is `patchula`. Docs live in `docs/` and are the published site, built
with Astro Starlight; the pages are under `docs/src/content/docs/`.

## Working

- Every tool comes from mise, and every repeatable action is a mise task
  (`mise tasks` lists them). Add a task for a new workflow rather than a script.
  A task that runs a command or two in order is an entry in `tasks.toml`,
  which `mise.toml` includes.
  Anything longer is a nu file task under `mise-tasks/` (with `#MISE` and
  `#USAGE` headers) that works on nu's structured data instead of jq and string
  handling; never shell inside a workflow. JavaScript packages go through aube.
  `crates/testkit/tests/repo_invariants.rs` checks the nu shebang (only the
  `cc` and `ar` wrappers stay sh), the description header, multi-line workflow
  shell, aube, inherited crate versions and `#[deprecated]`.
- Changes are hard cutovers: rename, remove and migrate in one change, with no
  compatibility shims, aliases or deprecated paths left behind.
- State a fact about one manager, source or scheme once, in the table that
  owns it: a manager's file names, roles, credential scans and public-only
  verdicts are its row in `crates/manager/src/roles.rs` (`files`), its
  extraction is its `Ecosystem` descriptor. Match a `words!` enum
  exhaustively, never with `_ =>`, so a new variant fails to compile until
  every consumer decides; the dispatch modules deny
  `clippy::wildcard_enum_match_arm`.
- Tests are offline and replay HTTP cassettes from `fixtures/`. Record new ones
  with `PATCHULA_RECORD=1` (see `mise run fixtures:record`); the fixtures scan
  rejects anything that looks like a secret.
- An intended change to extraction or proposal rules updates the corpus
  snapshots with `mise run corpus:snapshot`. Review the diffs in
  `tests/corpus-extraction.tsv` and `tests/corpus-proposals.tsv` as part of
  the change.
- A change to CLI flags regenerates `docs/src/content/docs/reference/cli.md`
  and `generated/` with `mise run docs:cli`; `crates/cli/tests/cli.rs` fails
  until the page matches.
- User-facing behaviour changes update the matching page under
  `docs/src/content/docs/guide/` in the same commit. The compatibility matrix
  is `docs/src/content/docs/renovate/compatibility.md`; every manager, source
  and scheme must appear there and on its guide page
  (`crates/words/tests/docs_parity.rs`).
- Document a major deviation from Renovate, one a Renovate user would trip
  over, in `docs/src/content/docs/renovate/departures.md`.

Architecture, caching and the HTTP test design are in
`docs/src/content/docs/internals/`. Read the relevant page before changing the
engine, cache or GitHub client. Read `internals/threat-model.md` before
changing credentials, lookups, caches shared between repositories, or anything
that runs a tool: every guard there should follow from it.

## Voice

The Count is "he". Strings a user sees from the bot (PR bodies, dashboard,
CLI summaries) can be whimsical, in the Count's voice. Docs and code comments
are plain and direct.

## Done

A change is done when every CI check on GitHub is green after pushing. GitHub
runs the tasks in `mise run ci` as parallel jobs, so run only the checks for
what changed locally, such as one crate's tests. Commits use conventional commit
messages (`feat(manager): …`, `fix(lookup): …`). Judge them against the latest
release, not main: mark a commit breaking (`!` or a `BREAKING CHANGE:` footer)
only when it changes behaviour that release shipped. A PR that only reworks or
reverts work added since the latest release takes a plain type and the
`release-note:skip` label, which keeps it out of the release notes.

## Releases

The release bot (`.github/workflows/release-bot.yml`, tasks in
`mise-tasks/release/`) releases from those commit messages: after CI passes on
main it keeps a `release-next` PR at the next version (git-cliff, `cliff.toml`),
and tags the merge, which starts `release.yml`. It doesn't merge the PR on its
own. Never bump the version yourself: it lives only
in `Cargo.toml`'s `workspace.package`, the docs write the current release as
`@@version@@`, and the help snapshot holds `{version}`. Code that prints the
version reads `env!("PATCHULA_VERSION")` (`crates/build_version.rs`): the
release build sets it from the tag, so a prerelease reports `X.Y.Z-rc.N`.

Every release is preceded by a prerelease that the owner watches on their App
server:

1. Run the Release bot workflow by hand with `step: prerelease`
   (`release:prerelease`). It tags the `release-next` head as
   `vX.Y.Z-rc.N`, the next candidate of that version, once the head is the
   bot's exact bump of main and its checks passed. The tag runs `release.yml`,
   which publishes a GitHub prerelease and the image
   `ghcr.io/sweepies/count-patchula:X.Y.Z-rc.N`, and moves the image's `rc`
   tag, which always points at the newest prerelease. It moves neither
   `latest` nor `X.Y.Z`. Its notes are the plain list of commits since the
   last release (`release:commits`), never communique's.
2. Point the App server at `X.Y.Z-rc.N` (or `rc`) and watch it work.
3. Run the workflow with `step: release` (`release:merge`). It merges
   `release-next` only when a `vX.Y.Z-rc.N` tag ships the same as its head,
   meaning they differ only in files no release is built from (docs, CI,
   tests; the lists are in `mise-tasks/release/merge`), and that tag's GitHub
   prerelease is published, so a candidate whose release workflow failed
   doesn't count. Main must still be that head's parent. When main moves, the
   bot moves `release-next`; if anything the release is built from changed,
   cut a new candidate.
