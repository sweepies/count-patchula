//! The repositories Maven and Gradle builds try for each artifact, in the
//! order the real tools try them, and the builds the Count refuses because
//! it cannot read them.
use patchula_manager::{Fetched, Files, ParentPom, RemotePoms, Scanner};
use patchula_words::Manager;

const UNREAD: &str = "\u{0}unread";
const CENTRAL: &str = "https://repo.maven.apache.org/maven2";
const PORTAL: &str = "https://plugins.gradle.org/m2";

fn config() -> patchula_config::Config {
    patchula_config::load(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/renovate-migration.pkl"
    )))
    .unwrap()
}

fn files(entries: &[(&str, &str)]) -> Files {
    entries
        .iter()
        .map(|(path, text)| {
            let text = match *text {
                UNREAD => patchula_manager::Text::Unread(patchula_manager::Unread::Failed),
                text => text.into(),
            };
            ((*path).to_owned(), text)
        })
        .collect()
}

/// What a lookup of `name` from `file` is given when a repository holds
/// `entries`.
#[derive(Debug, PartialEq, Eq)]
enum Lookup {
    /// The public repositories, as the Count has always read them.
    Public,
    /// These repositories, in order.
    Tries(Vec<String>),
    /// None: the lookup fails, for this reason.
    Fails(String),
}

fn scanner(manager: Manager) -> Scanner {
    let mut config = config();
    config.managers = vec![manager];
    Scanner::new(&config).unwrap()
}

fn lookup(manager: Manager, entries: &[(&str, &str)], file: &str, name: &str) -> Lookup {
    lookup_with(manager, entries, &RemotePoms::new(), file, name)
}

/// What a lookup is given once `parents` were fetched for the build.
fn lookup_with(
    manager: Manager,
    entries: &[(&str, &str)],
    parents: &RemotePoms,
    file: &str,
    name: &str,
) -> Lookup {
    let extraction = scanner(manager)
        .extract_with(&files(entries), parents)
        .unwrap();
    let dep = extraction
        .dependencies
        .iter()
        .find(|d| d.file == file && d.name == name)
        .unwrap_or_else(|| panic!("{file} {name}: {:?}", extraction.dependencies));
    match &dep.registry {
        None => Lookup::Public,
        Some(patchula_config::Registry::Repositories { urls, .. }) => Lookup::Tries(urls.clone()),
        Some(other) => Lookup::Fails(other.recorded().to_owned()),
    }
}

fn tries(urls: &[&str]) -> Lookup {
    Lookup::Tries(urls.iter().map(|u| (*u).to_owned()).collect())
}

fn fails(found: &Lookup) -> bool {
    matches!(found, Lookup::Fails(_))
}

// Maven.

fn repo(id: &str, url: &str) -> String {
    format!("<repository><id>{id}</id><url>{url}</url></repository>")
}

fn plugin_repo(id: &str, url: &str) -> String {
    format!("<pluginRepository><id>{id}</id><url>{url}</url></pluginRepository>")
}

fn profile(id: &str, activation: &str, repos: &str) -> String {
    format!("<profile><id>{id}</id>{activation}<repositories>{repos}</repositories></profile>")
}

const BY_DEFAULT: &str = "<activation><activeByDefault>true</activeByDefault></activation>";

fn pom(artifact: &str, extra: &str) -> String {
    format!(
        "<project><modelVersion>4.0.0</modelVersion><groupId>x</groupId><artifactId>{artifact}</artifactId><version>1</version>{extra}<dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>"
    )
}

fn maven(entries: &[(&str, &str)], file: &str) -> Lookup {
    lookup(Manager::Maven, entries, file, "com.acme:lib")
}

/// A module's own repositories come after its active profiles', the last
/// active profile first, and the super POM's Central comes last; a profile
/// only `-P` activates adds nothing until `.mvn/maven.config` names it,
/// and then the profiles active by default yield. `${…}` comes from the
/// module's properties. Checked against `mvn -X validate` (Maven 3.9.16).
#[test]
fn maven_tries_profiles_then_the_module_then_central() {
    let a = "https://a.acme.dev/m2";
    let b = "https://b.acme.dev/m2";
    let c = "https://c.acme.dev/m2";
    let d = "https://d.acme.dev/m2";
    let e = "https://e.acme.dev/m2";
    let profiles = format!(
        "<profiles>{}{}{}{}</profiles>",
        profile("p1", BY_DEFAULT, &repo("c", c)),
        profile("p2", "", &repo("d", d)),
        profile("p3", "", &repo("e", e)),
        profile("q", BY_DEFAULT, &repo("q", "https://q.acme.dev/m2")),
    );
    let project = pom(
        "app",
        &format!(
            "<properties><host>b.acme.dev</host></properties><repositories>{}{}</repositories>{profiles}",
            repo("a", a),
            repo("b", "https://${host}/m2"),
        ),
    );
    assert_eq!(
        maven(&[("pom.xml", &project)], "pom.xml"),
        tries(&["https://q.acme.dev/m2", c, a, b, CENTRAL])
    );
    assert_eq!(
        maven(
            &[("pom.xml", &project), (".mvn/maven.config", "-P p2,p3\n")],
            "pom.xml"
        ),
        tries(&[e, d, a, b, CENTRAL])
    );
    // A profile `-P !id` turns off stays off.
    assert_eq!(
        maven(
            &[("pom.xml", &project), (".mvn/maven.config", "-P\n!q\n")],
            "pom.xml"
        ),
        tries(&[c, a, b, CENTRAL])
    );
}

/// A child's repositories come before its parent's, a child repository with
/// a parent's id taking its place; a dependency the parent declares is
/// inherited, so its lookup fails when the child would resolve it from
/// other repositories. A parent outside the repository adds nothing.
#[test]
fn maven_children_try_their_own_repositories_before_their_parents() {
    let parent = format!(
        "<project><modelVersion>4.0.0</modelVersion><groupId>x</groupId><artifactId>parent</artifactId><version>1</version><packaging>pom</packaging><modules><module>child</module></modules><repositories>{}{}</repositories><profiles>{}</profiles><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
        repo("pa", "https://pa.acme.dev/m2"),
        repo("shared", "https://parent-shared.acme.dev/m2"),
        profile(
            "pp",
            BY_DEFAULT,
            &repo("pprof", "https://pprof.acme.dev/m2")
        ),
    );
    let child = format!(
        "<project><modelVersion>4.0.0</modelVersion><parent><groupId>x</groupId><artifactId>parent</artifactId><version>1</version></parent><artifactId>child</artifactId><repositories>{}{}</repositories><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
        repo("ca", "https://ca.acme.dev/m2"),
        repo("shared", "https://child-shared.acme.dev/m2"),
    );
    let build = [
        ("pom.xml", parent.as_str()),
        ("child/pom.xml", child.as_str()),
    ];
    assert_eq!(
        maven(&build, "child/pom.xml"),
        tries(&[
            "https://ca.acme.dev/m2",
            "https://child-shared.acme.dev/m2",
            "https://pprof.acme.dev/m2",
            "https://pa.acme.dev/m2",
            CENTRAL
        ])
    );
    assert!(fails(&maven(&build, "pom.xml")));
    // A parent of another group is fetched from the child's repositories,
    // not read from the folder; until it is, the child's lookups fail.
    let elsewhere = child.replace(
        "<groupId>x</groupId><artifactId>parent",
        "<groupId>y</groupId><artifactId>parent",
    );
    let build = [
        ("pom.xml", parent.as_str()),
        ("child/pom.xml", elsewhere.as_str()),
    ];
    assert!(fails(&maven(&build, "child/pom.xml")));
    assert_eq!(
        scanner(Manager::Maven).maven_parents(&files(&build), &RemotePoms::new()),
        vec![ParentPom {
            group: "y".into(),
            artifact: "parent".into(),
            version: "1".into(),
            repositories: vec![
                "https://ca.acme.dev/m2".into(),
                "https://child-shared.acme.dev/m2".into(),
                CENTRAL.into()
            ],
        }]
    );
}

/// The settings `.mvn/maven.config` names apply: their active profiles'
/// repositories come first, in reverse order, those active by default
/// included; a profile `<activeProfiles>` names still adds its
/// repositories after Central when `-P` turns it off. A repository with
/// releases disabled serves no release.
#[test]
fn maven_reads_the_settings_maven_config_names() {
    let settings = format!(
        "<settings><profiles>{}{}{}</profiles><activeProfiles><activeProfile>s3</activeProfile><activeProfile>s1</activeProfile></activeProfiles></settings>",
        profile("s1", "", &repo("s1", "https://s1.acme.dev/m2")),
        profile("s2", BY_DEFAULT, &repo("s2", "https://s2.acme.dev/m2")),
        profile("s3", "", &repo("s3", "https://s3.acme.dev/m2")),
    );
    let project = pom(
        "app",
        &format!(
            "<repositories>{}<repository><id>snap</id><url>https://snap.acme.dev/m2</url><releases><enabled>false</enabled></releases></repository></repositories>",
            repo("own", "https://own.acme.dev/m2"),
        ),
    );
    let build = |config: &str| {
        maven(
            &[
                ("pom.xml", project.as_str()),
                (".mvn/settings.xml", settings.as_str()),
                (".mvn/maven.config", config),
            ],
            "pom.xml",
        )
    };
    assert_eq!(
        build("-s\n.mvn/settings.xml\n"),
        tries(&[
            "https://s3.acme.dev/m2",
            "https://s2.acme.dev/m2",
            "https://s1.acme.dev/m2",
            "https://own.acme.dev/m2",
            CENTRAL
        ])
    );
    assert_eq!(
        build("-s\n.mvn/settings.xml\n-P\n!s3\n"),
        tries(&[
            "https://s2.acme.dev/m2",
            "https://s1.acme.dev/m2",
            "https://own.acme.dev/m2",
            CENTRAL,
            "https://s3.acme.dev/m2"
        ])
    );
}

/// A mirror stands in for the repositories it matches: an exact id before
/// any pattern, `external:*` leaving local hosts alone, `!id` excluding
/// one, and repositories one mirror takes becoming one entry where the
/// first stood. A mirror of everything sends every lookup there, Central's
/// included. Checked against `mvn -X validate` (Maven 3.9.16).
#[test]
fn maven_mirrors_stand_in_for_what_they_match() {
    let project = pom(
        "app",
        &format!(
            "<repositories>{}{}{}{}</repositories>",
            repo("a", "https://a.acme.dev/m2"),
            repo("b", "https://b.acme.dev/m2"),
            repo("c", "https://c.acme.dev/m2"),
            repo("loc", "https://localhost:9/m2"),
        ),
    );
    let mirrors = |mirrors: &str| format!("<settings><mirrors>{mirrors}</mirrors></settings>");
    let mirror = |id: &str, of: &str| {
        format!(
            "<mirror><id>{id}</id><mirrorOf>{of}</mirrorOf><url>https://{id}.acme.dev/m2</url></mirror>"
        )
    };
    let with = |settings: &str| {
        maven(
            &[
                ("pom.xml", project.as_str()),
                ("ci/settings.xml", settings),
                (".mvn/maven.config", "--settings=ci/settings.xml"),
            ],
            "pom.xml",
        )
    };
    let patterns = mirrors(&format!(
        "{}{}",
        mirror("all", "external:*,!c"),
        mirror("mb", "b")
    ));
    assert_eq!(
        with(&patterns),
        tries(&[
            "https://all.acme.dev/m2",
            "https://mb.acme.dev/m2",
            "https://c.acme.dev/m2",
            "https://localhost:9/m2"
        ])
    );
    let everything = mirrors(&format!("{}{}", mirror("ab", "b,a"), mirror("star", "*")));
    assert_eq!(
        with(&everything),
        tries(&["https://ab.acme.dev/m2", "https://star.acme.dev/m2"])
    );
    // A mirror of everything to Central leaves only public lookups.
    let central = "<settings><mirrors><mirror><id>c</id><mirrorOf>*</mirrorOf><url>https://repo1.maven.org/maven2</url></mirror></mirrors></settings>";
    assert_eq!(with(central), Lookup::Public);
}

/// Plugins and build extensions resolve from the plugin repositories, the
/// parent from the module's own repositories without its parent's.
#[test]
fn maven_plugins_resolve_from_plugin_repositories() {
    let project = format!(
        "<project><modelVersion>4.0.0</modelVersion><groupId>x</groupId><artifactId>app</artifactId><version>1</version><repositories>{}</repositories><pluginRepositories>{}</pluginRepositories><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies><build><plugins><plugin><groupId>com.acme</groupId><artifactId>tool</artifactId><version>2.0.0</version></plugin><plugin><artifactId>maven-jar-plugin</artifactId><version>3.0.0</version></plugin></plugins></build></project>",
        repo("deps", "https://deps.acme.dev/m2"),
        plugin_repo("plugins", "https://plugins.acme.dev/m2"),
    );
    let files = [("pom.xml", project.as_str())];
    assert_eq!(
        lookup(Manager::Maven, &files, "pom.xml", "com.acme:lib"),
        tries(&["https://deps.acme.dev/m2", CENTRAL])
    );
    assert_eq!(
        lookup(Manager::Maven, &files, "pom.xml", "com.acme:tool"),
        tries(&["https://plugins.acme.dev/m2", CENTRAL])
    );
    assert_eq!(
        lookup(
            Manager::Maven,
            &files,
            "pom.xml",
            "org.apache.maven.plugins:maven-jar-plugin"
        ),
        tries(&["https://plugins.acme.dev/m2", CENTRAL])
    );
}

/// Each module resolves from its own POM: another module's repository no
/// longer touches it.
#[test]
fn maven_modules_resolve_from_their_own_repositories() {
    let root = pom(
        "root",
        "<packaging>pom</packaging><modules><module>tools</module></modules>",
    );
    let tools = pom(
        "tools",
        &format!(
            "<repositories>{}</repositories>",
            repo("acme", "https://repo.acme.dev/m2")
        ),
    );
    let build = [
        ("pom.xml", root.as_str()),
        ("tools/pom.xml", tools.as_str()),
    ];
    assert_eq!(maven(&build, "pom.xml"), Lookup::Public);
    assert_eq!(
        maven(&build, "tools/pom.xml"),
        tries(&["https://repo.acme.dev/m2", CENTRAL])
    );
}

/// A repository the Count cannot request stays in its place: a lookup
/// that reaches it fails. Credentials in its URL never reach the record.
#[test]
fn maven_keeps_repositories_it_cannot_request_in_their_place() {
    let secret = pom(
        "app",
        &format!(
            "<repositories>{}</repositories>",
            repo("acme", "https://bot:s3cr3t@repo.acme.dev/maven") // betterleaks:allow
        ),
    );
    let Lookup::Tries(urls) = maven(&[("pom.xml", &secret)], "pom.xml") else {
        panic!("a list");
    };
    assert!(urls[0].contains("(credentials removed)"), "{urls:?}");
    assert!(urls.iter().all(|u| !u.contains("s3cr3t")), "{urls:?}");
    assert_eq!(urls[1], CENTRAL);
    let env = pom(
        "app",
        &format!(
            "<repositories>{}</repositories>",
            repo("acme", "${env.REPO_URL}")
        ),
    );
    assert_eq!(
        maven(&[("pom.xml", &env)], "pom.xml"),
        tries(&["${env.REPO_URL}", CENTRAL])
    );
}

/// What the Count cannot read fails every lookup it could reach: a profile
/// whose activation it does not evaluate, settings no configuration names,
/// files it does not read.
#[test]
fn maven_refuses_what_it_cannot_read() {
    let plain = pom("app", "");
    let conditional = pom(
        "app",
        &format!(
            "<profiles>{}</profiles>",
            profile(
                "jdk",
                "<activation><jdk>[17,)</jdk></activation>",
                &repo("acme", "https://repo.acme.dev/m2")
            )
        ),
    );
    let mirror = "<settings><mirrors><mirror><id>acme</id><mirrorOf>*</mirrorOf><url>https://repo.acme.dev/maven</url></mirror></mirrors></settings>";
    let modules = pom("app", "<modules><module>missing</module></modules>");
    for files in [
        vec![("pom.xml", conditional.as_str())],
        vec![
            ("pom.xml", plain.as_str()),
            ("ci/maven-settings.xml", mirror),
        ],
        vec![
            ("pom.xml", plain.as_str()),
            (".mvn/maven.config", "-s ci/elsewhere.xml"),
        ],
        vec![("pom.xml", plain.as_str()), ("lib/pom.xml", UNREAD)],
        vec![("pom.xml", modules.as_str())],
    ] {
        let found = maven(&files, "pom.xml");
        assert!(fails(&found), "{files:?}: {found:?}");
    }
}

/// Public repositories only, wherever declared, keep the public lookups.
#[test]
fn maven_public_repositories_keep_public_lookups() {
    for extra in [
        format!("<repositories>{}</repositories>", repo("central", "https://repo1.maven.org/maven2/")),
        "<distributionManagement><repository><id>acme</id><url>https://repo.acme.dev/releases</url></repository></distributionManagement>".to_owned(),
        // A profile only `-P` activates adds nothing to the default build.
        format!("<profiles>{}</profiles>", profile("ci", "", &repo("acme", "https://repo.acme.dev/m2"))),
    ] {
        let project = pom("app", &extra);
        assert_eq!(maven(&[("pom.xml", &project)], "pom.xml"), Lookup::Public, "{extra}");
    }
}

// Gradle.

fn gradle(entries: &[(&str, &str)], file: &str, name: &str) -> Lookup {
    lookup(Manager::Gradle, entries, file, name)
}

const LIB: &str = "dependencies {\n    implementation 'com.acme:lib:1.0.0'\n}\n";

/// The root script's repositories and `allprojects` in its order, then for
/// the other projects `allprojects` and `subprojects`, then their own; the
/// settings' repositories go unused while a project declares any. Checked
/// against Gradle 9.9.3.
#[test]
fn gradle_tries_root_then_project_repositories_in_order() {
    let maven = |path: &str| format!("maven {{ url 'https://repo.acme.dev/{path}' }}");
    let settings = format!(
        "include 'sub', 'bare'\ndependencyResolutionManagement {{ repositories {{ {} }} }}\n",
        maven("settings")
    );
    let root = format!(
        "repositories {{ {} }}\nallprojects {{ repositories {{ {} }} }}\nsubprojects {{ repositories {{ {} }} }}\n{LIB}",
        maven("root-own"),
        maven("all"),
        maven("subs")
    );
    let sub = format!("repositories {{ {} }}\n{LIB}", maven("sub-own"));
    let build = [
        ("settings.gradle", settings.as_str()),
        ("build.gradle", root.as_str()),
        ("sub/build.gradle", sub.as_str()),
        ("bare/build.gradle", LIB),
    ];
    let url = |path: &str| format!("https://repo.acme.dev/{path}");
    assert_eq!(
        gradle(&build, "build.gradle", "com.acme:lib"),
        Lookup::Tries(vec![url("root-own"), url("all")])
    );
    assert_eq!(
        gradle(&build, "sub/build.gradle", "com.acme:lib"),
        Lookup::Tries(vec![url("all"), url("subs"), url("sub-own")])
    );
    assert_eq!(
        gradle(&build, "bare/build.gradle", "com.acme:lib"),
        Lookup::Tries(vec![url("all"), url("subs")])
    );
}

/// A project without repositories resolves from the settings'; under
/// `PREFER_SETTINGS` every project does.
#[test]
fn gradle_settings_repositories_serve_projects_without_their_own() {
    let settings = |mode: &str| {
        format!(
            "include(\"a\", \"b\")\ndependencyResolutionManagement {{\n    {mode}\n    repositories {{\n        maven(\"https://one.acme.dev\")\n        mavenCentral()\n    }}\n}}\n"
        )
    };
    let own = "repositories { maven { url = uri(\"https://own.acme.dev\") } }\ndependencies { implementation(\"com.acme:lib:1.0.0\") }\n";
    let bare = "dependencies { implementation(\"com.acme:lib:1.0.0\") }\n";
    let default = settings("");
    let build = [
        ("settings.gradle.kts", default.as_str()),
        ("a/build.gradle.kts", own),
        ("b/build.gradle.kts", bare),
    ];
    assert_eq!(
        gradle(&build, "a/build.gradle.kts", "com.acme:lib"),
        tries(&["https://own.acme.dev"])
    );
    assert_eq!(
        gradle(&build, "b/build.gradle.kts", "com.acme:lib"),
        tries(&["https://one.acme.dev", CENTRAL])
    );
    let preferred = settings("repositoriesMode.set(RepositoriesMode.PREFER_SETTINGS)");
    let build = [
        ("settings.gradle.kts", preferred.as_str()),
        ("a/build.gradle.kts", own),
        ("b/build.gradle.kts", bare),
    ];
    assert_eq!(
        gradle(&build, "a/build.gradle.kts", "com.acme:lib"),
        tries(&["https://one.acme.dev", CENTRAL])
    );
}

/// Content filters decide which repositories a module reaches:
/// includes, excludes, groups with their subgroups, regular expressions,
/// `snapshotsOnly()` and `exclusiveContent`; `mavenLocal()` serves
/// nothing. Checked against Gradle 9.9.3.
#[test]
fn gradle_content_filters_decide_which_repositories_a_module_reaches() {
    let build = r#"repositories {
    mavenLocal()
    maven { url 'https://acme-only.acme.dev'; content { includeGroup 'com.acme' } }
    maven { url 'https://no-example.acme.dev'; content { excludeGroup 'org.example' } }
    maven { url 'https://subgroups.acme.dev'; content { includeGroupAndSubgroups 'org' } }
    maven { url 'https://regex.acme.dev'; content { includeGroupByRegex 'org\\.ex.*' } }
    maven { url 'https://snapshots.acme.dev'; mavenContent { snapshotsOnly() } }
    maven { url 'https://plain.acme.dev' }
    exclusiveContent {
        forRepository { maven { url 'https://other.acme.dev' } }
        filter { includeGroup 'com.other' }
    }
}
dependencies {
    implementation 'org.example:missing:1.0'
    implementation 'com.acme:lib:1.0.0'
    implementation 'com.other:thing:2.0'
}
"#;
    let files = [("build.gradle", build)];
    assert_eq!(
        gradle(&files, "build.gradle", "org.example:missing"),
        tries(&[
            "https://subgroups.acme.dev",
            "https://regex.acme.dev",
            "https://plain.acme.dev"
        ])
    );
    assert_eq!(
        gradle(&files, "build.gradle", "com.acme:lib"),
        tries(&[
            "https://acme-only.acme.dev",
            "https://no-example.acme.dev",
            "https://plain.acme.dev"
        ])
    );
    assert_eq!(
        gradle(&files, "build.gradle", "com.other:thing"),
        tries(&["https://other.acme.dev"])
    );
}

/// Spring Boot's Shibboleth repository serves only the groups it names:
/// everything else stays public.
#[test]
fn gradle_a_filtered_repository_reaches_only_its_groups() {
    let build = r#"plugins { id 'java' }
repositories {
    mavenCentral()
    maven {
        url = "https://build.shibboleth.net/maven/releases/"
        content {
            includeGroup "org.opensaml"
            includeGroup "net.shibboleth"
        }
    }
}
dependencies {
    implementation "org.springframework:spring-core:6.1.0"
    implementation "org.opensaml:opensaml-core:4.3.0"
}
"#;
    let files = [("build.gradle", build)];
    assert_eq!(
        gradle(&files, "build.gradle", "org.springframework:spring-core"),
        Lookup::Public
    );
    assert_eq!(
        gradle(&files, "build.gradle", "org.opensaml:opensaml-core"),
        tries(&[CENTRAL, "https://build.shibboleth.net/maven/releases"])
    );
}

/// Plugins resolve from `pluginManagement`'s repositories, and the
/// buildscript classpath from the script's own `buildscript` block.
#[test]
fn gradle_plugins_and_the_buildscript_have_their_own_repositories() {
    let settings = "pluginManagement {\n    repositories {\n        maven(\"https://plugins.acme.dev\")\n        gradlePluginPortal()\n    }\n}\n";
    let build = "buildscript {\n    repositories { maven { url = uri(\"https://classpath.acme.dev\") } }\n    dependencies { classpath(\"com.acme:gradle-tool:1.0.0\") }\n}\nplugins { id(\"com.acme.plugin\") version \"2.0.0\" }\nrepositories { mavenCentral() }\ndependencies { implementation(\"com.acme:lib:1.0.0\") }\n";
    let files = [
        ("settings.gradle.kts", settings),
        ("build.gradle.kts", build),
    ];
    assert_eq!(
        gradle(
            &files,
            "build.gradle.kts",
            "com.acme.plugin:com.acme.plugin.gradle.plugin"
        ),
        tries(&["https://plugins.acme.dev", PORTAL])
    );
    assert_eq!(
        gradle(&files, "build.gradle.kts", "com.acme:gradle-tool"),
        tries(&["https://classpath.acme.dev"])
    );
    assert_eq!(
        gradle(&files, "build.gradle.kts", "com.acme:lib"),
        Lookup::Public
    );
}

/// A catalog entry any project may use takes the repositories every
/// project agrees on, and fails when they differ.
#[test]
fn gradle_catalog_entries_need_every_project_to_agree() {
    let catalog = "[libraries]\nlib = \"com.acme:lib:1.0.0\"\n";
    let settings = "include(\"a\", \"b\")\ndependencyResolutionManagement { repositories { maven(\"https://repo.acme.dev\") } }\n";
    let agreed = [
        ("settings.gradle.kts", settings),
        ("gradle/libs.versions.toml", catalog),
        ("a/build.gradle.kts", "plugins { java }\n"),
        ("b/build.gradle.kts", "plugins { java }\n"),
    ];
    assert_eq!(
        gradle(&agreed, "gradle/libs.versions.toml", "com.acme:lib"),
        tries(&["https://repo.acme.dev"])
    );
    let differ = [
        ("settings.gradle.kts", settings),
        ("gradle/libs.versions.toml", catalog),
        ("a/build.gradle.kts", "plugins { java }\n"),
        ("b/build.gradle.kts", "repositories { mavenCentral() }\n"),
    ];
    assert!(fails(&gradle(
        &differ,
        "gradle/libs.versions.toml",
        "com.acme:lib"
    )));
}

/// A URL the Count cannot resolve stays in its place, so only the modules
/// that reach it fail.
#[test]
fn gradle_a_repository_it_cannot_request_fails_only_what_reaches_it() {
    let build = "val repoUrl: String by project\nrepositories {\n    mavenCentral()\n    maven {\n        url = uri(repoUrl)\n        content { includeGroup(\"com.acme\") }\n    }\n}\ndependencies {\n    implementation(\"com.acme:lib:1.0.0\")\n    implementation(\"org.example:other:1.0.0\")\n}\n";
    let files = [("build.gradle.kts", build)];
    assert_eq!(
        gradle(&files, "build.gradle.kts", "org.example:other"),
        Lookup::Public
    );
    let Lookup::Tries(urls) = gradle(&files, "build.gradle.kts", "com.acme:lib") else {
        panic!("a list");
    };
    assert_eq!(urls[0], CENTRAL);
    assert!(!urls[1].starts_with("https://"), "{urls:?}");
}

/// Build logic that adds repositories where the Count does not follow
/// fails every lookup of the build: a convention plugin, a handler call,
/// a deferred block, a quoted or computed call.
#[test]
fn gradle_refuses_repositories_it_does_not_follow() {
    let build = "repositories {\n    mavenCentral()\n    maven { url = uri(\"https://repo.acme.dev\") }\n}\ndependencies { implementation(\"com.acme:lib:1.0.0\") }\n";
    for extra in [
        (
            "buildSrc/src/main/kotlin/conventions.gradle.kts",
            "repositories { maven(\"https://other.acme.dev\") }\n",
        ),
        (
            "buildSrc/src/main/kotlin/Conventions.kt",
            "fun configure(p: Project) { p.repositories.mavenLocal() }\n",
        ),
        (
            "other.gradle.kts",
            "afterEvaluate { repositories { mavenCentral() } }\n",
        ),
        (
            "lib/build.gradle.kts",
            "repositories.add(repositories.mavenCentral())\n",
        ),
        (
            "lib/build.gradle.kts",
            "val repos = listOf(\"a\")\nrepositories { repos.forEach { maven(it) } }\n",
        ),
        (
            "lib/build.gradle",
            "def x = \"${repositories.maven { url 'x' }}\"\n",
        ),
        ("lib/build.gradle", UNREAD),
    ] {
        let files = [("build.gradle.kts", build), extra];
        let found = gradle(&files, "build.gradle.kts", "com.acme:lib");
        assert!(fails(&found), "{extra:?}: {found:?}");
    }
}

/// Builds with public repositories only keep the public lookups, a local
/// Maven repository included.
#[test]
fn gradle_public_repositories_keep_public_lookups() {
    let build = "repositories {\n    mavenLocal()\n    mavenCentral()\n    google { content { includeGroupByRegex(\"androidx.*\") } }\n}\ndependencies { implementation(\"com.acme:lib:1.0.0\") }\n";
    assert_eq!(
        gradle(
            &[("build.gradle.kts", build)],
            "build.gradle.kts",
            "com.acme:lib"
        ),
        Lookup::Public
    );
}

/// The settings' `<activeProfiles>` activate the POM's profiles of those
/// ids too, and the POM's profiles active by default then yield. Checked
/// against `mvn -X validate` (Maven 3.9.16).
#[test]
fn maven_settings_active_profiles_activate_pom_profiles() {
    let project = pom(
        "app",
        &format!(
            "<profiles>{}{}</profiles>",
            profile(
                "internal",
                "",
                &repo("internal", "https://internal.acme.dev/m2")
            ),
            profile(
                "dflt",
                BY_DEFAULT,
                &repo("dflt", "https://dflt.acme.dev/m2")
            ),
        ),
    );
    let settings = "<settings><activeProfiles><activeProfile>internal</activeProfile></activeProfiles></settings>";
    let build = [
        ("pom.xml", project.as_str()),
        (".mvn/settings.xml", settings),
        (".mvn/maven.config", "-s\n.mvn/settings.xml\n"),
    ];
    assert_eq!(
        maven(&build, "pom.xml"),
        tries(&["https://internal.acme.dev/m2", CENTRAL])
    );
}

/// A POM's `<parent>` is resolved for each module below it as well, from
/// the module's repositories and those of the POMs up to it: its lookup
/// fails when they differ. Checked against `mvn -X validate` (Maven
/// 3.9.16): from the module, Maven asks the module's repository first.
#[test]
fn maven_a_parent_resolves_through_every_module_below_it() {
    let root = |modules: &str| {
        format!(
            "<project><modelVersion>4.0.0</modelVersion><parent><groupId>com.acme</groupId><artifactId>corp-parent</artifactId><version>1</version><relativePath/></parent><groupId>x</groupId><artifactId>root</artifactId><version>1</version><packaging>pom</packaging><modules>{modules}</modules><repositories>{}</repositories></project>",
            repo("xrepo", "https://x.acme.dev/m2")
        )
    };
    let module = |repos: &str| {
        format!(
            "<project><modelVersion>4.0.0</modelVersion><parent><groupId>x</groupId><artifactId>root</artifactId><version>1</version></parent><artifactId>m</artifactId><repositories>{repos}</repositories></project>"
        )
    };
    let parent = |entries: &[(&str, &str)]| {
        lookup(Manager::Maven, entries, "pom.xml", "com.acme:corp-parent")
    };
    let root = root("<module>m</module>");
    let quiet = module("");
    assert_eq!(
        parent(&[("pom.xml", &root), ("m/pom.xml", &quiet)]),
        tries(&["https://x.acme.dev/m2", CENTRAL])
    );
    let own = module(&repo("mrepo", "https://m.acme.dev/m2"));
    assert!(fails(&parent(&[("pom.xml", &root), ("m/pom.xml", &own)])));
}

/// Maven reads `.mvn/maven.config` from one folder only: the nearest one
/// holding `.mvn` at or above the top of the multi-module project, where
/// it runs. A module's own `.mvn/maven.config` does nothing; a separate
/// project's applies to it. Checked against `mvn -X validate` (Maven
/// 3.9.16).
#[test]
fn maven_reads_maven_config_from_the_multi_module_root_only() {
    let profiles = format!(
        "<profiles>{}{}</profiles>",
        profile("foo", "", &repo("foo", "https://foo.acme.dev/m2")),
        profile("bar", "", &repo("bar", "https://bar.acme.dev/m2")),
    );
    let root = pom(
        "root",
        "<packaging>pom</packaging><modules><module>sub</module></modules>",
    );
    let sub = pom("sub", &profiles);
    let tools = pom("tools", &profiles);
    let build = [
        ("pom.xml", root.as_str()),
        (".mvn/maven.config", "-Pbar\n"),
        ("sub/pom.xml", sub.as_str()),
        ("sub/.mvn/maven.config", "-Pfoo\n"),
        ("tools/pom.xml", tools.as_str()),
        ("tools/.mvn/maven.config", "-Pfoo\n"),
    ];
    assert_eq!(
        maven(&build, "sub/pom.xml"),
        tries(&["https://bar.acme.dev/m2", CENTRAL])
    );
    assert_eq!(
        maven(&build, "tools/pom.xml"),
        tries(&["https://foo.acme.dev/m2", CENTRAL])
    );
}

/// `external:*` leaves exactly `localhost` and `127.0.0.1` alone, read
/// past any user in the URL, as Maven Resolver 1.9 does; `external:http:*`
/// takes the WebDAV forms of plain HTTP too.
#[test]
fn maven_external_mirrors_match_local_hosts_as_maven_does() {
    let mirror = |of: &str| {
        format!(
            "<settings><mirrors><mirror><id>m</id><mirrorOf>{of}</mirrorOf><url>https://mirror.acme.dev/m2</url></mirror></mirrors></settings>"
        )
    };
    let build = |of: &str, url: &str| {
        let project = pom(
            "app",
            &format!("<repositories>{}</repositories>", repo("r", url)),
        );
        let settings = mirror(of);
        maven(
            &[
                ("pom.xml", project.as_str()),
                (".mvn/settings.xml", settings.as_str()),
                (".mvn/maven.config", "-s\n.mvn/settings.xml\n"),
            ],
            "pom.xml",
        )
    };
    let mirrored = tries(&["https://mirror.acme.dev/m2"]);
    // Other loopback addresses and other spellings are external.
    assert_eq!(build("external:*", "https://127.0.0.2/m2"), mirrored);
    assert_eq!(build("external:*", "https://LOCALHOST/m2"), mirrored);
    // A user in the URL does not hide a local host.
    let local = build("external:*,!central", "https://ci@localhost/m2");
    assert_ne!(local, tries(&["https://mirror.acme.dev/m2", CENTRAL]));
    assert!(
        matches!(&local, Lookup::Tries(urls) if !urls[0].contains("mirror")),
        "{local:?}"
    );
    assert_eq!(
        build("external:http:*", "dav+http://dav.acme.dev/m2"),
        tries(&["https://mirror.acme.dev/m2", CENTRAL])
    );
}

/// Every project above another adds its `allprojects` and `subprojects`
/// repositories to it when Gradle evaluates it, the root first, each in
/// its script's order; a project's own `allprojects` repositories fall in
/// with its own. A sibling's add nothing. Checked against Gradle 9.9.3.
#[test]
fn gradle_every_project_above_adds_its_allprojects_and_subprojects() {
    let maven = |name: &str| format!("maven {{ url 'https://{name}.acme.dev/m2' }}");
    let root = format!(
        "subprojects {{ repositories {{ {} }} }}\nallprojects {{ repositories {{ {} }} }}\nrepositories {{ {} }}\n",
        maven("root-sub"),
        maven("root-all"),
        maven("root-own")
    );
    let a = format!(
        "repositories {{ {} }}\nsubprojects {{ repositories {{ {} }} }}\nallprojects {{ repositories {{ {} }} }}\nrepositories {{ {} }}\n{LIB}",
        maven("a-own1"),
        maven("a-sub"),
        maven("a-all"),
        maven("a-own2")
    );
    let b = format!("repositories {{ {} }}\n{LIB}", maven("b-own"));
    let c = format!("repositories {{ {} }}\n{LIB}", maven("c-own"));
    let build = [
        ("settings.gradle", "include 'a', 'a:b', 'c'\n"),
        ("build.gradle", root.as_str()),
        ("a/build.gradle", a.as_str()),
        ("a/b/build.gradle", b.as_str()),
        ("c/build.gradle", c.as_str()),
    ];
    let url = |name: &str| format!("https://{name}.acme.dev/m2");
    assert_eq!(
        gradle(&build, "a/b/build.gradle", "com.acme:lib"),
        Lookup::Tries(
            ["root-sub", "root-all", "a-sub", "a-all", "b-own"]
                .map(url)
                .to_vec()
        )
    );
    assert_eq!(
        gradle(&build, "a/build.gradle", "com.acme:lib"),
        Lookup::Tries(
            ["root-sub", "root-all", "a-own1", "a-all", "a-own2"]
                .map(url)
                .to_vec()
        )
    );
    assert_eq!(
        gradle(&build, "c/build.gradle", "com.acme:lib"),
        Lookup::Tries(["root-sub", "root-all", "c-own"].map(url).to_vec())
    );
}

/// A repository type the Count does not model, such as a plugin's, fails
/// the build's lookups rather than leave them public.
#[test]
fn gradle_a_repository_type_it_does_not_model_fails_closed() {
    for script in [
        "repositories {\n    mavenCentral()\n    s3 { url = uri(\"s3://bucket/m2\") }\n}\n",
        "repositories.s3 { url = uri(\"s3://bucket/m2\") }\nrepositories { mavenCentral() }\n",
        "repositories { mavenCentral(); awsCodeArtifact(\"corp\") }\n",
    ] {
        let build = format!("{script}dependencies {{ implementation(\"com.acme:lib:1.0.0\") }}\n");
        let found = gradle(
            &[("build.gradle.kts", &build)],
            "build.gradle.kts",
            "com.acme:lib",
        );
        assert!(fails(&found), "{script}: {found:?}");
    }
}

/// Public repositories in an order or with filters that answer otherwise
/// than the default lookup keep their list: a build that serves Guava from
/// Google's repository alone looks it up there.
#[test]
fn gradle_public_repositories_that_differ_from_the_default_keep_their_list() {
    let build = "repositories {\n    google { content { includeGroup(\"com.google.guava\") } }\n    mavenCentral { content { excludeGroup(\"com.google.guava\") } }\n}\ndependencies {\n    implementation(\"com.google.guava:guava:33.0.0-jre\")\n    implementation(\"com.acme:lib:1.0.0\")\n}\n";
    let files = [("build.gradle.kts", build)];
    assert_eq!(
        gradle(&files, "build.gradle.kts", "com.google.guava:guava"),
        tries(&["https://dl.google.com/dl/android/maven2"])
    );
    assert_eq!(
        gradle(&files, "build.gradle.kts", "com.acme:lib"),
        Lookup::Public
    );
}

/// A script applied from inside a string template fails the build's
/// lookups: the Count does not read the template's code for repositories.
#[test]
fn gradle_a_script_applied_inside_a_template_fails_closed() {
    let build = format!(
        "repositories {{ mavenCentral() }}\ndef x = \"${{apply from: 'repos.gradle'}}\"\n{LIB}"
    );
    let files = [
        ("build.gradle", build.as_str()),
        (
            "repos.gradle",
            "repositories { maven { url 'https://private.acme.dev/m2' } }\n",
        ),
    ];
    let found = gradle(&files, "build.gradle", "com.acme:lib");
    assert!(fails(&found), "{found:?}");
}

/// A parent outside the repository is fetched from the repositories of
/// the POMs read so far, then Central, and joins the chain as a local one
/// does: its repositories, with its active-by-default profiles' in front,
/// follow the child's, its properties yield to the child's, and its own
/// parent is fetched in turn. A repository with releases disabled serves
/// nothing.
#[test]
fn maven_fetches_parents_outside_the_repository() {
    let child = format!(
        "<project><modelVersion>4.0.0</modelVersion><parent><groupId>com.acme</groupId><artifactId>corp-parent</artifactId><version>3</version><relativePath/></parent><artifactId>app</artifactId><properties><corp.host>corp.acme.dev</corp.host></properties><repositories>{}</repositories><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
        repo("own", "https://own.acme.dev/m2")
    );
    let corp = format!(
        "<project><modelVersion>4.0.0</modelVersion><parent><groupId>org.acme</groupId><artifactId>root</artifactId><version>7</version></parent><groupId>com.acme</groupId><artifactId>corp-parent</artifactId><version>3</version><properties><corp.host>wrong.acme.dev</corp.host></properties><repositories>{}</repositories><profiles>{}</profiles></project>",
        repo("corp", "https://${corp.host}/m2"),
        profile(
            "dflt",
            BY_DEFAULT,
            &repo("dflt", "https://dflt.acme.dev/m2")
        ),
    );
    let root = "<project><modelVersion>4.0.0</modelVersion><groupId>org.acme</groupId><artifactId>root</artifactId><version>7</version><repositories><repository><id>snapshots</id><url>https://snapshots.acme.dev/m2</url><releases><enabled>false</enabled></releases></repository><repository><id>releases</id><url>https://releases.acme.dev/m2</url></repository></repositories></project>";
    let build = [("pom.xml", child.as_str())];
    let scanner = scanner(Manager::Maven);
    let mut fetched = RemotePoms::new();
    let first = scanner.maven_parents(&files(&build), &fetched);
    assert_eq!(
        first,
        vec![ParentPom {
            group: "com.acme".into(),
            artifact: "corp-parent".into(),
            version: "3".into(),
            repositories: vec!["https://own.acme.dev/m2".into(), CENTRAL.into()],
        }]
    );
    fetched.insert(first[0].clone(), Fetched::Pom(corp));
    let second = scanner.maven_parents(&files(&build), &fetched);
    assert_eq!(
        second,
        vec![ParentPom {
            group: "org.acme".into(),
            artifact: "root".into(),
            version: "7".into(),
            repositories: vec![
                "https://own.acme.dev/m2".into(),
                "https://dflt.acme.dev/m2".into(),
                "https://corp.acme.dev/m2".into(),
                CENTRAL.into()
            ],
        }]
    );
    fetched.insert(second[0].clone(), Fetched::Pom(root.into()));
    assert!(scanner.maven_parents(&files(&build), &fetched).is_empty());
    assert_eq!(
        lookup_with(Manager::Maven, &build, &fetched, "pom.xml", "com.acme:lib"),
        tries(&[
            "https://own.acme.dev/m2",
            "https://dflt.acme.dev/m2",
            "https://corp.acme.dev/m2",
            "https://releases.acme.dev/m2",
            CENTRAL
        ])
    );
    // The parent's own lookup needs nothing fetched.
    assert_eq!(
        lookup_with(
            Manager::Maven,
            &build,
            &RemotePoms::new(),
            "pom.xml",
            "com.acme:corp-parent"
        ),
        tries(&["https://own.acme.dev/m2", CENTRAL])
    );
}

/// A parent that no repository has, that could not be fetched, that was
/// not fetched or that is no fixed release fails the lookups that need it,
/// and only the build's.
#[test]
fn maven_a_parent_it_cannot_fetch_fails_the_lookups_that_need_it() {
    let child = |version: &str| {
        format!(
            "<project><modelVersion>4.0.0</modelVersion><parent><groupId>com.acme</groupId><artifactId>corp-parent</artifactId><version>{version}</version><relativePath/></parent><artifactId>app</artifactId><repositories>{}</repositories><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
            repo("own", "https://own.acme.dev/m2")
        )
    };
    let fixed = child("3");
    let build = [("pom.xml", fixed.as_str())];
    let wanted = ParentPom {
        group: "com.acme".into(),
        artifact: "corp-parent".into(),
        version: "3".into(),
        repositories: vec!["https://own.acme.dev/m2".into(), CENTRAL.into()],
    };
    for fetched in [
        RemotePoms::new(),
        RemotePoms::from([(wanted.clone(), Fetched::Missing)]),
        RemotePoms::from([(wanted.clone(), Fetched::Failed("503".into()))]),
        RemotePoms::from([(wanted.clone(), Fetched::Pom("not xml".into()))]),
    ] {
        let found = lookup_with(Manager::Maven, &build, &fetched, "pom.xml", "com.acme:lib");
        assert!(fails(&found), "{fetched:?}: {found:?}");
    }
    for version in ["${revision}", "3-SNAPSHOT", "[1,4)"] {
        let moving = child(version);
        let build = [("pom.xml", moving.as_str())];
        assert!(
            scanner(Manager::Maven)
                .maven_parents(&files(&build), &RemotePoms::new())
                .is_empty()
        );
        assert!(fails(&maven(&build, "pom.xml")), "{version}");
    }
}

fn parent_pom(group: &str, artifact: &str, version: &str, repositories: &[&str]) -> ParentPom {
    ParentPom {
        group: group.into(),
        artifact: artifact.into(),
        version: version.into(),
        repositories: repositories.iter().map(|r| (*r).to_owned()).collect(),
    }
}

/// A parent outside the repository is fetched in a build that declares no
/// repository too. One that declares none, as Spring Boot's, keeps the
/// public lookups; one that declares its own repository puts it before
/// Central, as Maven does. A parent that could not be fetched fails only
/// the lookups of the modules that need it.
#[test]
fn maven_fetches_the_parents_of_public_builds() {
    let module = "<project><modelVersion>4.0.0</modelVersion><parent><groupId>org.springframework.boot</groupId><artifactId>spring-boot-starter-parent</artifactId><version>3.4.0</version><relativePath/></parent><groupId>x</groupId><artifactId>app</artifactId><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>";
    let build = [("pom.xml", module)];
    let scanner = scanner(Manager::Maven);
    let starter = parent_pom(
        "org.springframework.boot",
        "spring-boot-starter-parent",
        "3.4.0",
        &[CENTRAL],
    );
    assert_eq!(
        scanner.maven_parents(&files(&build), &RemotePoms::new()),
        vec![starter.clone()]
    );
    let dependencies = parent_pom(
        "org.springframework.boot",
        "spring-boot-dependencies",
        "3.4.0",
        &[CENTRAL],
    );
    let mut fetched = RemotePoms::from([(
        starter.clone(),
        Fetched::Pom("<project><modelVersion>4.0.0</modelVersion><parent><groupId>org.springframework.boot</groupId><artifactId>spring-boot-dependencies</artifactId><version>3.4.0</version></parent><artifactId>spring-boot-starter-parent</artifactId><packaging>pom</packaging></project>".into()),
    )]);
    assert_eq!(
        scanner.maven_parents(&files(&build), &fetched),
        vec![dependencies.clone()]
    );
    // Until the whole chain is read, the Count cannot tell.
    let found = lookup_with(Manager::Maven, &build, &fetched, "pom.xml", "com.acme:lib");
    assert!(fails(&found), "{found:?}");
    fetched.insert(
        dependencies.clone(),
        Fetched::Pom("<project><modelVersion>4.0.0</modelVersion><groupId>org.springframework.boot</groupId><artifactId>spring-boot-dependencies</artifactId><version>3.4.0</version><packaging>pom</packaging><dependencyManagement><dependencies><dependency><groupId>org.slf4j</groupId><artifactId>slf4j-api</artifactId><version>2.0.16</version></dependency></dependencies></dependencyManagement></project>".into()),
    );
    assert!(scanner.maven_parents(&files(&build), &fetched).is_empty());
    assert_eq!(
        lookup_with(Manager::Maven, &build, &fetched, "pom.xml", "com.acme:lib"),
        Lookup::Public
    );

    // A parent's own repositories, private or Google's.
    let corp = "<project><modelVersion>4.0.0</modelVersion><parent><groupId>com.acme</groupId><artifactId>corp</artifactId><version>1</version><relativePath/></parent><artifactId>app</artifactId><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>";
    let build = [("pom.xml", corp)];
    let wanted = parent_pom("com.acme", "corp", "1", &[CENTRAL]);
    let declaring = |url: &str| {
        RemotePoms::from([(
            wanted.clone(),
            Fetched::Pom(format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>com.acme</groupId><artifactId>corp</artifactId><version>1</version><repositories>{}</repositories></project>",
                repo("corp", url)
            )),
        )])
    };
    assert_eq!(
        lookup_with(
            Manager::Maven,
            &build,
            &declaring("https://repo.acme.dev/m2"),
            "pom.xml",
            "com.acme:lib"
        ),
        tries(&["https://repo.acme.dev/m2", CENTRAL])
    );
    assert_eq!(
        lookup_with(
            Manager::Maven,
            &build,
            &declaring("https://maven.google.com"),
            "pom.xml",
            "com.acme:lib"
        ),
        Lookup::Public
    );

    // A module whose parents stay in the repository keeps the public
    // lookups when another module's parent could not be fetched.
    let root = pom(
        "root",
        "<packaging>pom</packaging><modules><module>app</module></modules>",
    );
    let build = [("pom.xml", root.as_str()), ("app/pom.xml", corp)];
    let failed = RemotePoms::from([(wanted.clone(), Fetched::Failed("503".into()))]);
    assert_eq!(
        lookup_with(Manager::Maven, &build, &failed, "pom.xml", "com.acme:lib"),
        Lookup::Public
    );
    let found = lookup_with(
        Manager::Maven,
        &build,
        &failed,
        "app/pom.xml",
        "com.acme:lib",
    );
    assert!(fails(&found), "{found:?}");
}

/// A profile on a condition the Count does not evaluate that adds only
/// public repositories keeps the public lookups of a build with a parent
/// outside the repository, in a module or in a fetched parent: whether
/// it activates, the public repositories answer. The parent is fetched
/// from every repository Maven may ask. Where the build names another
/// repository, the profile's would come first, and the lookups fail.
/// Checked against Maven 3.9.16: the profile's repository joins the
/// effective POM, in front, only when its condition holds.
#[test]
fn maven_conditional_profiles_of_public_repositories_keep_public_lookups() {
    let jdk8 = format!(
        "<profiles>{}</profiles>",
        profile(
            "jdk8",
            "<activation><jdk>1.8</jdk></activation>",
            &repo("jdk8", "https://repo1.maven.org/maven2/")
        )
    );
    let repo1 = "https://repo1.maven.org/maven2";
    let parent = |group: &str, artifact: &str, version: &str| {
        format!(
            "<parent><groupId>{group}</groupId><artifactId>{artifact}</artifactId><version>{version}</version><relativePath/></parent>"
        )
    };
    let starter_pom = format!(
        "<project><modelVersion>4.0.0</modelVersion>{}<artifactId>spring-boot-starter-parent</artifactId><packaging>pom</packaging></project>",
        parent(
            "org.springframework.boot",
            "spring-boot-dependencies",
            "3.4.0"
        )
    );
    let dependencies_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>org.springframework.boot</groupId><artifactId>spring-boot-dependencies</artifactId><version>3.4.0</version><packaging>pom</packaging></project>";
    let spring = |repositories: &[&str]| {
        RemotePoms::from([
            (
                parent_pom(
                    "org.springframework.boot",
                    "spring-boot-starter-parent",
                    "3.4.0",
                    repositories,
                ),
                Fetched::Pom(starter_pom.clone()),
            ),
            (
                parent_pom(
                    "org.springframework.boot",
                    "spring-boot-dependencies",
                    "3.4.0",
                    repositories,
                ),
                Fetched::Pom(dependencies_pom.into()),
            ),
        ])
    };
    let scanner = scanner(Manager::Maven);

    // In the module.
    let module = format!(
        "<project><modelVersion>4.0.0</modelVersion>{}<groupId>x</groupId><artifactId>app</artifactId>{jdk8}<dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
        parent(
            "org.springframework.boot",
            "spring-boot-starter-parent",
            "3.4.0"
        )
    );
    let build = [("pom.xml", module.as_str())];
    assert_eq!(
        scanner.maven_parents(&files(&build), &RemotePoms::new()),
        vec![parent_pom(
            "org.springframework.boot",
            "spring-boot-starter-parent",
            "3.4.0",
            &[repo1, CENTRAL]
        )]
    );
    let fetched = spring(&[repo1, CENTRAL]);
    assert!(scanner.maven_parents(&files(&build), &fetched).is_empty());
    assert_eq!(
        lookup_with(Manager::Maven, &build, &fetched, "pom.xml", "com.acme:lib"),
        Lookup::Public
    );

    // In a fetched parent's chain.
    let module = format!(
        "<project><modelVersion>4.0.0</modelVersion>{}<artifactId>app</artifactId><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
        parent("com.acme", "corp", "1")
    );
    let build = [("pom.xml", module.as_str())];
    let mut fetched = spring(&[repo1, CENTRAL]);
    fetched.insert(
        parent_pom("com.acme", "corp", "1", &[CENTRAL]),
        Fetched::Pom(format!(
            "<project><modelVersion>4.0.0</modelVersion>{}<groupId>com.acme</groupId><artifactId>corp</artifactId><version>1</version><packaging>pom</packaging>{jdk8}</project>",
            parent("org.springframework.boot", "spring-boot-starter-parent", "3.4.0")
        )),
    );
    assert!(scanner.maven_parents(&files(&build), &fetched).is_empty());
    assert_eq!(
        lookup_with(Manager::Maven, &build, &fetched, "pom.xml", "com.acme:lib"),
        Lookup::Public
    );

    // Beside a repository of the build's own.
    let module = format!(
        "<project><modelVersion>4.0.0</modelVersion><groupId>x</groupId><artifactId>app</artifactId><version>1</version><repositories>{}</repositories>{jdk8}<dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
        repo("acme", "https://repo.acme.dev/m2")
    );
    let found = maven(&[("pom.xml", &module)], "pom.xml");
    assert!(fails(&found), "{found:?}");
}

/// A fetched parent's own parent is fetched from the repositories, even
/// when a POM of the build has its coordinates, and the modules below it do
/// not inherit that POM: Maven 3.9.16 builds `mod` with the published
/// `com.acme:root:1`, not the reactor's, and fails when none is published.
#[test]
fn maven_a_fetched_parents_parent_is_never_the_builds_own() {
    let root = format!(
        "<project><modelVersion>4.0.0</modelVersion><groupId>com.acme</groupId><artifactId>root</artifactId><version>1</version><packaging>pom</packaging><modules><module>mod</module></modules><repositories>{}</repositories><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
        repo("rootrepo", "https://root.acme.dev/m2")
    );
    let module = format!(
        "<project><modelVersion>4.0.0</modelVersion><parent><groupId>com.acme</groupId><artifactId>remote</artifactId><version>2</version><relativePath/></parent><artifactId>mod</artifactId><repositories>{}</repositories><dependencies><dependency><groupId>com.acme</groupId><artifactId>lib</artifactId><version>1.0.0</version></dependency></dependencies></project>",
        repo("own", "https://own.acme.dev/m2")
    );
    let build = [("pom.xml", root.as_str()), ("mod/pom.xml", module.as_str())];
    let scanner = scanner(Manager::Maven);
    let remote = parent_pom(
        "com.acme",
        "remote",
        "2",
        &["https://own.acme.dev/m2", CENTRAL],
    );
    let mut fetched = RemotePoms::from([(
        remote,
        Fetched::Pom("<project><modelVersion>4.0.0</modelVersion><parent><groupId>com.acme</groupId><artifactId>root</artifactId><version>1</version></parent><artifactId>remote</artifactId><version>2</version><packaging>pom</packaging></project>".into()),
    )]);
    let published = parent_pom(
        "com.acme",
        "root",
        "1",
        &["https://own.acme.dev/m2", CENTRAL],
    );
    assert_eq!(
        scanner.maven_parents(&files(&build), &fetched),
        vec![published.clone()]
    );
    fetched.insert(
        published,
        Fetched::Pom(format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>com.acme</groupId><artifactId>root</artifactId><version>1</version><packaging>pom</packaging><repositories>{}</repositories></project>",
            repo("published", "https://published.acme.dev/m2")
        )),
    );
    assert_eq!(
        lookup_with(
            Manager::Maven,
            &build,
            &fetched,
            "mod/pom.xml",
            "com.acme:lib"
        ),
        tries(&[
            "https://own.acme.dev/m2",
            "https://published.acme.dev/m2",
            CENTRAL
        ])
    );
    // The repository's root POM serves only itself.
    assert_eq!(
        lookup_with(Manager::Maven, &build, &fetched, "pom.xml", "com.acme:lib"),
        tries(&["https://root.acme.dev/m2", CENTRAL])
    );
}

/// Maven 3.9 reads each line of `.mvn/maven.config` as one argument, as
/// written: an option and its value on one line keep the space, so
/// `-s settings.xml` names ` settings.xml` and `--settings settings.xml` is
/// no option, and Maven fails on both. Empty lines and `#` comments are
/// skipped, and each profile `-P` names is trimmed. Checked against
/// `mvn -X validate` (Maven 3.9.16).
#[test]
fn maven_reads_each_maven_config_line_as_one_argument() {
    let settings = "<settings><mirrors><mirror><id>all</id><mirrorOf>*</mirrorOf><url>https://mirror.acme.dev/m2</url></mirror></mirrors></settings>";
    let project = pom(
        "app",
        &format!(
            "<profiles>{}</profiles>",
            profile("p", "", &repo("p", "https://p.acme.dev/m2"))
        ),
    );
    let build = |config: &str| {
        maven(
            &[
                ("pom.xml", project.as_str()),
                (".mvn/settings.xml", settings),
                (".mvn/maven.config", config),
            ],
            "pom.xml",
        )
    };
    for config in [
        "-s\n.mvn/settings.xml\n",
        "# the CI settings\n\n-s.mvn/settings.xml\n",
        "--settings=.mvn/settings.xml\r\n",
    ] {
        assert_eq!(
            build(config),
            tries(&["https://mirror.acme.dev/m2"]),
            "{config:?}"
        );
    }
    for config in [
        "-s .mvn/settings.xml\n",
        "-s.mvn/settings.xml \n",
        "--settings .mvn/settings.xml\n",
        "-s.mvn/settings.xml -P p\n",
    ] {
        let found = build(config);
        assert!(fails(&found), "{config:?}: {found:?}");
    }
    let profiles = |config: &str| {
        maven(
            &[("pom.xml", project.as_str()), (".mvn/maven.config", config)],
            "pom.xml",
        )
    };
    assert_eq!(
        profiles("-P p\n"),
        tries(&["https://p.acme.dev/m2", CENTRAL])
    );
    assert_eq!(profiles("-Pq p\n"), Lookup::Public);
}

/// A project the settings include without a build script of its own
/// resolves what the projects above it add to it, so a dependency
/// `subprojects` declares fails when such a project resolves it elsewhere
/// than its siblings with scripts. `include 'a:lib'` makes `:a` too.
/// Checked against Gradle 9.9.3, Groovy and Kotlin settings alike.
#[test]
fn gradle_projects_without_scripts_resolve_what_is_above_them() {
    let all = "allprojects {\n    repositories {\n        maven { url 'https://all.acme.dev/m2' }\n    }\n}\n";
    let subs = "subprojects {\n    apply plugin: 'java'\n    dependencies {\n        implementation 'com.acme:lib:1.0.0'\n    }\n}\n";
    let own = "repositories {\n    maven { url 'https://app.acme.dev/m2' }\n}\n";
    let lookup = |settings: (&str, &str), lib: Option<&str>, app: &str| {
        let mut build = vec![
            settings,
            ("build.gradle", all),
            ("a/build.gradle", subs),
            ("a/app/build.gradle", app),
        ];
        if let Some(lib) = lib {
            build.push(("a/lib/build.gradle", lib));
        }
        gradle(&build, "a/build.gradle", "com.acme:lib")
    };
    let groovy = ("settings.gradle", "include 'a:lib', 'a:app'\n");
    let kotlin = ("settings.gradle.kts", "include(\":a:lib\", \":a:app\")\n");
    for settings in [groovy, kotlin] {
        let found = lookup(settings, None, own);
        assert!(fails(&found), "{settings:?}: {found:?}");
        assert_eq!(
            lookup(settings, None, ""),
            tries(&["https://all.acme.dev/m2"])
        );
        assert_eq!(
            lookup(settings, Some(own), own),
            tries(&["https://all.acme.dev/m2", "https://app.acme.dev/m2"])
        );
    }
    // A project the settings do not include is no project.
    assert_eq!(
        lookup(("settings.gradle", "include 'a:app'\n"), None, own),
        tries(&["https://all.acme.dev/m2", "https://app.acme.dev/m2"])
    );
    // Projects included where the Count cannot name them may include one
    // without a script below `a`.
    let found = lookup(
        (
            "settings.gradle",
            "['a:lib', 'a:app'].each { include it }\n",
        ),
        Some(own),
        own,
    );
    assert!(fails(&found), "{found:?}");
}

/// A script the settings apply at their top level is settings logic: the
/// projects it includes take part in agreement as the settings' own do,
/// and its `dependencyResolutionManagement` repositories serve the
/// projects that declare none. One applied on a condition may include
/// projects the Count cannot name. Checked against Gradle 9.9.3.
#[test]
fn gradle_scripts_the_settings_apply_are_settings_logic() {
    let catalog = "[libraries]\nlib = \"com.acme:lib:1.0.0\"\n";
    let all = "allprojects {\n    repositories {\n        maven { url 'https://all.acme.dev/m2' }\n    }\n}\n";
    let sub = "subprojects {\n    repositories {\n        maven { url 'https://sub.acme.dev/m2' }\n    }\n}\n";
    let lookup = |settings: &str, util: &str| {
        let build = [
            ("settings.gradle", settings),
            ("gradle/util.gradle", util),
            ("gradle/libs.versions.toml", catalog),
            ("build.gradle", all),
            ("a/build.gradle", sub),
        ];
        gradle(&build, "gradle/libs.versions.toml", "com.acme:lib")
    };
    let applies = "apply from: 'gradle/util.gradle'\n";
    let found = lookup(applies, "include 'a:lib', 'b'\n");
    assert!(fails(&found), "{found:?}");
    assert_eq!(
        lookup(applies, "include 'a', 'b'\n"),
        tries(&["https://all.acme.dev/m2"])
    );
    let found = lookup(
        "if (System.getenv('CI')) {\n    apply from: 'gradle/util.gradle'\n}\n",
        "include 'a', 'b'\n",
    );
    assert!(fails(&found), "{found:?}");

    let settings = "apply from: 'gradle/repositories.gradle'\ninclude 'a'\n";
    let repositories = "dependencyResolutionManagement {\n    repositories {\n        maven { url 'https://settings.acme.dev/m2' }\n    }\n}\n";
    let build = [
        ("settings.gradle", settings),
        ("gradle/repositories.gradle", repositories),
        ("gradle/libs.versions.toml", catalog),
        ("a/build.gradle", "apply plugin: 'java'\n"),
    ];
    assert_eq!(
        gradle(&build, "gradle/libs.versions.toml", "com.acme:lib"),
        tries(&["https://settings.acme.dev/m2"])
    );
}
