//! Scrollback viewport math.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Viewport state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewportState {
    /// Total content height in rows.
    pub content_height: u16,
    /// Visible area height in rows.
    pub visible_height: u16,
    /// Rows scrolled up from the live tail. 0 = pinned to bottom.
    pub scroll_offset: u16,
}

impl ViewportState {
    /// Maximum scroll offset (how far we can scroll up).
    pub fn max_offset(&self) -> u16 {
        self.content_height.saturating_sub(self.visible_height)
    }

    /// Scroll by `rows` rows. Positive = scroll up (older content).
    pub fn scroll_rows(&mut self, rows: i16) {
        if rows >= 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_add(rows as u16)
                .min(self.max_offset());
        } else {
            self.scroll_offset = self.scroll_offset.saturating_sub((-rows) as u16);
        }
    }

    /// Scroll by pages (half the visible height).
    pub fn page(&mut self, pages: i16) {
        let half = (self.visible_height / 2).max(1);
        let rows = half as i16 * pages;
        self.scroll_rows(rows);
    }

    /// Jump to the top of the content.
    pub fn jump_top(&mut self) {
        self.scroll_offset = self.max_offset();
    }

    /// Jump to the bottom (live tail).
    pub fn jump_bottom(&mut self) {
        self.scroll_offset = 0;
    }

    /// Clamp scroll offset after content/viewport changes.
    pub fn clamp(&mut self) {
        self.scroll_offset = self.scroll_offset.min(self.max_offset());
    }

    /// Starting row of content to render (from the top of content).
    pub fn src_top(&self) -> u16 {
        self.content_height
            .saturating_sub(self.visible_height)
            .saturating_sub(self.scroll_offset)
    }
}

/// Adjust a bottom-anchored scroll offset so the visible content holds still
/// while the transcript grows at the bottom (issue #72).
///
/// The viewport is bottom-anchored: `scroll_offset` is the number of rows
/// between the visible window and the live tail, so the window's top row
/// (measured from the top of content) is `total - visible - offset`. When rows
/// are appended at the bottom, `total` grows while `offset` stays fixed, which
/// slides that top row downward and pushes what the user is reading up and off
/// the screen. Adding the bottom growth back into the offset keeps the top row
/// — the reading position — fixed.
///
/// At `scroll_offset == 0` the viewport is pinned to the live tail; it stays
/// pinned (returns 0) so streaming keeps following the newest output. A shrink
/// (`new_total < prev_total`) leaves the offset unchanged; the window functions
/// clamp an over-large offset back into range.
pub fn growth_compensated_offset(scroll_offset: u32, prev_total: u32, new_total: u32) -> u32 {
    if scroll_offset == 0 {
        return 0;
    }
    let growth = new_total.saturating_sub(prev_total);
    scroll_offset.saturating_add(growth)
}

/// A row count in a window as the plugin sees it. Rows are `u32`, so a
/// transcript of more than 65,535 rows keeps its place; sums run in `u64` and
/// stop at the top of `u32`.
fn rows(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FixedHeightWindow {
    pub clamped_offset: u32,
    pub first_visible: usize,
    pub last_visible: usize,
    pub leading_rows: u32,
    pub trailing_rows: u32,
    pub scroll_pct: Option<f32>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VariableHeightWindow {
    pub clamped_offset: u32,
    pub first_visible: usize,
    pub last_visible: usize,
    pub leading_rows: u32,
    pub trailing_rows: u32,
    pub first_item_row_offset: u32,
    pub scroll_pct: Option<f32>,
}

pub fn fixed_height_window(
    item_count: usize,
    item_height: u32,
    viewport_height: u32,
    scroll_offset: u32,
) -> FixedHeightWindow {
    if item_count == 0 || item_height == 0 {
        return FixedHeightWindow::default();
    }

    let item_height = u64::from(item_height);
    let content_height = (item_count as u64).saturating_mul(item_height);
    let visible = u64::from(viewport_height).min(content_height);
    let max_offset = content_height.saturating_sub(visible);
    let clamped_offset = u64::from(scroll_offset).min(max_offset);
    let src_top = content_height
        .saturating_sub(visible)
        .saturating_sub(clamped_offset);
    let src_bottom = src_top.saturating_add(visible);
    let first_visible = (src_top / item_height) as usize;
    let last_visible = (src_bottom.saturating_sub(1) / item_height) as usize;
    let leading_rows = src_top - (src_top % item_height);
    let rendered_through = ((last_visible + 1) as u64)
        .saturating_mul(item_height)
        .min(content_height);
    let scroll_pct = if max_offset == 0 {
        None
    } else {
        Some(clamped_offset as f32 / max_offset as f32)
    };

    FixedHeightWindow {
        clamped_offset: rows(clamped_offset),
        first_visible,
        last_visible,
        leading_rows: rows(leading_rows),
        trailing_rows: rows(content_height.saturating_sub(rendered_through)),
        scroll_pct,
    }
}

pub fn variable_height_window(
    item_heights: &[u32],
    viewport_height: u32,
    scroll_offset: u32,
) -> VariableHeightWindow {
    if item_heights.is_empty() {
        return VariableHeightWindow::default();
    }

    let content_height: u64 = item_heights.iter().map(|&h| u64::from(h)).sum();
    if content_height == 0 {
        return VariableHeightWindow::default();
    }

    let visible = u64::from(viewport_height).min(content_height);
    let max_offset = content_height.saturating_sub(visible);
    let clamped_offset = u64::from(scroll_offset).min(max_offset);
    let src_top = content_height
        .saturating_sub(visible)
        .saturating_sub(clamped_offset);
    let src_bottom = src_top.saturating_add(visible);

    let mut first_visible = 0usize;
    let mut last_visible = item_heights.len() - 1;
    let mut leading_rows = 0u64;
    let mut first_item_row_offset = 0u64;
    let mut rendered_through = content_height;
    let mut cursor = 0u64;
    let mut found_first = false;

    for (idx, height) in item_heights.iter().copied().enumerate() {
        let item_start = cursor;
        let item_end = item_start.saturating_add(u64::from(height));
        if !found_first && item_end > src_top {
            first_visible = idx;
            leading_rows = item_start;
            first_item_row_offset = src_top.saturating_sub(item_start);
            found_first = true;
        }
        if found_first && item_start < src_bottom {
            last_visible = idx;
            rendered_through = item_end;
        }
        cursor = item_end;
    }

    let scroll_pct = if max_offset == 0 {
        None
    } else {
        Some(clamped_offset as f32 / max_offset as f32)
    };

    VariableHeightWindow {
        clamped_offset: rows(clamped_offset),
        first_visible,
        last_visible,
        leading_rows: rows(leading_rows),
        trailing_rows: rows(content_height.saturating_sub(rendered_through)),
        first_item_row_offset: rows(first_item_row_offset),
        scroll_pct,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_offset_clamps_after_content_shrinks() {
        let mut vp = ViewportState {
            content_height: 100,
            visible_height: 20,
            scroll_offset: 50,
        };
        // Shrink content so max_offset becomes 10.
        vp.content_height = 30;
        vp.clamp();
        assert_eq!(vp.scroll_offset, 10);
    }

    #[test]
    fn jump_top_and_bottom() {
        let mut vp = ViewportState {
            content_height: 100,
            visible_height: 20,
            scroll_offset: 0,
        };

        vp.jump_top();
        assert_eq!(vp.scroll_offset, 80);

        vp.jump_bottom();
        assert_eq!(vp.scroll_offset, 0);
    }

    #[test]
    fn scroll_up_and_down() {
        let mut vp = ViewportState {
            content_height: 100,
            visible_height: 20,
            scroll_offset: 0,
        };

        vp.scroll_rows(5);
        assert_eq!(vp.scroll_offset, 5);

        vp.scroll_rows(-3);
        assert_eq!(vp.scroll_offset, 2);

        // Can't go below 0.
        vp.scroll_rows(-10);
        assert_eq!(vp.scroll_offset, 0);
    }

    #[test]
    fn page_up_and_down() {
        let mut vp = ViewportState {
            content_height: 100,
            visible_height: 20,
            scroll_offset: 0,
        };

        vp.page(1); // half of 20 = 10 rows up.
        assert_eq!(vp.scroll_offset, 10);

        vp.page(-1);
        assert_eq!(vp.scroll_offset, 0);
    }

    #[test]
    fn src_top_computes_start_row() {
        let vp = ViewportState {
            content_height: 100,
            visible_height: 20,
            scroll_offset: 0,
        };
        // Live tail: start at row 80 (showing rows 80-99).
        assert_eq!(vp.src_top(), 80);

        // Scrolled up 10: showing rows 70-89.
        let vp = ViewportState {
            content_height: 100,
            visible_height: 20,
            scroll_offset: 10,
        };
        assert_eq!(vp.src_top(), 70);
    }

    #[test]
    fn zero_content() {
        let vp = ViewportState {
            content_height: 0,
            visible_height: 20,
            scroll_offset: 0,
        };
        assert_eq!(vp.max_offset(), 0);
        assert_eq!(vp.src_top(), 0);
    }

    #[test]
    fn growth_compensation_holds_reading_position_when_scrolled_up() {
        // Scrolled up 10 rows in a 100-row transcript, 20-row viewport: the
        // window top sits at row 70.
        let visible = 20u32;
        let prev_total = 100u32;
        let offset = 10u32;
        let src_top = prev_total - visible - offset;
        assert_eq!(src_top, 70);

        // Streaming appends 5 rows at the bottom. Without compensation the same
        // offset would slide the top down to row 75 (content drifts up).
        let new_total = 105u32;
        assert_eq!(new_total - visible - offset, 75);

        // Compensating the offset by the growth pins the top back at row 70.
        let adjusted = growth_compensated_offset(offset, prev_total, new_total);
        assert_eq!(adjusted, 15);
        assert_eq!(new_total - visible - adjusted, 70);
    }

    #[test]
    fn growth_compensation_stays_pinned_at_bottom() {
        // Offset 0 is the live tail: it must keep following new output.
        assert_eq!(growth_compensated_offset(0, 100, 130), 0);
    }

    #[test]
    fn growth_compensation_ignores_shrink_and_no_growth() {
        // No growth: offset unchanged.
        assert_eq!(growth_compensated_offset(7, 100, 100), 7);
        // Shrink: offset unchanged (window functions clamp downstream).
        assert_eq!(growth_compensated_offset(7, 100, 80), 7);
    }

    #[test]
    fn growth_compensated_offset_stays_within_range() {
        // A compensated offset never exceeds the grown max_offset: it was
        // bounded by the old max (prev_total - visible) and grows by exactly the
        // same delta as that bound.
        let visible = 20u32;
        let prev_total = 100u32;
        let offset = prev_total - visible; // pinned to the very top
        let new_total = 140u32;
        let adjusted = growth_compensated_offset(offset, prev_total, new_total);
        assert_eq!(adjusted, new_total - visible);
    }

    #[test]
    fn fixed_height_window_reports_visible_rows() {
        let result = fixed_height_window(10, 2, 4, 7);
        assert_eq!(result.clamped_offset, 7);
        assert_eq!(result.first_visible, 4);
        assert_eq!(result.last_visible, 6);
        assert_eq!(result.leading_rows, 8);
        assert_eq!(result.trailing_rows, 6);
        assert_eq!(result.scroll_pct, Some(7.0 / 16.0));
    }

    #[test]
    fn variable_height_window_clamps_offset_and_computes_visible_range() {
        let result = variable_height_window(&[3, 5, 4, 6], 5, 4);
        assert_eq!(result.clamped_offset, 4);
        assert_eq!(result.first_visible, 2);
        assert_eq!(result.last_visible, 3);
        assert_eq!(result.leading_rows, 8);
        assert_eq!(result.trailing_rows, 0);
        assert_eq!(result.first_item_row_offset, 1);
        assert_eq!(result.scroll_pct, Some(4.0 / 13.0));
    }

    #[test]
    fn variable_height_window_handles_empty_content() {
        let result = variable_height_window(&[], 8, 10);
        assert_eq!(result.clamped_offset, 0);
        assert_eq!(result.first_visible, 0);
        assert_eq!(result.last_visible, 0);
        assert_eq!(result.leading_rows, 0);
        assert_eq!(result.trailing_rows, 0);
        assert_eq!(result.first_item_row_offset, 0);
        assert_eq!(result.scroll_pct, None);
    }

    #[test]
    fn a_transcript_past_65535_rows_keeps_its_window() {
        // 100,000 one-row items, 40 rows on screen, scrolled 70,000 up.
        let fixed = fixed_height_window(100_000, 1, 40, 70_000);
        assert_eq!(fixed.clamped_offset, 70_000);
        assert_eq!(fixed.first_visible, 29_960);
        assert_eq!(fixed.last_visible, 29_999);
        assert_eq!(fixed.leading_rows, 29_960);
        assert_eq!(fixed.trailing_rows, 70_000);

        let heights = vec![2u32; 50_000];
        let variable = variable_height_window(&heights, 40, 70_000);
        assert_eq!(variable.clamped_offset, 70_000);
        assert_eq!(variable.first_visible, 14_980);
        assert_eq!(variable.leading_rows, 29_960);
        assert_eq!(variable.trailing_rows, 70_000);

        assert_eq!(growth_compensated_offset(70_000, 100_000, 100_500), 70_500);
    }

    #[test]
    fn row_sums_stop_at_the_top_of_u32() {
        let window = variable_height_window(&[u32::MAX, u32::MAX], 10, u32::MAX);
        assert_eq!(window.clamped_offset, u32::MAX);
        assert_eq!(window.trailing_rows, u32::MAX);
    }
}
