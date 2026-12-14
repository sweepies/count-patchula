---
title: "Custom extractors"
description: "Use the regex manager to capture a version, package name and registry from a custom file format."
---

The `regex` manager finds versions the built-in managers do not know about.
Select files with `paths` and give one or more Rust regexes. Each pattern must
capture `current`.

```pkl
extractors {
  new Extractor {
    note = "Versions pinned in a Makefile."
    paths { "Makefile" }
    patterns { #"(?<dependency>[a-z0-9-]+/[a-z0-9-]+)@v(?<current>\d+\.\d+\.\d+)"# }
    source = "github-releases"
    extract = #"^v?(?<version>.+)$"#
  }
}
```

`source`, `dependency`, `package` and `scheme` are templates. They can be
literals or substitute captures with `{capture}`; by default they expect
`source` and `dependency` captures, and the dependency doubles as the package
identity. `scheme` picks the version comparison. `extract` normalises registry
tags and needs a named `version` capture. `registry` is the URL of the [package
registry](/guide/sources/#package-registries) to read, for npm, PyPI,
Packagist, NuGet, RubyGems and Terraform, and is a template too.

## Image digests {#digests}

For a `docker` or `oci` source, a `digest` capture pins the image's content
digest beside its tag. An update rewrites both: the new tag, and that tag's
digest (for a multi-arch image, the index digest, as the container managers
pin). When only the image behind an unchanged tag moves, the Count refreshes
the digest alone. `imageDigests` and the `digest` rule option apply as they do
to any container image. With digests off, a tag update for the image fails,
as it does for any pinned image, rather than write the new tag beside the old
digest, which would still pull the old image.

```pkl
extractors {
  new Extractor {
    note = "An OpenBao plugin image inside HCL."
    paths { "apps/openbao/helmrelease.yaml" }
    patterns {
      #"image\s*=\s*"(?<dependency>ghcr\.io/[^:"]+):(?<current>v[^@"]+)@(?<digest>sha256:[0-9a-f]{64})""#
    }
    source = "docker"
  }
}
```

The capture must be `sha256:` or `sha512:` followed by its hex digest. It may
sit anywhere in the match, apart from `current`. An optional capture that
takes no part, or matches nothing, leaves the dependency unpinned, as without
one: the Count only changes a digest it found, and never adds one.

Rust regexes have no lookaround or backreferences. Pkl raw strings such as
`#"(?<current>\S+)"#` avoid double escaping.

## Registry selection {#registry}

For npm, PyPI, Packagist, NuGet, RubyGems and Terraform, set
`registry` to a template such as
`"{registry}"` for an HTTPS registry URL. NuGet expects a v3 service index
and Terraform expects `https://host`. An unmatched or empty capture selects
the public registry. Without the template npm follows `.npmrc`.
