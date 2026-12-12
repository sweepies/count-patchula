---
title: "PHP"
description: "Update Composer packages, check registry precedence and understand PHP version constraints."
---

`composer` reads `require` and `require-dev`, skipping platform packages
(`php`, `ext-*`, `lib-*`), `dev-` branches and `*`. A package is looked up in
the Composer repositories `composer.json` configures, in Composer's order and
with their `canonical`, `only` and `exclude` settings, then Packagist, unless
`composer.lock` records where it came from. Packages a path or inline
repository provides, or the lock records from a VCS or other non-registry
repository, are listed as skipped; see
[package registries](#registry). `composer update` runs with
`--no-install --no-scripts --no-plugins`, so no repository code runs. The PHP
version constrains resolution; extension requirements do not, since they
describe where the app is deployed, not the runner.

## Registry selection {#registry}

1. **Check the lock.** Unless `config.lock` is false, a Packagist
   `notification-url` selects Packagist. A different registry marker limits
   the search to configured repositories.
2. **Search in order.** For an unrecorded package follow `repositories`
   in file order, then Packagist unless disabled or replaced. An entry
   keyed `packagist.org` replaces the final default. A named `false`
   disables a later entry of that name. Respect `only` and `exclude`.
3. **Combine versions.** Stop at the first matching canonical repository
   (the default). With `canonical: false` continue, keeping the earlier
   source’s version when two sources supply it.

Composer 2 repositories supply `packages.json` and either `metadata-url`
or inline packages with recursive `includes`. Availability lists and
patterns limit metadata requests. Missing package metadata means the
search can continue. A missing root or include, cyclic includes, mixed
inline and metadata definitions for the package, and Composer 1 providers
fail the lookup. Includes resolve from the repository URL after removing
a trailing JSON filename, even for names that look like URLs.

Path and inline packages are skipped when identified. A VCS or artifact
repository, unknown type, repository with `options` or unresolved path
can block any package that reaches it. Narrow the repository with `only`
or commit `composer.lock`. Plugins can add sources, so packages missing
from the lock may still be ambiguous. Invalid JSON, malformed repository
lists and unreadable locks block the whole project.

## Regenerating composer.lock {#lockfile}

The Count downloads a prebuilt [static-php](https://static-php.dev) CLI
through mise's http backend: no compiler or system libraries, but it needs an
exact `x.y.z` version. mise's own `php` tool has only plugin backends, which
no mise of the Count runs.
