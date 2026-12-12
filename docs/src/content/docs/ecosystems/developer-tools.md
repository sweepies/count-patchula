---
title: "pre-commit, dev containers and Copier"
description: "Update hook versions and development container features, and find newer Copier templates."
---

## pre-commit

The Count reads `.pre-commit-config.yaml`. `pre-commit` updates each hook repository's `rev` on GitHub, GitLab, Codeberg
and Gitea/Forgejo hosts, skipping `local` and `meta` hooks and bare commit pins.
A `rev` is written as the tag is named (`v1.0` becomes `v1.1`, not `v1.1.0`),
since pre-commit checks it out by that name. pre-commit accepts any git ref
as a `rev`, so a branch name or another ref that names no version is left
alone: there is no version to look up, and no error.

## Dev containers

In `devcontainer.json` and `.devcontainer.json`, `devcontainer` reads the `image` and OCI `features`, whose version lives in the
feature key (`ghcr.io/devcontainers/features/node:1`).

## Copier

`copier` reads the template a project was generated from: `_src_path` and the
tag in `_commit` of each answers file. Templates on GitHub (`gh:` included)
are looked up as `github-tags`, and templates on GitLab (`gl:` included),
Gitea and Forgejo as `forge-tags`, compared as `pep440` versions. SSH URLs
are looked up over the same host's API. A template on any other host, a local
template, or a `_commit` that is not a release tag (such as
`v1.4.0-5-g1a2b3c4`) is skipped.

A newer tag is reported, never proposed: the run summary, the JSON report
under `notices`, the [dashboard](/guide/dashboard/) and the
[TUI](/guide/tui/) show "template gh:acme/template: v1.4.0 → v1.6.0
available", with a compare link where the host has one. The release-age wait
and rules apply as usual, and the kind is `template`. The Count never opens a
PR for it or edits `_commit`; see the
[departure](/renovate/departures/#copier-templates).

`patchula apply --copier` and the TUI's Templates tab can run your own
`copier update` on request; see [applying updates](/guide/apply/#copier-templates).
