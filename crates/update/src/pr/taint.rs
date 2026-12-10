//! The callout at the top of the Count's section of a PR whose branch is
//! tainted: someone else's commits are on it, or its history was replaced
//! so he cannot recognise it as his. He stops updating, rebasing and
//! closing it, and says so here once. The marker line records why and the
//! branch head he found tainted, so a later run writes the body again only
//! when either changes. Every body he renders afresh, reuses or closes drops
//! the callout, so it comes down with the first write after the branch is
//! his again.
//!
//! The callout carries one tick box. On a branch a plan still wants it asks
//! him to take the branch back: rebuild it from scratch as his own commit,
//! discarding the commits on it that are not his. On an obsolete PR it asks
//! him to close the PR anyway, leaving the branch as it is. A tick counts
//! only for the head the callout names: a push after the callout went up
//! moves the head, the box no longer applies, and the callout is written
//! again for the new head with the box clear.
use super::block::{Block, quoted};
use crate::markers;
use std::borrow::Cow;

/// Why a branch is tainted, which picks the callout's wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Taint {
    /// The branch carries commits that are not his verified commits.
    Commits,
    /// The branch tip no longer records a base he wrote, or records one
    /// that is not a commit here: its history was replaced.
    Rewritten,
    /// The update is no longer needed, but the branch holds history that
    /// is not his, so the PR stays open.
    Obsolete,
}

impl Taint {
    /// The code the marker line records.
    fn code(self) -> &'static str {
        match self {
            Self::Commits => "commits",
            Self::Rewritten => "rewritten",
            Self::Obsolete => "obsolete",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        [Self::Commits, Self::Rewritten, Self::Obsolete]
            .into_iter()
            .find(|taint| taint.code() == code)
    }
}

/// The callout's marker lines. Any code opens one, so a callout a later
/// release wrote with a reason this one does not know still comes off.
const BLOCK: Block = Block {
    opens,
    close: markers::TAINTED_END,
    inner,
};

/// Whether `line` opens a callout.
fn opens(line: &str) -> bool {
    opener(line).is_some()
}

/// Whether `line` may stand inside a callout: the alert's quoted lines, the
/// blank line after it and the tick box.
fn inner(line: &str) -> bool {
    quoted(line) || line.is_empty() || box_line(line)
}

/// Whether `line` is the callout's tick box, ticked or not.
fn box_line(line: &str) -> bool {
    markers::checkboxes(line)
        .first()
        .is_some_and(|(_, rest)| rest.ends_with(markers::TAKE_BACK))
}

/// What an opening marker line records: the reason's code, known or not,
/// and the head the callout was written for.
fn opener(line: &str) -> Option<(&str, &str)> {
    line.strip_prefix(markers::TAINTED)?
        .strip_suffix(" -->")?
        .split_once('@')
}

/// The callout for `taint` on a branch at `head`: a caution alert and its
/// tick box between the marker lines, ending in a blank line so the
/// section's own text follows as its own block.
pub(crate) fn callout(taint: Taint, head: &str) -> String {
    let why = match taint {
        Taint::Commits => "Someone else's commits have found their way onto it.",
        Taint::Rewritten => "Its history was rewritten, and he no longer recognises it as his own.",
        Taint::Obsolete => {
            "It holds history that isn't his. The update is no longer needed, but he won't close what isn't wholly his."
        }
    };
    let also = match taint {
        Taint::Commits => {
            "You can also remove the commits that aren't his and he'll pick it up again, or close this PR."
        }
        Taint::Rewritten => "You can also close this PR.",
        Taint::Obsolete => "You can also remove what isn't his and he'll close it himself.",
    };
    let tick = match taint {
        Taint::Commits | Taint::Rewritten => {
            "**Take this branch back.** He rebuilds it from scratch as his own commit on the base, and **every commit on it that isn't his is thrown away**."
        }
        Taint::Obsolete => {
            "**Close this PR anyway.** He closes it as no longer needed and leaves the branch, with the commits on it, for you to delete."
        }
    };
    format!(
        "{}{}@{head} -->\n> [!CAUTION]\n> **The Count smells garlic: this branch is tainted.** {why}\n> He has stopped updating, rebasing and closing this PR. Tick the box below to hand it to him, or leave it be. {also}\n\n- [ ] {tick} {}\n{}\n\n",
        markers::TAINTED,
        taint.code(),
        markers::TAKE_BACK,
        markers::TAINTED_END,
    )
}

/// A callout as his section of a body shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Shown {
    /// Why the branch is tainted.
    pub(crate) taint: Taint,
    /// The head the callout was written for.
    pub(crate) head: String,
    /// Whether its tick box is ticked.
    pub(crate) ticked: bool,
}

/// The callout his section of `body` shows: exactly one, whole, with a
/// reason this release knows. `None` when it shows none, or a callout that
/// is stray, doubled, broken or unknown, which the next write replaces.
pub(crate) fn shown(body: &str) -> Option<Shown> {
    let [open, close] = BLOCK.markers(body)[..] else {
        return None;
    };
    if close != markers::TAINTED_END {
        return None;
    }
    let (code, head) = opener(open)?;
    let section = markers::section(body)?;
    let boxes: Vec<bool> = markers::checkboxes(section)
        .into_iter()
        .filter(|(_, rest)| rest.ends_with(markers::TAKE_BACK))
        .map(|(ticked, _)| ticked)
        .collect();
    Some(Shown {
        taint: Taint::from_code(code)?,
        head: head.to_owned(),
        ticked: boxes == [true] && section.matches(markers::TAKE_BACK).count() == 1,
    })
}

/// The head a ticked box in `body` asks him to take the branch back over:
/// only a callout for someone else's commits or a rewritten history offers
/// that. An obsolete PR's box promises to keep the branch, so its tick
/// never rewrites one, whatever the plan later wants.
pub(crate) fn take_back(body: &str) -> Option<String> {
    ticked(body, |taint| taint != Taint::Obsolete)
}

/// The head a ticked box on an obsolete PR's callout asks him to close the
/// PR at, leaving the branch as it is.
pub(crate) fn close_anyway(body: &str) -> Option<String> {
    ticked(body, |taint| taint == Taint::Obsolete)
}

/// The head of the callout in `body` whose box is ticked, when its reason
/// passes `reason`.
fn ticked(body: &str, reason: impl Fn(Taint) -> bool) -> Option<String> {
    shown(body)
        .filter(|shown| shown.ticked && reason(shown.taint))
        .map(|shown| shown.head)
}

/// `body` showing the callout for `taint` on a branch at `head` at the top
/// of his section, any other callout or stray marker line of one replaced,
/// and everything else byte for byte as it was. `None` when the body
/// already shows the callout for that reason and head, has no section of
/// his, or would pass GitHub's limit.
pub(crate) fn with_callout(body: &str, taint: Taint, head: &str) -> Option<String> {
    if shown(body).is_some_and(|shown| shown.taint == taint && shown.head == head) {
        return None;
    }
    BLOCK.insert(&BLOCK.remove(body), &callout(taint, head))
}

/// `body` without any callout in his section; unchanged when it has none.
pub(crate) fn without_callout(body: &str) -> Cow<'_, str> {
    BLOCK.remove(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(section: &str) -> String {
        format!(
            "{section}{}{} -->\n",
            markers::OWNERSHIP,
            serde_json::json!({"version":1,"identity":"a".repeat(64),"update":"b".repeat(64)})
        )
    }

    /// `body` with the callout's tick box ticked.
    fn tick(body: &str) -> String {
        body.lines()
            .map(|line| {
                if line.ends_with(markers::TAKE_BACK) {
                    line.replacen("- [ ]", "- [x]", 1)
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    }

    #[test]
    fn the_callout_goes_up_once_changes_with_its_reason_and_comes_off_without_a_trace() {
        let section = owned(&format!("{}\n| Package |\n", markers::START));
        for (before, after) in [("", ""), ("Someone's note.\n\n", "\n\nA tool's footer.")] {
            for newline in ["\n", "\r\n"] {
                let lines = |text: &str| text.replace('\n', newline);
                let (before, after) = (lines(before), lines(after));
                let body = format!("{before}{}{after}", lines(&section));
                assert_eq!(shown(&body), None);
                let marked = with_callout(&body, Taint::Commits, "h1").unwrap();
                let seen = shown(&marked).unwrap();
                assert_eq!(
                    (seen.taint, seen.head.as_str(), seen.ticked),
                    (Taint::Commits, "h1", false)
                );
                assert!(marked.starts_with(&format!("{before}{}{newline}", markers::START)));
                assert!(marked.ends_with(&after));
                // Written once: the same reason and head ask for no write,
                // even when GitHub hands the body back with CRLF.
                assert_eq!(with_callout(&marked, Taint::Commits, "h1"), None);
                let crlf = marked.replace("\r\n", "\n").replace('\n', "\r\n");
                assert_eq!(with_callout(&crlf, Taint::Commits, "h1"), None);
                // Another reason or head replaces it, never doubles it.
                let rewritten = with_callout(&marked, Taint::Rewritten, "h1").unwrap();
                assert_eq!(shown(&rewritten).unwrap().taint, Taint::Rewritten);
                let moved = with_callout(&marked, Taint::Commits, "h2").unwrap();
                assert_eq!(shown(&moved).unwrap().head, "h2");
                assert_eq!(without_callout(&rewritten), body);
                assert_eq!(without_callout(&marked), body);
                assert!(matches!(without_callout(&body), Cow::Borrowed(_)));
            }
        }
        // No section of his, nothing to put it in.
        assert_eq!(with_callout("A human's PR.", Taint::Commits, "h1"), None);
    }

    #[test]
    fn a_tick_counts_for_the_head_it_was_made_on_and_comes_off_with_the_callout() {
        let body = owned(&format!("{}\n| Package |\n", markers::START));
        let marked = with_callout(&body, Taint::Commits, "h1").unwrap();
        assert_eq!(take_back(&marked), None);
        let ticked_body = tick(&marked);
        assert_eq!(take_back(&ticked_body).as_deref(), Some("h1"));
        assert_eq!(close_anyway(&ticked_body), None);
        // An obsolete PR's box closes it and never takes the branch back.
        let obsolete = tick(&with_callout(&body, Taint::Obsolete, "h1").unwrap());
        assert_eq!(close_anyway(&obsolete).as_deref(), Some("h1"));
        assert_eq!(take_back(&obsolete), None);
        // A ticked callout comes off whole, box and all.
        assert_eq!(without_callout(&ticked_body), body);
        // A new head clears the box.
        let moved = with_callout(&ticked_body, Taint::Commits, "h2").unwrap();
        assert_eq!(take_back(&moved), None);
        assert_eq!(shown(&moved).unwrap().head, "h2");
        // A second box, or a ticked box quoted outside his section, ticks
        // nothing.
        let doubled = ticked_body.replacen(
            &format!("{}\n", markers::TAINTED_END),
            &format!(
                "- [x] again {}\n{}\n",
                markers::TAKE_BACK,
                markers::TAINTED_END
            ),
            1,
        );
        assert_eq!(take_back(&doubled), None);
        let quoted = format!("- [x] {}\n\n{marked}", markers::TAKE_BACK);
        assert_eq!(take_back(&quoted), None);
        // A box ticked inside fenced code is no tick.
        let fenced = marked.replacen("- [ ]", "```\n- [x]", 1);
        assert_eq!(take_back(&fenced), None);
    }

    #[test]
    fn the_callout_and_the_banner_keep_out_of_each_others_way() {
        let body = owned(&format!("{}\n| Package |\n", markers::START));
        let bannered = super::super::banner::with_banner(
            &body,
            &super::super::banner::banner(super::super::banner::Rebuild::Recheck, "main"),
        )
        .unwrap();
        let both = with_callout(&bannered, Taint::Obsolete, "h1").unwrap();
        assert_eq!(shown(&both).unwrap().taint, Taint::Obsolete);
        assert!(super::super::banner::shown(&both));
        let unbannered = super::super::banner::without_banner(&both);
        assert_eq!(shown(&unbannered).unwrap().taint, Taint::Obsolete);
        assert_eq!(without_callout(&unbannered), body);
    }

    #[test]
    fn a_broken_or_unknown_callout_is_replaced_whole() {
        let body = owned(&format!("{}\n| Package |\n", markers::START));
        let one = callout(Taint::Commits, "h1");
        for broken in [
            // Doubled.
            owned(&format!("{}\n{one}{one}| Package |\n", markers::START)),
            // Missing its closing line.
            owned(&format!(
                "{}\n{}commits@h1 -->\n> edited\n| Package |\n",
                markers::START,
                markers::TAINTED
            )),
            // A reason from a later release.
            owned(&format!(
                "{}\n{}\n| Package |\n",
                markers::START,
                one.replace("tainted:commits", "tainted:someday")
                    .trim_end_matches('\n')
            )),
        ] {
            assert_eq!(shown(&broken), None, "{broken}");
            let fixed = with_callout(&broken, Taint::Commits, "h1").unwrap();
            assert_eq!(shown(&fixed).unwrap().taint, Taint::Commits, "{fixed}");
            assert!(!without_callout(&fixed).contains(markers::TAINTED));
            assert!(!without_callout(&fixed).contains(markers::TAKE_BACK));
        }
        // A callout quoted outside his section is not his.
        let quoted = format!("{one}{body}");
        assert_eq!(shown(&quoted), None);
        assert_eq!(without_callout(&quoted), quoted);
    }
}
