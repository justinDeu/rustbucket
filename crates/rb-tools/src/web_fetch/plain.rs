//! The page text without a converter: what `web_fetch` returns when the
//! helper process that converts pages is missing or dies.
//!
//! One pass over the markup, left to right. It keeps text, drops tags,
//! comments, scripts and styles, decodes the entities pages use most, and
//! separates blocks with line breaks. It builds no tree and never looks back
//! at what it passed, so its time is linear in the input and its memory is the
//! output, which is never longer than the input and never longer than `max`.
//! That is the point: it cannot be made slow or large by the shape of a page,
//! which a converter that builds a tree and prefixes every line of every
//! nested quote can.

/// The text of `html`, at most `max` bytes. The scan stops once the output
/// is full.
pub fn extract(html: &str, max: usize) -> String {
    let bytes = html.as_bytes();
    let mut out = Out::new(max.min(html.len()), max);
    let mut at = 0;
    while at < bytes.len() && !out.full() {
        match bytes[at] {
            b'<' => at = tag(html, at, &mut out),
            b'&' => at = entity(html, at, &mut out),
            _ => {
                // The text up to the next byte that can start markup. Both
                // are ASCII, so the run ends on a character boundary.
                let end = bytes[at..]
                    .iter()
                    .position(|&b| b == b'<' || b == b'&')
                    .map_or(bytes.len(), |n| at + n);
                for ch in html[at..end].chars() {
                    out.text(ch);
                }
                at = end;
            }
        }
    }
    out.finish()
}

/// The text so far, with the whitespace that is waiting to be written.
struct Out {
    text: String,
    max: usize,
    /// A gap between two words that has not been written yet.
    space: bool,
    /// Line breaks that have not been written yet, at most two.
    breaks: u8,
}

impl Out {
    fn new(capacity: usize, max: usize) -> Self {
        Self {
            text: String::with_capacity(capacity),
            max,
            space: false,
            breaks: 0,
        }
    }

    fn full(&self) -> bool {
        self.text.len() >= self.max
    }

    /// One character of page text. Whitespace of any kind is a gap, and gaps
    /// collapse.
    fn text(&mut self, ch: char) {
        if ch.is_whitespace() {
            self.space = true;
            return;
        }
        let lead = match (self.text.is_empty(), self.breaks, self.space) {
            (true, ..) => 0,
            (false, breaks, _) if breaks > 0 => usize::from(breaks),
            (false, _, space) => usize::from(space),
        };
        if self.text.len() + lead + ch.len_utf8() > self.max {
            // Nothing more fits. Fill the count so the scan stops.
            self.max = self.text.len();
            return;
        }
        match (lead, self.breaks) {
            (0, _) => {}
            (_, 0) => self.text.push(' '),
            (_, breaks) => (0..breaks).for_each(|_| self.text.push('\n')),
        }
        self.breaks = 0;
        self.space = false;
        self.text.push(ch);
    }

    /// A block boundary: `lines` line breaks between what came before and
    /// what comes next, 1 for a line and 2 for a paragraph.
    fn block(&mut self, lines: u8) {
        self.breaks = self.breaks.max(lines);
    }

    fn gap(&mut self) {
        self.space = true;
    }

    fn finish(self) -> String {
        self.text
    }
}

/// Read the markup that starts at `html[at]`, which is `<`, and return where
/// the scan goes on.
fn tag(html: &str, at: usize, out: &mut Out) -> usize {
    let bytes = html.as_bytes();
    let rest = &html[at..];
    if let Some(comment) = rest.strip_prefix("<!--") {
        return comment
            .find("-->")
            .map_or(bytes.len(), |end| at + 4 + end + 3);
    }
    let Some(&next) = bytes.get(at + 1) else {
        out.text('<');
        return at + 1;
    };
    if next == b'!' || next == b'?' {
        // A doctype, a processing instruction or a CDATA section: no text.
        return rest.find('>').map_or(bytes.len(), |end| at + end + 1);
    }
    let closing = next == b'/';
    let name_at = at + 1 + usize::from(closing);
    if !bytes.get(name_at).is_some_and(u8::is_ascii_alphabetic) {
        // `a < b`: a bracket that opens nothing.
        out.text('<');
        return at + 1;
    }
    let name_end = bytes[name_at..]
        .iter()
        .position(|&b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
        .map_or(bytes.len(), |n| name_at + n);
    let name = &bytes[name_at..name_end];
    let after = end_of_tag(bytes, name_end);
    classify(name, out);
    if !closing && (name.eq_ignore_ascii_case(b"script") || name.eq_ignore_ascii_case(b"style")) {
        return skip_raw_text(html, after, name);
    }
    after
}

/// Where a tag ends: just past its `>`, or the end of the input. A `>` inside
/// a quoted attribute value does not end it.
fn end_of_tag(bytes: &[u8], from: usize) -> usize {
    let mut quote = None;
    // The last byte that was not whitespace: a quote opens a value only
    // after `=`, so `<p don't>` is not a quoted value.
    let mut last = 0u8;
    for (i, &b) in bytes.iter().enumerate().skip(from) {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                    last = b;
                }
            }
            None => {
                if b == b'>' {
                    return i + 1;
                }
                if (b == b'"' || b == b'\'') && last == b'=' {
                    quote = Some(b);
                }
                if !b.is_ascii_whitespace() {
                    last = b;
                }
            }
        }
    }
    bytes.len()
}

/// Where the end tag of a `<script>` or `<style>` that starts the scan at
/// `from` begins, or the end of the input when the page never closes it. The
/// end tag itself is left for the main scan.
fn skip_raw_text(html: &str, from: usize, name: &[u8]) -> usize {
    let bytes = html.as_bytes();
    let mut at = from;
    while let Some(found) = html[at..].find("</") {
        let start = at + found;
        let candidate = &bytes[start + 2..];
        if candidate.len() >= name.len()
            && candidate[..name.len()].eq_ignore_ascii_case(name)
            && candidate
                .get(name.len())
                .is_none_or(|&b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
        {
            return start;
        }
        at = start + 2;
    }
    bytes.len()
}

/// What a tag does to the text around it.
fn classify(name: &[u8], out: &mut Out) {
    // The longest name that matters is `blockquote`.
    let mut lower = [0u8; 16];
    if name.len() > lower.len() {
        return;
    }
    for (slot, b) in lower.iter_mut().zip(name) {
        *slot = b.to_ascii_lowercase();
    }
    match &lower[..name.len()] {
        b"p" | b"h1" | b"h2" | b"h3" | b"h4" | b"h5" | b"h6" | b"ul" | b"ol" | b"dl" | b"table"
        | b"blockquote" | b"pre" | b"section" | b"article" | b"header" | b"footer" | b"nav"
        | b"aside" | b"main" | b"figure" | b"form" | b"fieldset" | b"hr" | b"body" | b"title" => {
            out.block(2);
        }
        b"br" | b"li" | b"tr" | b"div" | b"dt" | b"dd" | b"caption" | b"option" | b"figcaption"
        | b"summary" | b"details" | b"address" | b"center" | b"legend" => out.block(1),
        b"td" | b"th" => out.gap(),
        _ => {}
    }
}

/// Read the entity that may start at `html[at]`, which is `&`, and return
/// where the scan goes on. Text that is not an entity stays as written.
fn entity(html: &str, at: usize, out: &mut Out) -> usize {
    // The longest entity this decodes is `&#x10FFFF;`.
    const LONGEST: usize = 10;
    let bytes = html.as_bytes();
    let window = &bytes[at + 1..bytes.len().min(at + 1 + LONGEST)];
    let decoded = window.iter().position(|&b| b == b';').and_then(|end| {
        let name = &html[at + 1..at + 1 + end];
        let ch = match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => ' ',
            _ => numeric(name)?,
        };
        Some((ch, at + 1 + end + 1))
    });
    match decoded {
        Some((ch, next)) => {
            out.text(ch);
            next
        }
        None => {
            out.text('&');
            at + 1
        }
    }
}

/// The character of `#65` or `#x41`.
fn numeric(name: &str) -> Option<char> {
    let digits = name.strip_prefix('#')?;
    let code = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse().ok()?,
    };
    Some(
        char::from_u32(code)
            .filter(|&c| c != '\0')
            .unwrap_or('\u{fffd}'),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const BIG: usize = 1 << 30;

    fn text(html: &str) -> String {
        extract(html, BIG)
    }

    #[test]
    fn tags_scripts_styles_and_comments_are_dropped_and_text_is_kept() {
        let html = "<html><head><title>Guide</title><style>.x { color: red }</style>\
            <script>if (a < b) { track('</p>') }</script></head>\
            <body><!-- note --><h1>Install</h1><p>Run <code>make</code> and <a href=\"/x\">read on</a>.</p>\
            <ul><li>one</li><li>two</li></ul></body></html>";
        assert_eq!(
            text(html),
            "Guide\n\nInstall\n\nRun make and read on.\n\none\ntwo"
        );
    }

    #[test]
    fn inline_tags_join_their_neighbors_and_blocks_do_not() {
        assert_eq!(text("a<b>b</b>c <i>d</i>"), "abc d");
        assert_eq!(text("<div>a</div><div>b</div>"), "a\nb");
        assert_eq!(text("<p>a</p><p>b</p>"), "a\n\nb");
        assert_eq!(text("a<br>b<BR/>c"), "a\nb\nc");
        assert_eq!(
            text("<table><tr><th>a</th><th>b</th></tr><tr><td>1</td><td>2</td></tr></table>"),
            "a b\n1 2"
        );
    }

    #[test]
    fn whitespace_collapses_and_the_ends_are_trimmed() {
        assert_eq!(text("  \n\t a \n\n  b  "), "a b");
        assert_eq!(text("<p>\n  a\n</p>\n\n\n<p>  b  </p>"), "a\n\nb");
    }

    #[test]
    fn entities_decode_and_unknown_ones_stay() {
        assert_eq!(
            text("a &amp; b &lt;c&gt; &quot;d&quot; &#65;&#x42; e&nbsp;f"),
            "a & b <c> \"d\" AB e f"
        );
        assert_eq!(
            text("&unknown; & &#0; &#xD800; &"),
            "&unknown; & \u{fffd} \u{fffd} &"
        );
        assert_eq!(text("AT&T and a&b"), "AT&T and a&b");
    }

    #[test]
    fn a_bracket_that_opens_nothing_is_text() {
        assert_eq!(text("1 < 2 and 3 <4 and <"), "1 < 2 and 3 <4 and <");
    }

    #[test]
    fn a_quoted_attribute_may_hold_a_bracket() {
        assert_eq!(text("<a title=\"x > y\" href='>'>link</a>"), "link");
        assert_eq!(text("<p don't>text</p>"), "text");
    }

    #[test]
    fn markup_that_never_ends_drops_the_rest_and_keeps_what_came_before() {
        assert_eq!(text("before <script>never closed"), "before");
        assert_eq!(text("before <style>a{}</styled> still style"), "before");
        assert_eq!(text("before <!-- never closed"), "before");
        assert_eq!(text("before <a href=\"never closed"), "before");
        assert_eq!(text("before <a"), "before");
        assert_eq!(text("before <!doctype"), "before");
    }

    #[test]
    fn script_and_style_end_at_their_own_end_tag_in_any_case() {
        assert_eq!(text("a<SCRIPT>x</p></style></script >b"), "ab");
        assert_eq!(text("a<style>x</script></STYLE>b"), "ab");
    }

    #[test]
    fn non_ascii_text_survives() {
        assert_eq!(text("<p>café 😀 日本</p>"), "café 😀 日本");
    }

    #[test]
    fn the_output_stops_at_the_limit_on_a_character() {
        let html = "<p>é</p>".repeat(1000);
        let out = extract(&html, 101);
        assert!(out.len() <= 101, "{}", out.len());
        assert!(out.starts_with("é\n\né"));
        assert_eq!(extract("", 10), "");
        assert_eq!(extract("abc", 0), "");
    }

    /// Pages built to make a scanner that rescans or backtracks take time
    /// quadratic in their size, at the size of the largest page the tool
    /// reads. Each ends in text that the scan reaches, or in an unfinished
    /// construct that swallows the rest.
    fn hostile(size: usize) -> Vec<(&'static str, String)> {
        let fill = |unit: &str| unit.repeat(size / unit.len());
        vec![
            ("open brackets", fill("<")),
            ("open tags", fill("<a ")),
            ("attributes", fill("<a b=\"c\" ")),
            ("unclosed quote", format!("<a b=\"{}", fill("<a b=\""))),
            (
                "unclosed script",
                format!("<script>{}", fill("</scrip </ <")),
            ),
            ("script ends", fill("<script>x</script>")),
            ("unclosed comment", format!("<!--{}", fill("<!-- --"))),
            ("many comments", fill("<!---->")),
            ("ampersands", fill("&")),
            ("long entities", fill("&abcdefghijkl")),
            ("entities", fill("&amp;&#65;&lt;")),
            ("end tags", fill("</p>")),
            ("deep tags", fill("<div>")),
            ("text", fill("word ")),
            ("whitespace", fill("  \n ")),
            ("unicode", fill("é😀")),
            ("blocks", fill("<p></p>")),
        ]
    }

    #[test]
    fn a_ten_megabyte_page_takes_time_in_proportion_to_its_size() {
        // A pass that rescans takes hours at this size, so the scan runs
        // on a thread the test stops waiting for. The deadline is far above
        // what a linear pass takes, in a debug build too.
        const SIZE: usize = 10 * 1024 * 1024;
        const DEADLINE: Duration = Duration::from_secs(30);
        for (name, html) in hostile(SIZE) {
            let len = html.len();
            let (done, result) = std::sync::mpsc::channel();
            let started = Instant::now();
            std::thread::spawn(move || {
                let _ = done.send(extract(&html, 1024 * 1024));
            });
            let out = result
                .recv_timeout(DEADLINE)
                .unwrap_or_else(|_| panic!("{name}: no result in {DEADLINE:?}"));
            assert!(out.len() <= len, "{name}");
            assert!(out.len() <= 1024 * 1024, "{name}");
            eprintln!("{name}: {:?}, {} bytes", started.elapsed(), out.len());
        }
    }
}
