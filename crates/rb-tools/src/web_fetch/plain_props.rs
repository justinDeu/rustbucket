//! Property tests for the plain-text fallback of `web_fetch`. It reads pages
//! from anywhere, so it must survive any bytes that are text and never grow
//! them.

use super::plain::extract;
use proptest::prelude::*;

/// Pieces of markup, broken and whole: tags, comments, raw-text elements,
/// entities of every length and kind, quotes, and whitespace in several
/// widths.
fn piece() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "<",
        ">",
        "</",
        "/>",
        "<p>",
        "</p>",
        "<br/>",
        "<td>",
        "<div>",
        "<pre>",
        "<a href=\"",
        "<a href='>'",
        "=",
        "\"",
        "'",
        "<!--",
        "-->",
        "<!doctype html>",
        "<?xml",
        "<![CDATA[",
        "<script>",
        "</script>",
        "</scrip",
        "<style>",
        "</style>",
        "&",
        "&amp;",
        "&lt;",
        "&nbsp;",
        "&#",
        "&#65;",
        "&#x1F980;",
        "&#x0;",
        "&#xD800;",
        "&#99999999999;",
        "&bogus;",
        ";",
        " ",
        "\n",
        "\t",
        "\u{a0}",
        "\u{3000}",
        "\u{85}",
        "a",
        "word",
        "é",
        "日本",
        "😀",
        "\u{feff}",
        "\0",
    ])
}

fn markup() -> impl Strategy<Value = String> {
    prop::collection::vec(piece(), 0..60).prop_map(|pieces| pieces.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Whatever the page and the limit, the scan ends without a panic, its
    /// text is no longer than the page or the limit, and its whitespace is
    /// tidy.
    #[test]
    fn extract_never_panics_and_never_grows_the_text(
        html in prop_oneof![markup(), any::<String>()],
        max in prop_oneof![0usize..40, 0usize..400, Just(usize::MAX)],
    ) {
        let text = extract(&html, max);
        prop_assert!(text.len() <= html.len(), "{} bytes from {}", text.len(), html.len());
        prop_assert!(text.len() <= max, "{} bytes over the limit {}", text.len(), max);
        // Gaps collapse to a space or at most one blank line, and the ends are
        // trimmed.
        prop_assert_eq!(text.trim(), text.as_str());
        prop_assert!(!text.contains("\n\n\n"), "{text:?}");
    }
}
