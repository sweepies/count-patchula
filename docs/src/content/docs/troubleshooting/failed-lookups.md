---
title: "Failed lookups"
description: "Interpret lookup failures, distinguish them from skipped declarations and retry a registry request."
---

A repository can be `complete` even when a package lookup failed. Both `lookup` and `apply` exit with code 4 if the report contains [lookup failures](/reference/report/#lookup-failures).

Run `patchula lookup --json` in the checkout. For each `lookupFailures` item, match `path`, `package` and `datasource` to the affected dependency. Read `message` alongside `kind`.

## Choose a fix

| Kind | What to check |
|---|---|
| `auth` | Confirm the [registry URL](/guide/sources/#package-registries) and the operator’s [credentials and installation access](/guide/private-registries/). |
| `not-found` | Compare the package name and registry with the declaration. Check for a renamed package, missing tag or incorrect scope mapping. |
| `network` | Check connectivity from the runner and the registry’s response. Retry after a temporary outage. |
| `rate-limit` | Wait for the host’s limit to reset. Check for a stale-data warning before relying on a cached result. |
| `parse` | The source returned a response the Count could not read. Verify the endpoint and expected [source format](/guide/sources/). |
| `other` | Follow the message for that package. A missing image digest can fail even after the tag lookup worked. |

## Retry the right step

Use **Retry a failed lookup** on the [dashboard](/guide/dashboard/#checkboxes). The next live run fetches that manager, package and source again across files. A dry run leaves the checkbox pending.

If lookup succeeds but the lockfile tool cannot download the package, check [lockfile failures](/troubleshooting/lockfiles/). The operator controls tool access separately.
