//! The callout at the top of the Count's section of a PR whose branch is
//! tainted: someone else's commits are on it, or its history was replaced
//! so he cannot recognise it as his. He stops updating, rebasing and
//! closing it, and says so here once. The marker line records why, so a
//! later run writes the body again only when the reason changes. Every body
//! he renders afresh, reuses or closes drops the callout, so it comes down
//! with the first write after the branch is his again.
use super::block::Block;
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
};

/// Whether `line` opens a callout.
fn opens(line: &str) -> bool {
    opener(line).is_some()
}

/// The code an opening marker line records, known or not.
fn opener(line: &str) -> Option<&str> {
    line.strip_prefix(markers::TAINTED)?.strip_suffix(" -->")
}

/// The callout for `taint`: a caution alert between the marker lines,
/// ending in a blank line so the section's own text follows as its own
/// block.
pub(crate) fn callout(taint: Taint) -> String {
    let why = match taint {
        Taint::Commits => "Someone else's commits have found their way onto it.",
        Taint::Rewritten => "Its history was rewritten, and he no longer recognises it as his own.",
        Taint::Obsolete => {
            "It holds history that isn't his. The update is no longer needed, but he won't close what isn't wholly his."
        }
    };
    let back = match taint {
        Taint::Commits => {
            "To hand it back, remove the commits that aren't his. Or close this PR (deleting the branch closes it too) and he'll leave this update be."
        }
        Taint::Rewritten => {
            "To hand it back, reset the branch to his last commit. Or close this PR (deleting the branch closes it too) and he'll leave this update be."
        }
        Taint::Obsolete => {
            "Remove what isn't his and he'll close it himself, or close it yourself."
        }
    };
    format!(
        "{}{} -->\n> [!CAUTION]\n> **The Count smells garlic: this branch is tainted.** {why}\n> He has stopped updating, rebasing and closing this PR. {back}\n{}\n\n",
        markers::TAINTED,
        taint.code(),
        markers::TAINTED_END,
    )
}

/// The taint his section of `body` shows: exactly one callout, whole, with
/// a reason this release knows. `None` when it shows none, or a callout
/// that is stray, doubled, broken or unknown, which the next write
/// replaces.
pub(crate) fn shown(body: &str) -> Option<Taint> {
    match BLOCK.markers(body).as_slice() {
        [open, close] if *close == markers::TAINTED_END => opener(open).and_then(Taint::from_code),
        _ => None,
    }
}

/// `body` showing the callout for `taint` at the top of his section, any
/// other callout or stray marker line of one replaced, and everything else
/// byte for byte as it was. `None` when the body already shows exactly
/// that callout, has no section of his, or would pass GitHub's limit.
pub(crate) fn with_callout(body: &str, taint: Taint) -> Option<String> {
    if shown(body) == Some(taint) {
        return None;
    }
    BLOCK.insert(&BLOCK.remove(body), &callout(taint))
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

    #[test]
    fn the_callout_goes_up_once_changes_with_its_reason_and_comes_off_without_a_trace() {
        let section = owned(&format!("{}\n| Package |\n", markers::START));
        for (before, after) in [("", ""), ("Someone's note.\n\n", "\n\nA tool's footer.")] {
            for newline in ["\n", "\r\n"] {
                let lines = |text: &str| text.replace('\n', newline);
                let (before, after) = (lines(before), lines(after));
                let body = format!("{before}{}{after}", lines(&section));
                assert_eq!(shown(&body), None);
                let marked = with_callout(&body, Taint::Commits).unwrap();
                assert_eq!(shown(&marked), Some(Taint::Commits));
                assert!(marked.starts_with(&format!("{before}{}{newline}", markers::START)));
                assert!(marked.ends_with(&after));
                // Written once: the same reason asks for no write, even
                // when GitHub hands the body back with CRLF.
                assert_eq!(with_callout(&marked, Taint::Commits), None);
                let crlf = marked.replace("\r\n", "\n").replace('\n', "\r\n");
                assert_eq!(with_callout(&crlf, Taint::Commits), None);
                // Another reason replaces it, never doubles it.
                let rewritten = with_callout(&marked, Taint::Rewritten).unwrap();
                assert_eq!(shown(&rewritten), Some(Taint::Rewritten));
                assert_eq!(without_callout(&rewritten), body);
                assert_eq!(without_callout(&marked), body);
                assert!(matches!(without_callout(&body), Cow::Borrowed(_)));
            }
        }
        // No section of his, nothing to put it in.
        assert_eq!(with_callout("A human's PR.", Taint::Commits), None);
    }

    #[test]
    fn the_callout_and_the_banner_keep_out_of_each_others_way() {
        let body = owned(&format!("{}\n| Package |\n", markers::START));
        let bannered = super::super::banner::with_banner(
            &body,
            &super::super::banner::banner(super::super::banner::Rebuild::Recheck, "main"),
        )
        .unwrap();
        let both = with_callout(&bannered, Taint::Obsolete).unwrap();
        assert_eq!(shown(&both), Some(Taint::Obsolete));
        assert!(super::super::banner::shown(&both));
        let unbannered = super::super::banner::without_banner(&both);
        assert_eq!(shown(&unbannered), Some(Taint::Obsolete));
        assert_eq!(without_callout(&unbannered), body);
    }

    #[test]
    fn a_broken_or_unknown_callout_is_replaced_whole() {
        let body = owned(&format!("{}\n| Package |\n", markers::START));
        let one = callout(Taint::Commits);
        for broken in [
            // Doubled.
            owned(&format!("{}\n{one}{one}| Package |\n", markers::START)),
            // Missing its closing line.
            owned(&format!(
                "{}\n{}commits -->\n> edited\n| Package |\n",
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
            let fixed = with_callout(&broken, Taint::Commits).unwrap();
            assert_eq!(shown(&fixed), Some(Taint::Commits), "{fixed}");
            assert!(!without_callout(&fixed).contains(markers::TAINTED));
        }
        // A callout quoted outside his section is not his.
        let quoted = format!("{one}{body}");
        assert_eq!(shown(&quoted), None);
        assert_eq!(without_callout(&quoted), quoted);
    }
}
