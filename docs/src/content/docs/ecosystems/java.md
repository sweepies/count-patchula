---
title: "Maven and Gradle"
description: "Find managed versions, catalog entries and wrapper pins, and choose a Maven repository."
---

Maven reads `parent`, `dependencies`, `dependencyManagement`, build `plugins`,
`pluginManagement` and `extensions`. A `${property}` version is edited where the
property is defined. A `pom.xml` under `src/<set>/resources/` or a test
source set (`src/test/`, `src/it/`, or any set named for tests, such as
`integrationTest` or `integration-test`) is a template, such as an
archetype's, or a test fixture: it is neither updated nor read for
repositories, unless a `<module>` or a parent's `<relativePath>` names it,
or it is at `../pom.xml` from a POM whose parent has no `<relativePath>`,
where Maven looks by default.

Gradle reads version catalogs, literal coordinates, `group:/name:/version:`
notation and `id "…" version "…"` plugins in every Gradle script. It resolves
versions kept in `ext` blocks, `def`/`val` locals, `extra[...]`, map literals
such as `versions += [jackson: "2.15.0"]`, and `gradle.properties`.

Gradle skips anything under `src/` except `src/main/`, since test resources
hold fixtures; a name defined twice; computed values; the project's own
`version`; and packages reached through several variables, which are
deliberate parallel versions such as Kafka's compatibility pins. A script with a
comment, string or template that never ends is skipped with a warning, since
Gradle could not compile it either; its comments are found by the same lexer
that reads its repositories. The wrapper's
`distributionUrl` upgrades, and a recorded `distributionSha256Sum` is replaced
with Gradle's published checksum. A `distributionUrl` on a mirror, such as an
Artifactory or Nexus proxy, gets the checksum Gradle publishes on
`services.gradle.org` for the same file name (`gradle-<version>-bin.zip` or
`-all.zip`): a mirror serves Gradle's own bytes, and the wrapper checks them
against that checksum when it downloads. The mirror is never contacted. A
wrapper without a `distributionSha256Sum` line gets none, as with Renovate.

Versions keep their release variant: Guava's `33.4.8-android` never becomes
`33.7.2-jre`.

## Registry selection {#registry}

The Count uses Maven Central, Google’s Maven repository for Android groups
and the Gradle Plugin Portal for plugins. Another repository anywhere in
the build can change which artifact wins. Private Maven repositories are
unsupported. One warning identifies the offending file and, when available,
its repository address.

**Maven.** Check repositories, plugin repositories and mirrors in build
POMs, profiles, `*settings.xml` and files referenced through modules,
`relativePath` or `.mvn/maven.config`. Publishing destinations in
`distributionManagement` and template or test POMs
don’t count.

**Gradle.** Check scripts, included builds, `buildSrc`, `build-logic`,
`build-conventions` and `gradle/plugins`. Test and resource sets, imports,
qualified names and publishing blocks are excluded. Plain `mavenCentral()`,
`google()`, `gradlePluginPortal()` and `jcenter()` calls work. Custom
repositories, `mavenLocal`, `ivy`, `flatDir`, `exclusiveContent` and changes
through `repositories.all` or `repositories.add` block the build even with
content filters. Keep `includeBuild` literal and in settings. Use a plain
path, `file(…)`, `rootProject.file(…)`, `$rootDir` or `$projectDir` for
`apply from`. Unreadable or computed build logic can block discovery.

The Count can’t see extra repositories supplied by plugins, build extensions,
init scripts or CI settings outside the repository.
