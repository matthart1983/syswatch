//! File names as text for a person to read.
//!
//! The reports and the startup messages go straight to stdout and stderr,
//! past the scrubbing a `Snapshot` gets on its way to the screen, and a file
//! name may hold any byte but NUL and `/`. Here a path is rendered with its
//! control, C1 and bidi characters replaced, by the same rule as the ingest
//! scrubber in `collect::sanitize`. The result is for messages only: it is
//! not a name the file can be opened by. `--json` output keeps the name as
//! it is, since JSON escapes it.

use std::path::Path;

use crate::collect::sanitize::scrub_snapshot;
use crate::collect::Snapshot;

/// `text` with every character the ingest scrubber rejects replaced. It is
/// the same whether or not the output is a terminal, so a pipe or a log
/// file gets the clean text too.
pub fn display_text(text: &str) -> String {
    // The scrubber's entry point takes a snapshot, so the text rides
    // through it in a string field of an empty one.
    let mut carrier = Snapshot::default();
    carrier.host.hostname = text.to_owned();
    scrub_snapshot(&mut carrier);
    carrier.host.hostname
}

/// `path` for a message. Bytes that are not UTF-8 show as U+FFFD first, as
/// `Path::display` has them.
pub fn display_path(path: &Path) -> String {
    display_text(&path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_are_unchanged() {
        assert_eq!(
            display_path(Path::new("/var/tmp/run 1/été.swr")),
            "/var/tmp/run 1/été.swr"
        );
    }

    #[test]
    fn esc_and_bel_are_replaced() {
        let shown = display_path(Path::new("x\x1b]0;T\x07.swr"));
        assert_eq!(shown, "x·]0;T·.swr");
    }

    #[test]
    fn newline_tab_and_del_are_replaced() {
        assert_eq!(display_text("a\nb\tc\rd\x7fe"), "a·b·c·d·e");
    }

    #[test]
    fn c1_controls_are_replaced() {
        // U+009B is the one-character form of ESC [.
        assert_eq!(display_text("a\u{9b}31mb\u{85}c"), "a·31mb·c");
    }

    #[test]
    fn bidi_overrides_are_replaced() {
        assert_eq!(display_text("a\u{202e}b\u{2066}c\u{200f}d"), "a·b·c·d");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_have_no_control_characters() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let shown = display_path(Path::new(OsStr::from_bytes(b"a\xff\x1b[2Jb")));
        assert_eq!(shown, "a\u{fffd}·[2Jb");
    }
}
