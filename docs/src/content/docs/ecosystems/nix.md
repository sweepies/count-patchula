---
title: "Nix"
description: "Update flake inputs, see which references are skipped and check changes to flake.lock."
---

`nix` reads the `flake.lock` next to each `flake.nix`. Every direct input of
the root flake is a dependency named after the input, such as `nixpkgs`, with
its fully qualified root URL as the package (`https://github.com/NixOS/nixpkgs`)
and the reference it was written with as the current value
(`github:NixOS/nixpkgs/nixos-unstable`). Inputs that only `follows` another one
have no lock of their own and are not dependencies. Transitive inputs move with
the input that brings them in.

The Count finds out what each reference points at now and proposes the new revision as a `digest` update dated
by the commit's `lastModified`, so the release-age wait applies. The branch,
`patchula/nix-nixpkgs` (`patchula/nix-dev--nixpkgs` for a flake in `dev/`), runs `nix flake update nixpkgs`, and the lock nix
writes is the whole change; `flake.nix` is never edited. An input pinned to a
tag or commit in its URL, such as `github:numtide/flake-utils/v1.0.0`, does not
move, the same as with nix itself.

GitHub names the commit of a `github:` input, and NixOS's channel server that
of a `https://channels.nixos.org/` tarball. For every other input the Count
runs `nix flake prefetch`, which downloads and unpacks its source, so such a
lookup takes longer.

Every input type nix fetches without running anything is followed:
`github:`, `gitlab:` and `sourcehut:` (on their public hosts or a `host=` of
their own), `flake:` registry names, and `git+https`, `tarball+https` and
`file+https` URLs, on any host. A tarball or file input moves when what its
URL serves changes. Some are skipped, each with its reason:

- `path:` and `git+file:` inputs that leave the repository; a `path:` input
  inside it changes with the repository, so it is skipped too.
- ssh URLs, which would authenticate with the machine's own keys.
- plain `http`, which has no transport security: anyone on the network path
  could swap what nix locks.
- Mercurial (`hg+https`), which nix fetches by running `hg`, a binary the
  Count's nix runs do not ship. How nix runs, and how the inputs it fetches
are checked, is under [Lockfiles](#lockfile).

## Regenerating flake.lock {#lockfile}

nix is not in mise's registry, so the Count installs a pinned static build of
nix 2.35.5 (Hydra's `buildStatic` binary for x86-64 and ARM64 Linux) through
mise's http backend, checked against its SHA-256. It needs no `/nix`, daemon
or root. There is no static nix for macOS, so on a Mac a `flake.lock` update
fails with a clear reason.

nix runs with a private chroot store (`--store local?root=…`) in the tool
store, its own HOME and configuration directory, and only these settings:
`experimental-features = nix-command flakes`, `accept-flake-config = false`
(a flake's `nixConfig` is ignored) and `max-jobs = 0` (nothing is built). The
system and user `nix.conf` are not read. The GitHub token reaches nix only as
`access-tokens = github.com=…`, for its GitHub API calls. Locking reads
`flake.nix` but does not evaluate the flake's outputs, so no repository code
runs.

nix fetches what `flake.nix` declares, so before it runs the Count reads the
declared inputs, nested input overrides included, under nix's restricted
evaluation, which fetches nothing and reads only the flake's directory. An
input `flake.nix` adds or points somewhere refused fails the branch before any
request. After nix runs, every node it added or changed in the lock is checked
the same way, and an update must lock exactly the revision that passed the
lookup and its release-age wait: if the branch moved in between, the update
fails and is retried with the newer revision. Inputs that an upstream flake
declares for itself are fetched by nix before the lock can be checked; a lock
that reaches outside is still never published.
