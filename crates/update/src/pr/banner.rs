//! The banner at the top of the Count's section while he rebuilds a branch
//! where the wait is real: a ticked re-check box, or a rebuild that
//! regenerates lockfiles. The rewrite that ends the rebuild drops it, and
//! any body still carrying one is rewritten, so a run that stopped
//! mid-rebuild never leaves it behind.
use super::block::Block;
use crate::markers;
use std::borrow::Cow;

/// Why the Count is rebuilding, which picks the banner's wording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rebuild {
    /// Someone ticked the PR's re-check box.
    Recheck,
    /// The rebuild regenerates lockfiles with the real tools.
    Lockfiles,
}

/// The banner image, pinned to the release tag of the running build so a
/// PR written by an older release keeps showing the image it was written
/// with.
pub(crate) const IMAGE: &str = concat!(
    "https://raw.githubusercontent.com/sweepies/count-patchula/v",
    env!("PATCHULA_VERSION"),
    "/assets/rebasing.svg"
);

/// The banner for `rebuild` on a branch based on `base`: a note alert of
/// three quoted lines between the marker lines, ending in a blank line so
/// the section's own text follows as its own block.
pub(crate) fn banner(rebuild: Rebuild, base: &str) -> String {
    let base = crate::text::code(patchula_datasource::upstream::truncate(base, 240));
    let doing = match rebuild {
        Rebuild::Recheck => format!("Re-checking against {base}."),
        Rebuild::Lockfiles => format!("Rebuilding on {base} and regenerating its lockfiles."),
    };
    format!(
        "{}\n> [!NOTE]\n> <img src=\"{IMAGE}\" alt=\"🦷 rebasing…\" width=\"80\" height=\"32\"> **The Count is sinking his teeth into this branch.**\n> {doing} Hold off merging until this is done.\n{}\n\n",
        markers::REBASING,
        markers::REBASING_END,
    )
}

/// The banner's marker lines.
const BLOCK: Block = Block {
    opens,
    close: markers::REBASING_END,
    inner: super::block::quoted,
};

/// Whether `line` opens a banner.
fn opens(line: &str) -> bool {
    line == markers::REBASING
}

/// Whether his section of `body` carries a banner, or a stray line of one:
/// a whole line equal to either marker, CRLF or not.
pub(crate) fn shown(body: &str) -> bool {
    BLOCK.shown(body)
}

/// `body` with `banner` at the top of his section, right after the start
/// marker's line, and everything else byte for byte as it was. `None` when
/// the body has no section of his, already shows a banner, or would pass
/// GitHub's limit with it.
pub(crate) fn with_banner(body: &str, banner: &str) -> Option<String> {
    if shown(body) {
        return None;
    }
    BLOCK.insert(body, banner)
}

/// `body` without any banner in his section; unchanged when it has none.
/// See [`Block::remove`].
pub(crate) fn without_banner(body: &str) -> Cow<'_, str> {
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
    fn the_banner_sits_at_the_top_of_his_section_and_comes_off_without_a_trace() {
        let section = owned(&format!("{}\n| Package |\n", markers::START));
        for (before, after) in [("", ""), ("Someone's note.\n\n", "\n\nA tool's footer.")] {
            let body = format!("{before}{section}{after}");
            let banner = banner(Rebuild::Recheck, "main");
            let shown_body = with_banner(&body, &banner).unwrap();
            assert!(shown(&shown_body));
            assert!(
                shown_body.starts_with(&format!(
                    "{before}{}\n{}\n",
                    markers::START,
                    markers::REBASING
                )),
                "{shown_body}"
            );
            assert!(shown_body.ends_with(after));
            // Never twice.
            assert_eq!(with_banner(&shown_body, &banner), None);
            assert_eq!(without_banner(&shown_body), body);
            assert!(matches!(without_banner(&body), Cow::Borrowed(_)));
        }
        // A body from before the start marker existed is his from byte 0.
        let legacy = owned("| Package |\n");
        let shown_body = with_banner(&legacy, &banner(Rebuild::Lockfiles, "main")).unwrap();
        assert!(shown_body.starts_with(markers::REBASING));
        assert_eq!(without_banner(&shown_body), legacy);
        // No section of his, nothing to put it in.
        assert_eq!(with_banner("A human's PR.", "x"), None);
    }

    #[test]
    fn a_banner_quoted_outside_his_section_is_not_his() {
        let quoted = format!(
            "{}\n> quoted\n{}\n\n",
            markers::REBASING,
            markers::REBASING_END
        );
        let body = format!(
            "{quoted}{}",
            owned(&format!("{}\n| Package |\n", markers::START))
        );
        assert!(!shown(&body));
        assert_eq!(without_banner(&body), body);
        assert!(with_banner(&body, &banner(Rebuild::Recheck, "main")).is_some());
    }

    #[test]
    fn a_banner_missing_its_closing_line_still_comes_off() {
        let body = owned(&format!(
            "{}\n{}\n> edited\n| Package |\n",
            markers::START,
            markers::REBASING
        ));
        let cleared = without_banner(&body);
        assert!(!shown(&cleared));
        assert!(cleared.contains("> edited\n| Package |"));
    }

    #[test]
    fn crlf_bodies_take_and_lose_the_banner_without_a_trace() {
        for section in [
            format!("{}\r\n| Package |\r\n", markers::START),
            format!("{}\n| Package |\n", markers::START),
        ] {
            let body = format!("A note.\r\n\r\n{}\r\nA footer.", owned(&section));
            let shown_body = with_banner(&body, &banner(Rebuild::Recheck, "main")).unwrap();
            let crlf = section.contains('\r');
            assert!(
                shown_body.contains(&if crlf {
                    format!("{}\r\n{}\r\n", markers::START, markers::REBASING)
                } else {
                    format!("{}\n{}\n", markers::START, markers::REBASING)
                }),
                "{shown_body:?}"
            );
            assert!(shown(&shown_body));
            assert_eq!(without_banner(&shown_body), body);
        }
        // GitHub turning an LF banner into CRLF still lets it come off.
        let body = owned(&format!("{}\n| Package |\n", markers::START));
        let crlf = with_banner(&body, &banner(Rebuild::Lockfiles, "main"))
            .unwrap()
            .replace('\n', "\r\n");
        assert_eq!(without_banner(&crlf), body.replace('\n', "\r\n"));
    }

    #[test]
    fn the_banner_opens_its_own_line_even_when_the_start_marker_lost_its_line_break() {
        let glued = owned(&format!("{}| Package |\n", markers::START));
        let shown_body = with_banner(&glued, &banner(Rebuild::Recheck, "main")).unwrap();
        assert!(
            shown_body.starts_with(&format!("{}\n{}\n", markers::START, markers::REBASING)),
            "{shown_body}"
        );
        assert!(shown(&shown_body));
        let cleared = without_banner(&shown_body);
        assert!(!shown(&cleared) && !cleared.contains("sinking his teeth"));
        assert_eq!(
            cleared,
            owned(&format!("{}\n| Package |\n", markers::START))
        );
        // Once on its own line, the start marker round-trips exactly.
        let again = with_banner(&cleared, &banner(Rebuild::Recheck, "main")).unwrap();
        assert_eq!(without_banner(&again), cleared);
    }

    #[test]
    fn every_banner_comes_off_and_stray_markers_never_take_text_with_them() {
        let one = banner(Rebuild::Recheck, "main");
        let body = owned(&format!("{}\n{one}{one}| Package |\n", markers::START));
        let cleared = without_banner(&body);
        assert!(!shown(&cleared), "{cleared}");
        assert_eq!(
            cleared,
            owned(&format!("{}\n| Package |\n", markers::START))
        );
        // Markers quoted around his table: only the marker lines go.
        let quoted = owned(&format!(
            "{}\n{}\n| Package |\n<!-- patchula-content:x -->\n{}\n",
            markers::START,
            markers::REBASING,
            markers::REBASING_END
        ));
        let cleared = without_banner(&quoted);
        assert!(!shown(&cleared));
        assert!(cleared.contains("| Package |\n<!-- patchula-content:x -->\n"));
        // A marker inside a line of prose is no banner at all.
        let prose = owned(&format!(
            "{}\nSee `{}` in the docs.\n",
            markers::START,
            markers::REBASING
        ));
        assert!(!shown(&prose));
        assert!(matches!(without_banner(&prose), Cow::Borrowed(_)));
    }

    #[test]
    fn a_branch_name_cannot_break_out_of_the_banner() {
        for rebuild in [Rebuild::Recheck, Rebuild::Lockfiles] {
            let text = banner(rebuild, "a`b-->");
            assert!(text.contains("``a`b--\u{200b}>``"), "{text}");
            assert!(!text.contains(markers::RECHECK) && !text.contains("- [x]"));
        }
    }
}
