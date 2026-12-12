---
title: "Helm"
description: "Update chart dependencies in Chart.yaml and requirements.yaml and understand changes to the chart lock."
---

`helm` reads `Chart.yaml` dependencies from HTTPS and `oci://` repositories,
and those in the deprecated `requirements.yaml` beside a `Chart.yaml`, where
a chart of `apiVersion: v1` lists them.
An `oci://` chart is an image to the Count: its registry digest follows
`imageDigests`, like a container image's, whether it is declared in
`Chart.yaml`, Kustomize `helmCharts` or a Flux source.

For image tags in values files, see [Containers and Kubernetes](/ecosystems/containers/#workloads-and-digests). For chart changelogs, see [Helm release notes](/guide/release-notes/#helm-charts).

## Regenerating chart locks {#lockfile}

`helm dependency update` resolves every dependency in `Chart.yaml`, and in a
deprecated `requirements.yaml` beside it, against its chart repository,
downloads the chart archives into `charts/` and writes the chart's lock:
`Chart.lock`, or `requirements.lock` for a chart of `apiVersion: v1`. Only
the lock is kept; the archives are deleted after the run, and the run fails
if Helm changed or removed any other file in the chart. Helm resolves each dependency again on every run, so a dependency
declared as a range moves to its newest matching release along with the one
the update names. A run that resolves exactly what the lock records changes
only its `generated` timestamp, which is not published.

Helm runs nothing it downloads to do this: a chart's templates and hooks run
only when it is installed. It runs with its own configuration, data and
cache directories and an empty plugin directory, so no downloader plugin
handles a repository scheme. HTTP and OCI chart repositories work as Helm
reads them, without `helm repo add`; a dependency that names a repository
by alias (`@name` or `alias:name`) fails, since the run has no repository
list of the repository's own. A chart that commits its archives under
`charts/` holds the update: the archives would go stale beside the new
lock, and the Count writes text files only.

A `file://` dependency is followed only when it names a chart directory
inside the repository, resolved against the chart's directory the way Helm
resolves it, with no symbolic link on the way or inside. An absolute path,
one that climbs above the repository root, one with no `Chart.yaml`, or a
repository with anything but printable ASCII in it (whitespace or a control
character, which Helm rewrites or drops before it reads the path) holds the
update with the reason: Helm would read that chart, and record its name and
version in the lock, from wherever the path points on the Count's
server. These are Helm 4.3.2's rules, so a repository that pins another
Helm version is refused.

Helm still reads a chart's `requirements.yaml` whatever its `apiVersion`,
and decodes it over `Chart.yaml`: its dependencies, and its `apiVersion` if
it sets one. So the Count updates the dependencies of both files, checks the
`file://` repositories of both and finds credentials for the repositories of
both. A chart of `apiVersion: v1` (or with none) keeps `requirements.lock`;
any other keeps `Chart.lock`. Helm reads either lock, for a chart of any
`apiVersion`, to decide whether the one it resolved is new, so a chart that
holds the lock it does not keep beside the one it does holds the update. The
Count reads both files
the way Helm does, matching field names such as `repository` in any case,
and holds the update with the reason when either is one it cannot read
exactly as Helm does: a file that does not parse, or that holds more than
one YAML document, a duplicate key, a merge key (`<<`), an anchor, an alias
or a tag, or a key with anything but ASCII where Helm matches field names.
Helm reads such a file differently from a plain YAML reader (the first
document, the last of duplicate keys, merge keys merged), so a dependency
the Count missed could name a chart outside the repository.

After Helm runs, every `file://` repository the new lock records is
checked again the same way, and a lock that records a chart outside the
repository is discarded and the update held. That check keeps such a chart
out of a commit; Helm has already read it by then. The check before the run
is what keeps Helm from reading it.
