use super::*;
use serde_json::{Value, json};

fn dependency(name: &str, current: &str, updates: Value, advisories: Value) -> Value {
    json!({
        "manager": "npm", "name": name, "package": name,
        "current": {"value": current, "version": current, "digest": null},
        "updates": updates,
        "metadata": {"source": "npm", "kinds": ["production"], "locations": [], "advisories": advisories}
    })
}

fn report_text(report: &Report) -> String {
    super::report(report, &Style::PLAIN)
}

/// The summary paragraph on one line, after checking that a pipe gets it
/// wrapped at word boundaries to 80 columns.
fn summary(text: &str) -> String {
    let paragraph = text.split("\n\n").next().unwrap();
    for line in paragraph.lines() {
        assert!(line.chars().count() <= 80, "{line}");
        assert_eq!(line, line.trim(), "{line}");
    }
    paragraph.replace('\n', " ")
}

#[test]
fn a_routine_rebuild_fixes_only_the_confirmed_advisory_at_the_new_digest() {
    let repo: Repository = serde_json::from_value(json!({
        "repository":"demo/app", "status":"complete",
        "packageFiles":[{"path":"Dockerfile","dependencies":[{
            "manager":"dockerfile", "name":"base", "package":"base",
            "current":{"value":"1","digest":format!("sha256:{}", "a".repeat(64))},
            "metadata":{"source":"docker","kinds":[],"locations":[],"advisories":[
                {"id":"GHSA-a","aliases":["GO-2026-0001"],"url":"https://example.com/a"},
                {"id":"GHSA-b","url":"https://example.com/b"}
            ]},
            "updates":[{
                "updateType":"digest","newValue":"1","newDigest":format!("sha256:{}", "b".repeat(64)),
                "image":{"state":"checked","fixed":[
                    {"id":"GO-2026-0001","package":"Go:example.org/lib","old":"1.0.0",
                     "new":"1.0.1","platforms":["linux/amd64"]}
                ]}
            }]
        }]}]
    })).unwrap();
    let found = vulnerabilities(&repo);
    assert_eq!(found[0].fix.as_deref(), Some("sha256:bbbbbbbbbbbb"));
    assert!(found[1].fix.is_none());
}

#[test]
fn one_advisory_on_one_version_in_two_manifests_is_one_vulnerability() {
    let rsa = |version: &str| {
        let mut dep = dependency(
            "rsa",
            version,
            json!([]),
            json!([{
                "id": "RUSTSEC-2023-0071", "aliases": ["CVE-2023-49092"], "severity": "moderate",
                "summary": "Marvin Attack", "url": "https://osv.dev/RUSTSEC-2023-0071", "fixedIn": null
            }]),
        );
        dep["manager"] = json!("cargo");
        dep
    };
    let report: Report = serde_json::from_value(json!({
        "schemaVersion": 11,
        "repositories": [{
            "repository": "acme/bat", "status": "complete", "reason": null,
            "packageFiles": [
                {"path": "crates/github/Cargo.toml", "dependencies": [rsa("0.9.10")]},
                {"path": "crates/server/Cargo.toml", "dependencies": [rsa("0.9.10")]},
                {"path": "legacy/Cargo.toml", "dependencies": [rsa("0.8.0")]},
                {"path": "a/Cargo.toml", "dependencies": [rsa("0.7.0")]},
                {"path": "b/Cargo.toml", "dependencies": [rsa("0.7.0")]},
                {"path": "c/Cargo.toml", "dependencies": [rsa("0.7.0")]}
            ],
            "warnings": [], "skipped": [], "notices": [], "lookupFailures": []
        }]
    }))
    .unwrap();
    let text = report_text(&report);
    assert!(summary(&text).contains("3 vulnerabilities"), "{text}");
    assert!(text.contains("Vulnerabilities (3)\n"), "{text}");
    assert!(
        text.contains(
            "  moderate  rsa 0.9.10  RUSTSEC-2023-0071 (CVE-2023-49092)  no fix yet  \
             crates/github/Cargo.toml, crates/server/Cargo.toml\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("  moderate  rsa 0.8.0   RUSTSEC-2023-0071 (CVE-2023-49092)  no fix yet  legacy/Cargo.toml\n"),
        "{text}"
    );
    // Past two manifests, they're counted.
    assert!(
        text.contains(
            "  moderate  rsa 0.7.0   RUSTSEC-2023-0071 (CVE-2023-49092)  no fix yet  3 manifests\n"
        ),
        "{text}"
    );
}
