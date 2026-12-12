//! Lay the statusline's three groups out on one line of a known width.
//!
//! The left group sits at the left edge, the right group at the right edge
//! and the center group right after the left one. It does not move with the
//! words it holds (`idle`, `thinking`) or with the width of the right group,
//! so the line stays still while a turn runs. When the line is too
//! narrow, segments drop in this order: the right group's first segments
//! (down to its last one), then the center group, then the left group's
//! last. The center holds the activity and error text, so it outlasts the
//! right group's context. A composition puts what matters most at the left
//! edge and the far right.

use unicode_width::UnicodeWidthStr;

/// Fewest cells between two groups.
const GAP: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Seg {
    /// The segment's id, the key its `ui.statusline.seg.<id>` base group
    /// and its `segments` option overrides are read by.
    pub id: String,
    pub text: String,
    pub style: Option<String>,
    /// Parts with their own styles, when the segment has several. `text` is
    /// their sum and sets the width.
    pub parts: Vec<Piece>,
    /// Smaller forms of the segment, each smaller than the one before. A line
    /// too narrow for the segment takes them in turn before it drops it.
    pub forms: Vec<Seg>,
    /// Ids of segments the line drops before this one, though they stand
    /// before it in its group.
    pub outlasts: Vec<String>,
}

impl Seg {
    /// Take the next smaller form in the segment's place. `false` when there
    /// is none.
    fn shrink(&mut self) -> bool {
        if self.forms.is_empty() {
            return false;
        }
        let mut next = self.forms.remove(0);
        next.forms = std::mem::take(&mut self.forms);
        *self = next;
        true
    }

    /// The segment's last piece, the one a separator after it leans on.
    fn last(&self) -> Piece {
        self.parts.last().cloned().unwrap_or_else(|| Piece {
            text: self.text.clone(),
            style: self.style.clone(),
            fg: None,
            bg: None,
        })
    }

    /// The segment's first piece, the one a separator before it leans on.
    fn first(&self) -> Piece {
        self.parts.first().cloned().unwrap_or_else(|| Piece {
            text: self.text.clone(),
            style: self.style.clone(),
            fg: None,
            bg: None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Piece {
    pub text: String,
    pub style: Option<String>,
    /// Color words painted over the style. The powerline separators carry
    /// them; every other piece leaves them unset.
    pub fg: Option<String>,
    pub bg: Option<String>,
}

impl Piece {
    fn plain(text: impl Into<String>, style: Option<&str>) -> Self {
        Self {
            text: text.into(),
            style: style.map(str::to_string),
            fg: None,
            bg: None,
        }
    }
}

/// How the gaps of one line look: the text separator, the powerline glyphs
/// that replace it and the blank cells at each end.
#[derive(Clone, Debug)]
pub(super) struct LineStyle {
    /// The text between two segments of one group ("" for none).
    pub separator: String,
    /// Its style name.
    pub sep_style: Option<&'static str>,
    /// Powerline glyphs, when the options name them. `left` separates the
    /// segments of the left and center groups, `right` the right group's.
    pub powerline_left: Option<String>,
    pub powerline_right: Option<String>,
    /// Blank cells at each end of the line.
    pub padding: usize,
    /// The `rb.opt.ui.statusline.segments` overrides, keyed by segment id.
    pub segments: std::collections::HashMap<String, SegmentOverrides>,
}

/// The `rb.opt.ui.statusline.segments` overrides of one segment, applied
/// around what its render returned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct SegmentOverrides {
    pub style: Option<String>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub hide: bool,
    pub min_width: Option<u16>,
}

/// Stack `base` under a piece style the segment's render returned: the
/// `ui.statusline.seg.<id>` group under its spans.
fn stack(style: Option<&str>, base: &str) -> Option<String> {
    Some(match style {
        Some(style) => format!("{style}+{base}"),
        None => base.to_string(),
    })
}

/// Build the composed [`Seg`] from what a segment's render (or its hook
/// chain) returned: apply the `segments` overrides, wrap the prefix and
/// suffix in the segment's style, hold it to its `min_width`, and stack the
/// `ui.statusline.seg.<id>` base group under every piece. A segment whose
/// text comes out empty draws nothing: `text` empty and no parts.
pub(super) fn build_seg(
    id: &str,
    mut render: super::registries::SegmentRender,
    over: Option<&SegmentOverrides>,
    base: &str,
) -> anyhow::Result<Seg> {
    let forms = std::mem::take(&mut render.forms);
    let outlasts = std::mem::take(&mut render.outlasts);
    let mut seg = build_one(id, render, over, base)?;
    seg.outlasts = outlasts;
    // A segment with no text draws nothing, and nothing is left to shrink.
    if !seg.text.is_empty() {
        for form in forms {
            let form = build_one(id, form, over, base)?;
            if !form.text.is_empty() {
                seg.forms.push(form);
            }
        }
    }
    Ok(seg)
}

fn build_one(
    id: &str,
    render: super::registries::SegmentRender,
    over: Option<&SegmentOverrides>,
    base: &str,
) -> anyhow::Result<Seg> {
    let over = over.cloned().unwrap_or_default();
    let style = over.style.or(render.style);
    let bare = match render.icon {
        Some(icon) if !render.text.is_empty() => format!("{icon} {}", render.text),
        Some(icon) => icon,
        None => render.text,
    };
    // The render's own `min_width` keeps a segment from shrinking as its
    // text changes; the option's can only ask for more.
    let min_width = render
        .min_width
        .map(usize::from)
        .into_iter()
        .chain(over.min_width.map(usize::from))
        .max();

    // Prefix and suffix sit in the segment's style, inside the base group.
    let mut parts = render.spans;
    if !parts.is_empty() {
        if let Some(prefix) = over.prefix.clone() {
            parts.insert(0, (prefix, style.clone()));
        }
        if let Some(suffix) = over.suffix.clone() {
            parts.push((suffix, style.clone()));
        }
        let mut text: String = parts.iter().map(|(t, _)| t.as_str()).collect();
        if let Some(min) = min_width {
            let pad = min.saturating_sub(unicode_width::UnicodeWidthStr::width(text.as_str()));
            if let Some(last) = parts.last_mut()
                && pad > 0
            {
                last.0.push_str(&" ".repeat(pad));
                text.push_str(&" ".repeat(pad));
            }
        }
        if text.is_empty() {
            return Ok(Seg {
                id: id.to_string(),
                text,
                style: None,
                parts: Vec::new(),
                forms: Vec::new(),
                outlasts: Vec::new(),
            });
        }
        let parts = parts
            .into_iter()
            .map(|(text, style)| Piece {
                text,
                style: stack(style.as_deref(), base),
                fg: None,
                bg: None,
            })
            .collect();
        return Ok(Seg {
            id: id.to_string(),
            text,
            style: stack(style.as_deref(), base),
            parts,
            forms: Vec::new(),
            outlasts: Vec::new(),
        });
    }

    let mut text = String::new();
    if let Some(prefix) = &over.prefix {
        text.push_str(prefix);
    }
    text.push_str(&bare);
    if let Some(suffix) = &over.suffix {
        text.push_str(suffix);
    }
    if let Some(min) = min_width {
        let have = unicode_width::UnicodeWidthStr::width(text.as_str());
        let pad = min.saturating_sub(have);
        if pad > 0 {
            text.push_str(&" ".repeat(pad));
        }
    }
    let style = if text.is_empty() {
        None
    } else {
        stack(style.as_deref(), base)
    };
    Ok(Seg {
        id: id.to_string(),
        text,
        style,
        parts: Vec::new(),
        forms: Vec::new(),
        outlasts: Vec::new(),
    })
}

/// The segment of `group` that goes before the last one, since the last
/// outlasts it: the nearest to the end of those it names.
fn outlasted(group: &[Seg]) -> Option<usize> {
    let (last, before) = group.split_last()?;
    before
        .iter()
        .rposition(|seg| last.outlasts.contains(&seg.id))
}

/// Which half of the line a group sits in: its powerline glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Side {
    Left,
    Right,
}

impl LineStyle {
    fn glyph(&self, side: Side) -> Option<&str> {
        let glyph = match side {
            Side::Left => self.powerline_left.as_deref(),
            Side::Right => self.powerline_right.as_deref(),
        }?;
        (!glyph.is_empty()).then_some(glyph)
    }

    /// Cells one separator takes inside a group.
    fn sep_width(&self, side: Side) -> usize {
        if let Some(glyph) = self.glyph(side) {
            width(glyph)
        } else {
            width(&self.separator)
        }
    }

    /// The piece between two segments of one group. A powerline glyph takes
    /// the previous segment's background as its foreground and the next
    /// one's as its background, so coloured blocks appear to flow into each
    /// other; `bg_of` resolves a style name to its background color word.
    fn sep_piece(
        &self,
        side: Side,
        prev: &Seg,
        next: &Seg,
        bg_of: &dyn Fn(&Option<String>) -> Option<String>,
    ) -> Option<Piece> {
        if let Some(glyph) = self.glyph(side) {
            let fg = bg_of(&prev.last().style);
            let bg = bg_of(&next.first().style);
            return Some(Piece {
                text: glyph.to_string(),
                style: None,
                fg,
                bg,
            });
        }
        (!self.separator.is_empty()).then(|| Piece::plain(self.separator.clone(), self.sep_style))
    }
}

fn width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn group_width(group: &[Seg], line: &LineStyle, side: Side) -> usize {
    let texts: usize = group.iter().map(|s| width(&s.text)).sum();
    let seps = line.sep_width(side) * group.len().saturating_sub(1);
    texts + seps
}

/// One group's pieces, separators between the segments included.
pub(super) fn group_pieces(
    group: &[Seg],
    line: &LineStyle,
    side: Side,
    bg_of: &dyn Fn(&Option<String>) -> Option<String>,
) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut prev: Option<&Seg> = None;
    for seg in group {
        if let Some(before) = prev
            && let Some(sep) = line.sep_piece(side, before, seg, bg_of)
        {
            out.push(sep);
        }
        if seg.parts.is_empty() {
            out.push(Piece::plain(seg.text.clone(), seg.style.as_deref()));
        } else {
            out.extend(seg.parts.iter().cloned());
        }
        prev = Some(seg);
    }
    out
}

fn pad(out: &mut Vec<Piece>, cells: usize) {
    if cells > 0 {
        out.push(Piece::plain(" ".repeat(cells), None));
    }
}

/// The pieces of one line, `line_width` cells wide in total when anything
/// fits. Segments with no text must be filtered out by the caller.
pub(super) fn compose(
    mut left: Vec<Seg>,
    mut center: Vec<Seg>,
    mut right: Vec<Seg>,
    line: &LineStyle,
    bg_of: &dyn Fn(&Option<String>) -> Option<String>,
    line_width: usize,
) -> Vec<Piece> {
    let edge = line.padding;
    let right_fits = |left: &[Seg], right: &[Seg]| {
        let lw = group_width(left, line, Side::Left);
        let rw = group_width(right, line, Side::Right);
        if right.is_empty() {
            edge + lw <= line_width
        } else {
            edge + lw + GAP + rw + edge <= line_width
        }
    };
    // Where the center group starts: one gap after the left group. `None`
    // when it has no room before the right group.
    let center_start = |left: &[Seg], center: &[Seg], right: &[Seg]| {
        let cw = group_width(center, line, Side::Left);
        let lw = group_width(left, line, Side::Left);
        let rw = group_width(right, line, Side::Right);
        let start = edge + lw + GAP;
        let right_start = if right.is_empty() {
            line_width
        } else {
            line_width.saturating_sub(edge + rw)
        };
        let max_start = right_start.checked_sub(cw + GAP)?;
        (start <= max_start).then_some(start)
    };

    while !right_fits(&left, &right)
        || (!center.is_empty() && center_start(&left, &center, &right).is_none())
    {
        if right.len() > 1 {
            right.remove(0);
        } else if !center.is_empty() {
            center.clear();
        } else if let Some(at) = outlasted(&left) {
            // The last segment stands for something that goes before it.
            left.remove(at);
        } else if left.last_mut().is_some_and(Seg::shrink) {
            // The line's last segment gives up detail before it goes.
        } else if left.len() > 1 {
            left.pop();
        } else {
            break;
        }
    }
    let center_at = if center.is_empty() {
        None
    } else {
        center_start(&left, &center, &right)
    };

    let mut out = Vec::new();
    let mut col = 0;
    pad(&mut out, edge);
    col += edge;
    out.extend(group_pieces(&left, line, Side::Left, bg_of));
    col += group_width(&left, line, Side::Left);
    if let Some(start) = center_at {
        pad(&mut out, start - col);
        out.extend(group_pieces(&center, line, Side::Left, bg_of));
        col = start + group_width(&center, line, Side::Left);
    }
    if !right.is_empty() {
        let right_start = line_width.saturating_sub(edge + group_width(&right, line, Side::Right));
        pad(&mut out, right_start.saturating_sub(col));
        out.extend(group_pieces(&right, line, Side::Right, bg_of));
        col = right_start.max(col) + group_width(&right, line, Side::Right);
    }
    pad(&mut out, line_width.saturating_sub(col));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(text: &str) -> Seg {
        Seg {
            id: text.into(),
            text: text.into(),
            style: None,
            parts: Vec::new(),
            forms: Vec::new(),
            outlasts: Vec::new(),
        }
    }

    fn segs(texts: &[&str]) -> Vec<Seg> {
        texts.iter().map(|t| seg(t)).collect()
    }

    fn line(pieces: &[Piece]) -> String {
        pieces.iter().map(|p| p.text.as_str()).collect()
    }

    /// The shipped look: a text separator, one blank cell at each edge.
    fn plain(sep: &str) -> LineStyle {
        LineStyle {
            separator: sep.to_string(),
            sep_style: None,
            powerline_left: None,
            powerline_right: None,
            padding: 1,
            segments: Default::default(),
        }
    }

    fn no_bg(_: &Option<String>) -> Option<String> {
        None
    }

    #[test]
    fn groups_sit_at_the_edges_and_the_center_follows_the_left_group() {
        let out = compose(
            segs(&["INSERT", "regular"]),
            segs(&["idle"]),
            segs(&["main", "42%"]),
            &plain(" | "),
            &no_bg,
            40,
        );
        let text = line(&out);
        assert_eq!(text.chars().count(), 40, "{text:?}");
        assert!(text.starts_with(" INSERT | regular"), "{text:?}");
        assert!(text.ends_with("main | 42% "), "{text:?}");
        // One gap after "INSERT | regular", wherever the right group ends.
        let center = text.find("idle").unwrap();
        assert_eq!(center, " INSERT | regular".len() + GAP, "{text:?}");
    }

    // The words of the center group change as a turn runs, and the right
    // group changes as the context fills. Neither moves where the center
    // group starts.
    #[test]
    fn the_center_does_not_move_with_its_words_or_the_right_group() {
        let start = |center: &str, right: &[&str]| {
            let out = compose(
                segs(&["INSERT", "regular"]),
                segs(&[center]),
                segs(right),
                &plain(" \u{b7} "),
                &no_bg,
                100,
            );
            let text = line(&out);
            text.find(center).unwrap()
        };
        let idle = start("idle", &["~/proj", "main", "ctx 4%"]);
        assert_eq!(idle, start("thinking", &["~/proj", "main", "ctx 4%"]));
        assert_eq!(
            idle,
            start("idle", &["~/a/much/longer/path", "main*", "ctx 41%"])
        );
    }

    #[test]
    fn the_right_group_stays_flush_right_without_a_center() {
        let out = compose(segs(&["a"]), vec![], segs(&["b"]), &plain("  "), &no_bg, 20);
        assert_eq!(line(&out), " a                b ");
    }

    #[test]
    fn width_counts_cells_not_bytes() {
        let out = compose(
            segs(&["日本"]),
            vec![],
            segs(&["é"]),
            &plain("  "),
            &no_bg,
            12,
        );
        let text = line(&out);
        assert_eq!(UnicodeWidthStr::width(text.as_str()), 12, "{text:?}");
    }

    #[test]
    fn the_center_slides_clear_of_a_long_right_group() {
        let out = compose(
            segs(&["INSERT"]),
            segs(&["idle"]),
            segs(&["a-long-right-group-of-segments"]),
            &plain("  "),
            &no_bg,
            60,
        );
        let text = line(&out);
        assert!(text.contains("idle"), "{text:?}");
        assert!(text.ends_with("segments "), "{text:?}");
        let gap_after = text.find("segments").unwrap() - (text.find("idle").unwrap() + 4);
        assert!(gap_after >= GAP, "{text:?}");
    }

    #[test]
    fn a_narrow_line_drops_right_segments_before_the_center() {
        let left = segs(&["INSERT"]);
        let right = segs(&["main", "42%"]);
        let wide = line(&compose(
            left.clone(),
            segs(&["thinking"]),
            right.clone(),
            &plain("  "),
            &no_bg,
            40,
        ));
        assert!(wide.contains("thinking"));
        assert!(wide.contains("main"), "{wide:?}");
        let narrow = line(&compose(
            left,
            segs(&["thinking"]),
            right,
            &plain("  "),
            &no_bg,
            26,
        ));
        assert!(narrow.contains("thinking"), "{narrow:?}");
        assert!(!narrow.contains("main"), "{narrow:?}");
        assert!(narrow.ends_with("42% "), "{narrow:?}");
    }

    // Regression: the center was cleared before any right segment went, so
    // the activity and error text vanished at 100 to 120 columns.
    #[test]
    fn the_center_survives_a_realistic_right_group_at_common_widths() {
        let left = segs(&["INSERT", "regular", "🎙"]);
        let right = segs(&[
            "~/fun/rustbucket/some/deep/working/directory",
            "main*",
            "anthropic",
            "claude-sonnet-4-5 · high",
            "$4.50",
            "ctx 42%",
        ]);
        for width in [100usize, 110, 120] {
            let text = line(&compose(
                left.clone(),
                segs(&["error: provider failed"]),
                right.clone(),
                &plain(" · "),
                &no_bg,
                width,
            ));
            assert!(text.contains("error: provider failed"), "{width}: {text:?}");
            assert!(text.ends_with("ctx 42% "), "{width}: {text:?}");
            assert_eq!(UnicodeWidthStr::width(text.as_str()), width, "{text:?}");
        }
    }

    #[test]
    fn the_center_goes_only_when_the_last_right_segment_leaves_no_room() {
        let text = line(&compose(
            segs(&["INSERT"]),
            segs(&["thinking"]),
            segs(&["a", "42%"]),
            &plain("  "),
            &no_bg,
            16,
        ));
        assert!(!text.contains("thinking"), "{text:?}");
        assert!(text.ends_with("42% "), "{text:?}");
    }

    #[test]
    fn then_the_first_right_segments_go_and_the_last_stays() {
        let out = compose(
            segs(&["INSERT"]),
            vec![],
            segs(&["~/a/long/path", "main*", "model", "42%"]),
            &plain("  "),
            &no_bg,
            22,
        );
        let text = line(&out);
        assert!(!text.contains("path"), "{text:?}");
        assert!(text.contains("42%"), "{text:?}");
        assert!(text.ends_with("42% "), "{text:?}");
    }

    #[test]
    fn then_the_left_group_loses_its_last_segments() {
        let out = compose(
            segs(&["INSERT", "regular", "~/dir"]),
            vec![],
            segs(&["42%"]),
            &plain("  "),
            &no_bg,
            16,
        );
        let text = line(&out);
        assert!(text.contains("INSERT"), "{text:?}");
        assert!(!text.contains("~/dir"), "{text:?}");
        assert!(text.contains("42%"), "{text:?}");
    }

    #[test]
    fn a_line_with_nothing_to_drop_still_renders_something() {
        let out = compose(
            segs(&["INSERT"]),
            vec![],
            segs(&["42%"]),
            &plain("  "),
            &no_bg,
            5,
        );
        assert!(!line(&out).is_empty());
    }

    #[test]
    fn separators_between_segments_carry_their_style() {
        let mut style = plain(" · ");
        style.sep_style = Some("sep");
        let out = compose(segs(&["a", "b"]), vec![], vec![], &style, &no_bg, 20);
        let sep = out.iter().find(|p| p.text == " · ").unwrap();
        assert_eq!(sep.style.as_deref(), Some("sep"));
    }

    #[test]
    fn an_empty_line_is_all_padding() {
        let out = compose(vec![], vec![], vec![], &plain("  "), &no_bg, 10);
        assert_eq!(line(&out), " ".repeat(10));
    }

    #[test]
    fn zero_padding_puts_the_groups_at_the_edges() {
        let mut flush = plain("  ");
        flush.padding = 0;
        let out = compose(segs(&["a"]), vec![], segs(&["b"]), &plain("  "), &no_bg, 10);
        assert_eq!(line(&out), " a      b ");
        let out = compose(segs(&["a"]), vec![], segs(&["b"]), &flush, &no_bg, 10);
        assert_eq!(line(&out), "a        b");
    }

    #[test]
    fn a_powerline_separator_replaces_the_text_one_and_takes_both_backgrounds() {
        // Each style resolves to a background word; the glyph between two
        // segments takes the first's background as its foreground and the
        // second's as its background.
        let styled = |text: &str, style: &str| Seg {
            id: text.into(),
            text: text.into(),
            style: Some(style.into()),
            parts: Vec::new(),
            forms: Vec::new(),
            outlasts: Vec::new(),
        };
        let bg_of = |style: &Option<String>| {
            style
                .as_deref()
                .map(|name| name.replace("ui.statusline.", "bg:"))
        };
        let line_style = LineStyle {
            separator: " │ ".into(),
            sep_style: Some("ui.statusline.sep"),
            powerline_left: Some("\u{e0b0}".into()),
            powerline_right: None,
            padding: 0,
            segments: Default::default(),
        };
        let left = vec![
            styled("mode", "ui.statusline.mode.normal"),
            styled("model", "ui.statusline.seg.model"),
        ];
        let right = vec![
            styled("perm", "ui.statusline.perm.plan"),
            styled("cwd", "ui.statusline.seg.cwd"),
        ];
        let out = compose(left, vec![], right, &line_style, &bg_of, 30);
        let glyph = out.iter().find(|p| p.text == "\u{e0b0}").unwrap();
        assert_eq!(glyph.fg.as_deref(), Some("bg:mode.normal"));
        assert_eq!(glyph.bg.as_deref(), Some("bg:seg.model"));
        // No powerline glyph on the right side: the text separator stays.
        let text_sep = out.iter().find(|p| p.text == " │ ").unwrap();
        assert_eq!(text_sep.style.as_deref(), Some("ui.statusline.sep"));
    }

    #[test]
    fn an_empty_powerline_glyph_is_no_separator_at_all() {
        let seg = Seg {
            id: "a".into(),
            text: "a".into(),
            style: Some("ui.statusline.mode.normal".into()),
            parts: Vec::new(),
            forms: Vec::new(),
            outlasts: Vec::new(),
        };
        let line_style = LineStyle {
            separator: String::new(),
            sep_style: None,
            powerline_left: Some("".into()), // empty: no separator at all
            powerline_right: None,
            padding: 0,
            segments: Default::default(),
        };
        let out = compose(
            vec![seg.clone(), seg],
            vec![],
            vec![],
            &line_style,
            &no_bg,
            10,
        );
        // No separator, and the line still fills its width with blanks.
        assert_eq!(line(&out), "aa        ");
    }

    /// A segment with smaller forms.
    fn shrinking(forms: &[&str]) -> Seg {
        let mut seg = seg(forms[0]);
        seg.forms = forms[1..].iter().map(|text| self::seg(text)).collect();
        seg
    }

    #[test]
    fn the_last_segment_of_the_left_group_shrinks_before_it_goes() {
        let compose_at = |width| {
            line(&compose(
                vec![seg("model"), shrinking(&["main ●3 ↑1", "main ●", "●"])],
                vec![],
                segs(&["plan"]),
                &plain(" | "),
                &no_bg,
                width,
            ))
        };
        // Room for all of it.
        assert_eq!(compose_at(40), " model | main ●3 ↑1                plan ");
        // Each step down takes the next form, and the right group stays.
        assert_eq!(compose_at(25), " model | main ●     plan ");
        assert_eq!(compose_at(19), " model | ●    plan ");
        // No form is small enough: the segment goes.
        assert_eq!(compose_at(16), " model     plan ");
    }

    #[test]
    fn the_hint_and_the_center_go_before_the_last_left_segment_shrinks() {
        let out = line(&compose(
            vec![seg("model"), shrinking(&["main ●3", "●"])],
            segs(&["paused"]),
            segs(&["hint", "plan"]),
            &plain(" | "),
            &no_bg,
            25,
        ));
        // At 25 the hint goes, then the center, and the segment is whole.
        assert_eq!(out, " model | main ●3    plan ");
    }

    #[test]
    fn a_segment_that_is_not_last_does_not_shrink() {
        let out = line(&compose(
            vec![shrinking(&["model name", "model"]), seg("folder")],
            vec![],
            vec![],
            &plain(" | "),
            &no_bg,
            14,
        ));
        // `folder` goes first, as ever, and then the model takes its form.
        assert_eq!(out, " model name   ");
    }

    #[test]
    fn a_segment_that_outlasts_another_sees_it_go_first() {
        let mut branch = seg("branch");
        branch.outlasts = vec!["folder".into()];
        let left = || vec![seg("model"), seg("folder"), branch.clone(), seg("ctx")];
        let at = |width| {
            line(&compose(
                left(),
                vec![],
                vec![],
                &plain(" | "),
                &no_bg,
                width,
            ))
        };
        // The tail goes first as ever, then the folder, though it stands before
        // the branch, and only then the branch and the model.
        assert_eq!(at(29), " model | folder | branch     ");
        assert_eq!(at(20), " model | branch     ");
        assert_eq!(at(10), " model    ");
    }

    #[test]
    fn what_a_segment_outlasts_goes_before_the_segment_shrinks() {
        let mut branch = shrinking(&["main ●3 ↑1", "●"]);
        branch.outlasts = vec!["folder".into()];
        let out = line(&compose(
            vec![seg("model"), seg("folder"), branch],
            vec![],
            vec![],
            &plain(" | "),
            &no_bg,
            21,
        ));
        assert_eq!(out, " model | main ●3 ↑1  ");
    }
}
