---
title: "Terraform"
description: "How the Count handles provider locks, module subdirectories, private hosts and Terraform version pins."
---

The `terraform` manager reads providers and registry modules in `*.tf`, provider versions in `.terraform.lock.hcl` and Terraform itself in `.terraform-version`. A module's `//subdirectory` selects code within the module. The Count looks up the version of the whole module. Provider and module versions have no dates, so they have [no release-age wait](/guide/lookup-policy/#releases-without-a-date).

## Registry selection {#registry}

A host in a provider or module address selects that host's registry through
`.well-known/terraform.json`. Unqualified addresses, `registry.terraform.io`
and `registry.opentofu.org` use public registries. Terraform treats module
addresses on GitHub and Bitbucket as Git repositories and the Count skips them.

## Provider lockfile

Check the [Terraform command](/guide/lockfiles/#tools-by-lockfile) and [tool version](/guide/lockfiles/#which-tool-version) if a provider update fails. For a private registry, check [credentials for lockfile tools](/guide/private-registries/#private-registries-in-lockfile-tools).
