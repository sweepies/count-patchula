---
title: "GitLab CI and Woodpecker"
description: "Find image and include references in GitLab CI and Woodpecker pipelines."
---

## GitLab CI

`gitlabci` reads the `image` and `services` of every job, `default` and hidden
`.template` jobs, as a string or as a `name:` mapping. Images are pinned to
digests by default, like images everywhere else, and GitLab's own registry,
`registry.gitlab.com`, is read with the anonymous tokens gitlab.com issues. It
also updates CI/CD component references
(`include: - component: gitlab.com/components/sast/sast@3.4.0`) from the
component project's tags. `~latest` and commit SHAs are left alone.

`gitlabci-include` updates the `ref` of `include: project:` entries from that
project's tags. Refs and component versions are written as the tag is named,
since GitLab loads them by exact name. Entries without a `ref`, branch names and commit SHAs are left
alone, and so are `local`, `remote` and `template` includes. A ref or
component reference shared through a YAML anchor is skipped, since one tag may
not exist in every project that uses it; an anchored image is edited once, at
the anchor.

Project includes resolve on `gitlab.host`, gitlab.com by default, and so does
`$CI_SERVER_FQDN` (or `$CI_SERVER_HOST`) at the start of a component reference.
A self-hosted instance works when it has a `gitlab` label in its host name,
such as `gitlab.example.com`, whether it is named in the component reference or
in config:

```pkl
gitlab { host = "gitlab.example.com" }
```

Other GitLab CI variables are not expanded. An image such as
`$CI_REGISTRY_IMAGE:latest` or `${CI_DEPENDENCY_PROXY_GROUP_IMAGE_PREFIX}/node:22`
is skipped.

## Woodpecker

`woodpecker` reads the images of steps, services and the `clone` step, under
`steps:` or the older `pipeline:` key, written as a map or a list. Only the
root `.woodpecker.yml` or `.woodpecker.yaml` and files directly inside
`.woodpecker/` are workflows. Images, plugins included, are pinned to digests
by default like any other container image. An image defined once under a YAML
anchor and aliased by several steps is one dependency, edited at the anchor;
one merged into a step with `<<: *anchor` is read too.

An image built from a variable, such as `golang:${GO_VERSION}` from the
workflow's `matrix` or `${REGISTRY}/tool:1` from the environment, is only
known when the workflow runs, so it is skipped.
