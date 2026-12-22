---
title: "Grouping updates"
description: "Put related packages on one branch, split out an exception and choose between groups and the batch PR."
---

Use a group when the same dependencies should be reviewed together on every run. To combine a few updates just this once, use the [batch PR](/guide/batch/).

## Keep a tool and its plugins together

Add these [rules](/guide/rules/) to `patchula.pkl`. The first groups ESLint and its plugins. The second gives one plugin its own PR.

```pkl
rules {
  new Rule {
    note = "Keep ESLint and its plugins together."
    select { packages { "eslint"; "glob:@eslint/*"; "glob:eslint-plugin-*" } }
    apply { group = "eslint" }
  }
  new Rule {
    select { packages { "eslint-plugin-react" } }
    apply { group = "" }
  }
}
```

The exception comes last because a later rule replaces an earlier value. With the default branch prefix, ordinary updates use `patchula/eslint` and majors use `patchula/major-eslint`. Preview the [branch names](/guide/pull-requests/#branch-names) with `patchula run --dry-run --dir .`.

## When dependencies already move together

- A [shared declaration](/guide/managers/#declarations-kept-at-a-root) has one editable version. Set policy on the root declaration. A rule on a member cannot split the edit.
- [Pkl packages](/ecosystems/pkl/#pkl-packages-move-with-their-repositorys-other-dependencies) can share a group with other dependencies from the same repository. Set `group = ""` to opt out.
- Sharing a lockfile alone does not group packages. Each proposed branch regenerates the lock it needs.

New pins never join a group; they stay on their [pin branches](/guide/pull-requests/#branch-names). Renaming a group changes the branch identity. A [previously closed target](/guide/pull-requests/#closing-a-pr) can appear again under the new name.
