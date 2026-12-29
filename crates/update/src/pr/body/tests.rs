//! Unit tests for the pure half of body writing: the sections, the
//! closures, body reuse and the room `Draft` leaves the fetches.
use super::*;
use crate::markers;
use crate::plan::testing::{self, action, change};
use crate::{Change, Plan};
use patchula_github::model;
use patchula_words::Recheck;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// A plan on `branch` with the marker identity the parser insists on.
fn update_plan(branch: &str, changes: Vec<Change>) -> Plan {
    testing::Draft::new(action(branch))
        .update()
        .identity("a".repeat(64))
        .changes(changes)
        .build()
}
/// `Bodies` for a run: re-check on the next run, no server, no permits.
fn bodies<'a>(permits: &'a BTreeMap<String, BTreeSet<String>>) -> Bodies<'a> {
    Bodies {
        recheck: Recheck::NextRun,
        server: None,
        branch_permits: permits,
    }
}
/// A REST pull request carrying `text` as its body.
fn pr(text: &str) -> model::PullRequest {
    serde_json::from_value(json!({
        "number": 1, "node_id": "PR_node1",
        "html_url": "https://github.com/o/r/pull/1",
        "title": "update", "state": "open", "body": text,
        "labels": [], "user": {"login": "patchula[bot]"},
        "head": {"ref": "patchula/a-1.x", "sha": "head", "repo": {"full_name": "o/r"}},
        "base": {"ref": "main", "repo": {"full_name": "o/r"}}
    }))
    .expect("a complete REST pull request")
}

/// The registry that qualifies a package stays out of what people read, in
/// the table and in the line about its release notes.
#[test]
fn a_package_is_named_without_the_registry_that_qualifies_it() {
    let permits = BTreeMap::new();
    let chart = |name: &str| {
        change(&patchula_config::join_package(
            "https://charts.example.test",
            name,
        ))
    };
    let plan = update_plan("patchula/charts", vec![chart("node"), chart("app")]);
    let bodies = bodies(&permits);
    let mut draft = bodies.draft(&plan);
    while draft.next().is_some() {
        draft.push(&Fetched::Lasting(None));
    }
    let body = draft.finish();
    let read = &body[..body.find("<!-- patchula-content").unwrap()];
    assert!(read.contains("| **node** |"), "{read}");
    assert!(read.contains("| **app** |"), "{read}");
    assert!(!read.contains("charts.example.test"), "{read}");
}

/// The refs a relock advanced join the content hash, so a new moved ref
/// rewrites the body.
#[test]
fn moved_refs_join_the_content_hash() {
    let permits = BTreeMap::new();
    let bodies = bodies(&permits);
    let file = patchula_report::FileAction {
        path: ".github/workflows/actions.lock".into(),
        blob_sha: String::new(),
        diff: String::new(),
    };
    let plan = |moved: Vec<patchula_lockfiles::MovedRef>| {
        testing::Draft::new(action("patchula/lock-file-maintenance"))
            .maintenance()
            .identity("a".repeat(64))
            .file(file.clone())
            .moved_refs(moved)
            .build()
    };
    let (_, quiet_marker) = bodies.intent(&plan(Vec::new()));
    let (_, marker) = bodies.intent(&plan(vec![patchula_lockfiles::MovedRef {
        workflow: ".github/workflows/ci.yml".into(),
        dependency: "actions/checkout@v7".into(),
        from: "a".repeat(40),
        to: "b".repeat(40),
    }]));
    assert_ne!(marker, quiet_marker);
}

/// A relock that removes `actions.lock` changes the content hash, so the
/// body is rewritten to say so.
#[test]
fn a_removed_actions_lock_joins_the_content_hash() {
    let permits = BTreeMap::new();
    let bodies = bodies(&permits);
    let file = patchula_report::FileAction {
        path: ".github/workflows/actions.lock".into(),
        blob_sha: String::new(),
        diff: String::new(),
    };
    let draft = || {
        testing::Draft::new(action("patchula/lock-file-maintenance"))
            .maintenance()
            .identity("a".repeat(64))
            .file(file.clone())
    };
    let (_, kept_marker) = bodies.intent(&draft().build());
    let (_, removed_marker) =
        bodies.intent(&draft().delete(".github/workflows/actions.lock").build());
    assert_ne!(removed_marker, kept_marker);
}

/// The closure texts: what the PR said, cut to the marker's budget, then
/// the marker that says why it closed; a batched closure also places its
/// link to the batch PR at the top of his section.
#[test]
fn closures_keep_the_body_within_its_budget_and_end_with_their_marker() {
    assert_eq!(
        closure("a body", Closure::Obsolete),
        format!("a body\n\n{}", markers::OBSOLETE)
    );
    let batched_plain = closure("a body", Closure::Batched(42));
    assert!(batched_plain.contains("#42"), "{batched_plain}");
    assert!(batched_plain.contains("a body"), "{batched_plain}");
    assert!(batched_plain.ends_with(markers::BATCHED), "{batched_plain}");
    for (why, marker) in [
        (Closure::Obsolete, markers::OBSOLETE),
        (Closure::Batched(42), markers::BATCHED),
    ] {
        let text = closure(&"x".repeat(FOREIGN_LIMIT), why);
        assert!(text.ends_with(marker), "{text}");
        assert_eq!(text.len(), FOREIGN_LIMIT);
        // When `START` is not followed by a newline, inserting the note adds
        // one; the budget accounts for it so foreign text still fits cleanly.
        let owner = format!(
            "{}{{\"version\":1,\"identity\":\"{}\",\"update\":\"{}\"}} -->",
            markers::OWNERSHIP,
            "a".repeat(64),
            "b".repeat(64),
        );
        let tight_start = format!(
            "{}body\n{owner}\n{}",
            markers::START,
            "x".repeat(FOREIGN_LIMIT)
        );
        let tight = closure(&tight_start, why);
        assert!(tight.ends_with(marker), "{tight}");
        assert!(
            tight.len() <= FOREIGN_LIMIT,
            "tight closure exceeded FOREIGN_LIMIT: {}",
            tight.len()
        );
        // A rebasing banner still up does not outlive the closure.
        let permits = BTreeMap::new();
        let finished = bodies(&permits)
            .draft(&update_plan("patchula/a-1.x", vec![change("a")]))
            .finish();
        let shown = crate::pr::banner::with_banner(
            &finished,
            &crate::pr::banner::banner(crate::pr::banner::Rebuild::Recheck, "main"),
        )
        .unwrap();
        let closed = closure(&finished, why);
        assert_eq!(closure(&shown, why), closed);
        if matches!(why, Closure::Batched(42)) {
            let start = closed.find(markers::START).unwrap();
            let link = closed.find("#42").unwrap();
            let end = closed.find(markers::OWNERSHIP).unwrap();
            assert!(start < link && link < end, "{closed}");
        }
    }
}

/// `reusable` needs the run's content marker in his section, no ticked
/// box, no retry and the ownership marker naming the plan.
#[test]
fn a_body_is_reusable_only_when_nothing_it_records_changed() {
    let permits = BTreeMap::new();
    let bodies = bodies(&permits);
    let plan = update_plan("patchula/a-1.x", vec![change("a")]);
    let (_, marker) = bodies.intent(&plan);
    let finished = bodies.draft(&plan).finish();
    assert!(bodies.reusable(&plan, Some(&pr(&finished)), &marker));
    // No existing PR, a ticked box, a different update and a different
    // content marker each write the body again.
    assert!(!bodies.reusable(&plan, None, &marker));
    let ticked = pr(&finished.replacen("- [ ]", "- [x]", 1));
    assert!(!bodies.reusable(&plan, Some(&ticked), &marker));
    let other = update_plan("patchula/b-1.x", vec![change("b")]);
    assert!(!bodies.reusable(&other, Some(&pr(&finished)), &marker));
    assert!(!bodies.reusable(&plan, Some(&pr(&finished)), "<!-- patchula-content:0 -->"));
    let retry = testing::Draft::from(plan).retry(true).build();
    assert!(!bodies.reusable(&retry, Some(&pr(&finished)), &marker));
}

/// A group PR's body says it is grouped, so closing it as obsolete waits on
/// the whole extraction as merging it does; an ungrouped PR's does not.
#[test]
fn a_group_pr_body_depends_on_the_whole_extraction() {
    let permits = BTreeMap::new();
    let bodies = bodies(&permits);
    let plan = update_plan("patchula/a-1.x", vec![change("a")]);
    let grouped = testing::Draft::from(update_plan("patchula/a-1.x", vec![change("a")]))
        .members(crate::Depends::changes(&[change("a")]).grouped())
        .build();
    let depends = |plan: &Plan| crate::Depends::of_pr(&bodies.draft(plan).finish());
    assert_eq!(depends(&plan), crate::Depends::changes(&[change("a")]));
    assert_eq!(
        depends(&grouped),
        crate::Depends::changes(&[change("a")]).grouped()
    );
    // The grouped marker changes the content hash, so a body written
    // before it is rewritten.
    assert_ne!(bodies.intent(&plan).1, bodies.intent(&grouped).1);
}

/// `reserved` counts what `finish` keeps beside the visible text: the start
/// marker line, the tail and the closing room, so a tail that cannot fit is refused before
/// any request builds the body.
#[test]
fn the_reserved_tail_is_what_finish_appends() {
    let permits = BTreeMap::new();
    let plan = update_plan("patchula/a-1.x", vec![change("a")]);
    let base = bodies(&permits).reserved(&plan);
    let expected = fixed(
        bodies(&permits)
            .tail(
                &plan,
                &" ".repeat(markers::CONTENT_MARKER_LEN),
                &controls(&plan),
                None,
            )
            .len(),
        0,
    );
    assert_eq!(base, expected);
    // A permit marker joins the tail and `reserved` grows by exactly its
    // bytes.
    let mut with_permits = BTreeMap::new();
    with_permits.insert(
        "patchula/a-1.x".to_owned(),
        ["pkg:1.2.3".to_owned()].into_iter().collect(),
    );
    let marker = crate::dashboard::permit_marker(with_permits.get("patchula/a-1.x").unwrap());
    assert_eq!(
        bodies(&with_permits).reserved(&plan),
        base + marker.len() + 1
    );
    // A tail bigger than the body budget is what `reserved` exists to
    // refuse before the body is written.
    let huge: BTreeSet<String> = (0..3_000).map(|n| format!("pkg-{n}:1.0.0")).collect();
    let mut bursting = BTreeMap::new();
    bursting.insert("patchula/a-1.x".to_owned(), huge);
    assert!(bodies(&bursting).reserved(&plan) > BODY_LIMIT);
}

/// `Draft::next` asks for a fetch only while the body has room for its
/// notes: eight releases, or less than a thousand bytes left.
#[test]
fn the_draft_stops_asking_when_the_body_has_no_room() {
    let permits = BTreeMap::new();
    let bodies = bodies(&permits);
    let notes = patchula_notes::Notes::default();
    // Ten eligible changes: eight fetches, then the room-count stop.
    let plan = update_plan(
        "patchula/many-1.x",
        (0..10).map(|n| change(&format!("pkg-{n}"))).collect(),
    );
    let mut draft = bodies.draft(&plan);
    let mut fetched = Vec::new();
    while let Some(key) = draft.next() {
        fetched.push(key);
        draft.push(&Fetched::Read(notes.clone()));
    }
    assert_eq!(fetched.len(), 8);
    assert!(
        draft
            .finish()
            .contains("Out of room for more release notes")
    );
    // Two eligible changes and a near-full intent: one fetch, then the
    // byte-room stop answers `None` with one fetch still wanted.
    let mut fat = change("a");
    fat.body_notes = vec!["n".repeat(21_000)];
    let plan = update_plan("patchula/a-1.x", vec![fat, change("b")]);
    let mut draft = bodies.draft(&plan);
    let big = patchula_notes::Notes {
        source: patchula_notes::Repository::from_url("https://github.com/o/r"),
        sections: vec![patchula_notes::Section {
            version: "1.1.0".into(),
            link: String::new(),
            body: "a release note line.\n".repeat(2_000),
        }],
        ..Default::default()
    };
    assert!(draft.next().is_some());
    draft.push(&Fetched::Read(big));
    assert!(draft.next().is_none());
    assert!(
        draft
            .finish()
            .contains("Out of room for more release notes")
    );
}

/// A failed release-notes fetch leaves a body that is not reused: the next
/// run fetches again. A lasting failure settles.
#[test]
fn a_failed_notes_fetch_is_never_reused() {
    let permits = BTreeMap::new();
    let bodies = bodies(&permits);
    let plan = update_plan("patchula/a-1.x", vec![change("a")]);
    let (_, marker) = bodies.intent(&plan);
    let mut draft = bodies.draft(&plan);
    assert!(draft.next().is_some());
    draft.push(&Fetched::Transient);
    assert!(draft.unsettled());
    let failed = draft.finish();
    assert!(!bodies.reusable(&plan, Some(&pr(&failed)), &marker));
    let mut draft = bodies.draft(&plan);
    assert!(draft.next().is_some());
    draft.push(&Fetched::Lasting(None));
    let unresolved = draft.finish();
    assert!(bodies.reusable(&plan, Some(&pr(&unresolved)), &marker));
}

/// A lasting failure after the source resolved keeps the source's link,
/// and the body settles.
#[test]
fn a_resolved_source_with_unreadable_notes_keeps_its_link() {
    let permits = BTreeMap::new();
    let bodies = bodies(&permits);
    let plan = update_plan("patchula/a-1.x", vec![change("a")]);
    let (_, marker) = bodies.intent(&plan);
    let mut draft = bodies.draft(&plan);
    assert!(draft.next().is_some());
    let source = patchula_notes::Repository::from_url("https://github.com/o/r").unwrap();
    draft.push(&Fetched::Lasting(Some(source)));
    let body = draft.finish();
    assert!(body.contains("(https://github.com/o/r)"), "{body}");
    assert!(bodies.reusable(&plan, Some(&pr(&body)), &marker));
}

/// `unticked` clears the re-check box and leaves the rest of the body.
#[test]
fn unticking_clears_only_the_recheck_box() {
    let line = format!(
        "- [x] Re-check this PR on the next run {}\n",
        markers::RECHECK
    );
    let body = format!("before\n{line}- [x] Tick the batch.\nafter\n");
    let unticked = unticked(&body);
    assert!(unticked.contains("- [ ] Re-check this PR"));
    assert!(unticked.contains("- [x] Tick the batch."));
    assert!(unticked.starts_with("before\n") && unticked.ends_with("after\n"));
}

/// `title` is the commit message on one line inside GitHub's limit;
/// `same_owner` compares the ownership markers two bodies carry.
#[test]
fn the_title_is_one_line_and_ownership_compares_whole_markers() {
    let mut long = "m".repeat(300);
    long.insert(3, '\n');
    let plan = testing::Draft::new(action("b")).message(long).build();
    let title = title(&plan);
    assert!(!title.contains('\n'));
    assert_eq!(title.len(), 250);
    let (identity, update) = ("a".repeat(64), "b".repeat(64));
    let marker = markers::ownership(&markers::Marker::new(identity, update.clone()));
    let same = markers::ownership(&markers::Marker::new("c".repeat(64), update));
    assert!(same_owner(
        &format!("text\n{marker}"),
        &format!("other\n{marker}")
    ));
    assert!(!same_owner(
        &format!("text\n{marker}"),
        &format!("other\n{same}")
    ));
    assert!(!same_owner(&format!("text\n{marker}"), "none here"));
    assert!(same_owner("no markers", "none here"));
}

mod security_tests {
    use super::security_section;

    fn change(package: &str, advisory: patchula_report::Advisory) -> crate::Change {
        crate::Change {
            registry: None,
            source: patchula_words::Source::Npm,
            package: package.into(),
            file: "package.json".into(),
            current: "1.0.0".into(),
            current_version: None,
            value: Some("1.0.1".into()),
            version: Some("1.0.1".into()),
            digest: None,
            kind: patchula_words::Update::Patch,
            merge: false,
            labels: Vec::new(),
            release_notes: true,
            body_notes: Vec::new(),
            skip_pr_limits: false,
            security: true,
            advisories: vec![advisory],
            image: None,
            via: Vec::new(),
            deprecated: None,
        }
    }

    /// An advisory a package's changes share is listed once, a pipe in its
    /// summary cannot end the table cell, and the collapsed table is closed.
    #[test]
    fn fixed_advisories_are_listed_once_each() {
        let advisory: patchula_report::Advisory = serde_json::from_value(serde_json::json!({
            "id":"GHSA-jf85-cpcp-j695","aliases":["CVE-2019-10744","SNYK-JS-LODASH-450202"],
            "severity":"critical","summary":"Prototype | pollution",
            "url":"https://osv.dev/vulnerability/GHSA-jf85-cpcp-j695"
        }))
        .unwrap();
        let change = change("lodash", advisory);
        let mut other = change.clone();
        other.file = "web/package.json".into();
        let (head, details) = security_section(&[change.clone(), other]);
        assert!(!head.is_empty());
        assert_eq!(
            details.matches("[GHSA-jf85-cpcp-j695]").count(),
            1,
            "{details}"
        );
        assert!(details.contains("Prototype \\| pollution"), "{details}");
        assert!(details.ends_with("</details>\n"), "{details}");
        let mut plain = change;
        plain.advisories.clear();
        assert_eq!(security_section(&[plain]), (String::new(), String::new()));
    }

    #[test]
    fn advisory_text_and_package_names_never_mention_anyone() {
        let advisory: patchula_report::Advisory = serde_json::from_value(serde_json::json!({
            "id":"GHSA-x","severity":"high",
            "summary":"Reported by @mallory, see #12 and https://github.com/a/b/issues/3",
            "url":"https://osv.dev/vulnerability/GHSA-x"
        }))
        .unwrap();
        let mut change = change("@scope/pkg", advisory);
        change.body_notes = vec!["Held for @mallory".into()];
        let (head, details) = security_section(&[change]);
        let text = format!("{head}{details}");
        for forged in ["@mallory", " #12", "//github.com/a/b/issues/3"] {
            assert!(!text.contains(forged), "{forged}: {text}");
        }
        assert!(text.contains("@\u{200d}mallory"), "{text}");
        // Package names are data, not prose.
        assert!(text.contains("`@scope/pkg`"), "{text}");
        assert!(super::prose_cell("@mallory").contains("@\u{200d}mallory"));
        assert!(
            crate::batch::render(&[crate::batch::Item {
                origin: "a".repeat(64),
                number: Some(1),
                title: "update @mallory/pkg".into(),
                targets: vec![],
                grouped: false,
                green: None,
            }])
            .contains("update @\u{200d}mallory/pkg")
        );
    }
}

mod image_tests {
    use super::{ADVISORY_CAP, BODY_LIMIT, image_section, security_section};
    use patchula_report::{ImageAdvisory, ImageCheck};

    fn change(package: &str, check: ImageCheck) -> crate::Change {
        crate::Change {
            registry: None,
            source: patchula_words::Source::Docker,
            package: package.into(),
            file: "Dockerfile".into(),
            current: format!("1.0@sha256:{}", "4c49fc0".repeat(9)),
            current_version: None,
            value: Some("1.0".into()),
            version: Some("1.0".into()),
            digest: Some(format!("sha256:{}", "b".repeat(64))),
            kind: patchula_words::Update::Digest,
            merge: false,
            labels: Vec::new(),
            release_notes: true,
            body_notes: Vec::new(),
            skip_pr_limits: false,
            security: false,
            advisories: Vec::new(),
            image: Some(Box::new(check)),
            via: Vec::new(),
            deprecated: None,
        }
    }
    fn state(state: &str) -> ImageCheck {
        ImageCheck {
            state: serde_json::from_value(serde_json::json!(state)).unwrap(),
            ..ImageCheck::default()
        }
    }

    #[test]
    fn routine_image_fixes_stay_in_the_details_without_a_headline() {
        let mut rebuild = change("base", state("checked"));
        let record = serde_json::json!({
            "id": "GO-2026-0001", "url": "https://osv.dev/vulnerability/GO-2026-0001",
            "severity": "moderate"
        });
        rebuild
            .advisories
            .push(serde_json::from_value(record).unwrap());
        let (head, details) = security_section(&[rebuild]);
        assert!(head.is_empty());
        assert!(details.contains("GO-2026-0001"));
    }

    #[test]
    fn image_fixes_share_the_advisory_budget_even_when_repeated() {
        let mut check = state("checked");
        check.fixed = (0..400)
            .map(|n| ImageAdvisory {
                id: format!("DSA-{n}"),
                package: "openssl".into(),
                old: "3.0.1".into(),
                new: Some("3.0.2".into()),
                platforms: vec!["linux/amd64".into()],
            })
            .collect();
        let mut fixing = change("debian", check);
        fixing.security = true;
        // Only even IDs have confirmed records.
        fixing.advisories = (0..400)
            .step_by(2)
            .map(|n| {
                serde_json::from_value(serde_json::json!({
                    "id": format!("DSA-{n}"), "severity": "high",
                    "url": format!("https://osv.dev/vulnerability/DSA-{n}")
                }))
                .unwrap()
            })
            .collect();
        let changes = vec![fixing.clone(), fixing];
        let (head, details) = security_section(&changes);
        assert!(head.len() + details.len() <= ADVISORY_CAP);
        assert_eq!(details.matches("[DSA-0]").count(), 1);
        assert!(!details.contains("[DSA-1]"));
        assert!(details.ends_with("</details>\n"));
        let permits = std::collections::BTreeMap::new();
        let plan = super::update_plan("patchula/debian-1.x", changes);
        let body = super::bodies(&permits).draft(&plan).finish();
        assert!(body.len() <= BODY_LIMIT);
    }

    #[test]
    fn introductions_are_independent_of_confirmed_fixes() {
        let mut check = state("checked");
        check.introduced = vec!["USN-9-1".into()];
        let changes = [change("debian", check)];
        assert!(security_section(&changes).0.is_empty());
        assert!(image_section(&changes).contains("USN-9-1"));
    }
}

mod foreign_text_tests {
    use super::{FOREIGN_LIMIT, body_hash, with_foreign};
    use crate::markers::{OWNERSHIP as MARKER, START, regions};

    /// What the Count writes: his section, opened by the start marker and
    /// closed by the ownership marker.
    fn section(table: &str) -> String {
        format!(
            "{START}\n{table}{MARKER}{{\"version\":1,\"identity\":\"{}\",\"update\":\"{}\"}} -->\n",
            "a".repeat(64),
            "b".repeat(64)
        )
    }
    /// A block some other tool or person added to the description.
    const BLOCK: &str = "<!-- tool:summary:start -->\nA generated summary, with a [link](https://example.org/x) and @someone.\n<!-- tool:summary:end -->";

    #[test]
    fn the_section_is_what_the_counts_markers_enclose() {
        let body = format!("Intro by a person.\n\n{}\n\n{BLOCK}", section("table\n"));
        let (before, middle, after) = regions(&body).unwrap();
        assert_eq!(before, "Intro by a person.\n\n");
        assert_eq!(middle, section("table\n").trim_end());
        assert_eq!(after, format!("\n\n\n{BLOCK}"));
        // An older body has no start marker: all of it up to his marker is his.
        let legacy = format!(
            "table\n{MARKER}{{\"version\":1,\"identity\":\"{}\",\"update\":\"{}\"}} -->\nrest",
            "a".repeat(64),
            "b".repeat(64)
        );
        assert_eq!(regions(&legacy).unwrap().0, "");
        assert!(regions("no markers at all").is_none());
    }

    #[test]
    fn text_before_and_after_the_section_survives_rewrites_exactly_once() {
        for current in [
            format!("{}{BLOCK}", section("old\n")),
            format!("{BLOCK}\n\n{}", section("old\n")),
            format!("{BLOCK}\n\n{}\n\n{BLOCK} again", section("old\n")),
        ] {
            let rewritten = with_foreign(section("new\n"), &current);
            assert!(
                rewritten.contains("new\n") && !rewritten.contains("old\n"),
                "{rewritten}"
            );
            assert_eq!(rewritten.matches(START).count(), 1);
            assert_eq!(rewritten.matches(MARKER).count(), 1);
            assert_eq!(
                rewritten.matches("tool:summary:start").count(),
                current.matches("tool:summary:start").count()
            );
            // Rendering again over the result is a fixed point.
            assert_eq!(with_foreign(section("new\n"), &rewritten), rewritten);
            // So is taking the existing body as the text, as an unchanged publish does.
            assert_eq!(with_foreign(current.clone(), &current), current);
            assert_eq!(
                body_hash(&with_foreign(current.clone(), &current)),
                body_hash(&current)
            );
        }
    }

    #[test]
    fn what_others_wrote_comes_from_the_latest_read_not_an_older_one() {
        let stale = format!("{}{BLOCK}", section("t\n"));
        // The block was rewritten in place, and another was prepended, since.
        let fresh = format!(
            "Added later.\n\n{}<!-- tool:summary:start -->\nrewritten\n<!-- tool:summary:end -->",
            section("t\n")
        );
        let merged = with_foreign(stale, &fresh);
        assert_eq!(merged, fresh);
    }

    #[test]
    fn text_above_that_quotes_the_start_marker_is_kept() {
        let quoted = format!("Someone pasted `{START}` here.\n\n");
        let current = format!("{quoted}{}{BLOCK}", section("old\n"));
        let rewritten = with_foreign(section("new\n"), &current);
        assert!(rewritten.starts_with(&quoted), "{rewritten}");
        assert!(rewritten.contains("new\n") && !rewritten.contains("old\n"));
        assert!(rewritten.ends_with(BLOCK));
        assert_eq!(with_foreign(section("new\n"), &rewritten), rewritten);
    }

    #[test]
    fn an_edit_inside_the_section_loses_to_the_counts_rewrite() {
        let edited = section("table\nsomeone typed here\n");
        let merged = with_foreign(section("table\n"), &format!("{edited}{BLOCK}"));
        assert!(!merged.contains("someone typed here"), "{merged}");
        assert!(merged.ends_with(BLOCK));
    }

    #[test]
    fn a_large_amount_of_foreign_text_fits_and_an_excessive_amount_is_dropped() {
        let big = format!("\n\n{}", "x".repeat(30_000));
        let kept = with_foreign(section("t\n"), &format!("{}{big}", section("o\n")));
        assert!(kept.ends_with(&big));
        let huge = format!("\n\n{}", "x".repeat(FOREIGN_LIMIT));
        let dropped = with_foreign(section("t\n"), &format!("{}{huge}", section("o\n")));
        assert_eq!(dropped, format!("{}\n", section("t\n").trim_end()));
    }
}

/// A change to a package its source marks deprecated carries the source's
/// message into the body, once per package; one it does not mark carries
/// none.
#[test]
fn a_deprecated_package_carries_its_sources_message() {
    let message = "jactionlint was renamed to arbitre. Run `mise use arbitre` instead.";
    let permits = BTreeMap::new();
    let bodies = bodies(&permits);
    let deprecated = |file: &str| Change {
        file: file.into(),
        deprecated: Some(message.into()),
        ..change("jactionlint")
    };
    let plan = update_plan(
        "patchula/jactionlint-3.x",
        vec![deprecated("mise.toml"), deprecated("tasks/lint.toml")],
    );
    let (intent, _) = bodies.intent(&plan);
    assert_eq!(intent.matches(message).count(), 1, "{intent}");
    let plain = update_plan("patchula/jq-1.x", vec![change("jq")]);
    let (intent, _) = bodies.intent(&plain);
    assert!(!intent.to_lowercase().contains("deprecated"), "{intent}");
}
