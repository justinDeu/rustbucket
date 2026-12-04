use super::*;
use proptest::prelude::*;

const SCREEN: Rect = Rect {
    x: 0,
    y: 0,
    width: 80,
    height: 24,
};

fn spec(width: WinSize, height: WinSize) -> WinGeometry {
    WinGeometry {
        relative: Relative::Editor,
        anchor: Anchor::C,
        at: Anchor::C,
        row: 0,
        col: 0,
        width,
        height,
        min_width: None,
        max_width: None,
        min_height: None,
        max_height: None,
        border: WinBorder::None,
        padding: Padding::default(),
        dock: None,
        title: false,
        footer: false,
    }
}

fn cells(w: u16, h: u16) -> WinGeometry {
    spec(WinSize::Cells(w), WinSize::Cells(h))
}

struct World {
    screen: Rect,
    cursor: Option<Position>,
    panels: HashMap<String, Rect>,
    wins: HashMap<WinId, Rect>,
    avoid: Option<Rect>,
}

impl World {
    fn new(screen: Rect) -> Self {
        Self {
            screen,
            cursor: None,
            panels: HashMap::new(),
            wins: HashMap::new(),
            avoid: None,
        }
    }

    fn ctx(&self) -> GeometryCtx<'_> {
        GeometryCtx {
            screen: self.screen,
            cursor: self.cursor,
            panels: &self.panels,
            wins: &self.wins,
            avoid: self.avoid,
        }
    }

    fn solve(&self, spec: &WinGeometry) -> WinRects {
        solve(spec, &self.ctx(), |_, _| {
            panic!("fit called for a fixed size")
        })
    }

    fn outer(&self, spec: &WinGeometry) -> Rect {
        self.solve(spec).outer
    }
}

const ANCHORS: [Anchor; 9] = [
    Anchor::NW,
    Anchor::N,
    Anchor::NE,
    Anchor::W,
    Anchor::C,
    Anchor::E,
    Anchor::SW,
    Anchor::S,
    Anchor::SE,
];

// ---- anchors and targets --------------------------------------------------

#[test]
fn each_anchor_puts_the_window_point_on_the_same_screen_point() {
    let world = World::new(SCREEN);
    // A 20x6 window against an 80x24 screen.
    let want = [
        (Anchor::NW, (0, 0)),
        (Anchor::N, (30, 0)),
        (Anchor::NE, (60, 0)),
        (Anchor::W, (0, 9)),
        (Anchor::C, (30, 9)),
        (Anchor::E, (60, 9)),
        (Anchor::SW, (0, 18)),
        (Anchor::S, (30, 18)),
        (Anchor::SE, (60, 18)),
    ];
    for (anchor, (x, y)) in want {
        let mut s = cells(20, 6);
        s.anchor = anchor;
        s.at = anchor;
        assert_eq!(world.outer(&s), Rect::new(x, y, 20, 6), "anchor {anchor:?}");
    }
}

#[test]
fn row_and_col_offset_from_the_anchor_point() {
    let world = World::new(SCREEN);
    // `anchor = "NE", row = 1, col = -2`: top right, two cells in.
    let mut s = cells(40, 5);
    s.anchor = Anchor::NE;
    s.at = Anchor::NE;
    s.row = 1;
    s.col = -2;
    assert_eq!(world.outer(&s), Rect::new(38, 1, 40, 5));
}

#[test]
fn centers_floor_on_odd_sizes() {
    let world = World::new(Rect::new(0, 0, 81, 25));
    // Screen center (40, 12), window center (10, 3).
    assert_eq!(world.outer(&cells(21, 7)), Rect::new(30, 9, 21, 7));
}

#[test]
fn a_screen_with_an_offset_origin_places_against_its_own_points() {
    let world = World::new(Rect::new(5, 3, 40, 10));
    let mut s = cells(10, 4);
    s.anchor = Anchor::SE;
    s.at = Anchor::SE;
    assert_eq!(world.outer(&s), Rect::new(35, 9, 10, 4));
}

#[test]
fn the_anchor_lands_on_a_different_point_of_the_target() {
    let mut world = World::new(SCREEN);
    world.panels.insert("input".into(), Rect::new(0, 20, 80, 4));
    // `relative = { panel = "input" }, anchor = "S", at = "N"`: sits on top.
    let mut s = spec(WinSize::Percent(100), WinSize::Cells(5));
    s.relative = Relative::Panel("input".into());
    s.anchor = Anchor::S;
    s.at = Anchor::N;
    assert_eq!(world.outer(&s), Rect::new(0, 15, 80, 5));
}

#[test]
fn a_cursor_target_is_the_one_cell_under_the_cursor() {
    let mut world = World::new(SCREEN);
    world.cursor = Some(Position::new(10, 5));
    let mut s = cells(20, 4);
    s.relative = Relative::Cursor;
    s.anchor = Anchor::NW;
    s.at = Anchor::SW;
    // The cell's SW point is (10, 6): the window starts on the next row.
    assert_eq!(world.outer(&s), Rect::new(10, 6, 20, 4));
    s.at = Anchor::SE;
    assert_eq!(world.outer(&s), Rect::new(11, 6, 20, 4));
}

#[test]
fn every_anchor_pair_against_a_panel_target() {
    let mut world = World::new(SCREEN);
    let panel = Rect::new(20, 8, 40, 8);
    world.panels.insert("side".into(), panel);
    for at in ANCHORS {
        for anchor in ANCHORS {
            let mut s = cells(6, 2);
            s.relative = Relative::Panel("side".into());
            s.at = at;
            s.anchor = anchor;
            let outer = world.outer(&s);
            let px = [20, 40, 60][column(at) as usize];
            let py = [8, 12, 16][line(at) as usize];
            let ox = [0, 3, 6][column(anchor) as usize];
            let oy = [0, 1, 2][line(anchor) as usize];
            assert_eq!(
                (outer.x, outer.y),
                (px - ox, py - oy),
                "at {at:?} anchor {anchor:?}"
            );
        }
    }
}

#[test]
fn a_window_target_is_that_windows_outer_rect() {
    let mut world = World::new(SCREEN);
    world.wins.insert(7, Rect::new(10, 2, 30, 10));
    let mut s = cells(30, 3);
    s.relative = Relative::Win(7);
    s.anchor = Anchor::NW;
    s.at = Anchor::SW;
    assert_eq!(world.outer(&s), Rect::new(10, 12, 30, 3));
}

#[test]
fn a_missing_target_gives_nothing_visible() {
    let mut world = World::new(SCREEN);
    world.panels.insert("gone".into(), Rect::new(0, 0, 0, 5));
    world.wins.insert(2, Rect::new(3, 3, 5, 0));
    for relative in [
        Relative::Cursor,
        Relative::Panel("nope".into()),
        Relative::Panel("gone".into()),
        Relative::Win(1),
        Relative::Win(2),
    ] {
        let mut s = cells(10, 3);
        s.relative = relative.clone();
        let rects = world.solve(&s);
        assert_eq!(rects, WinRects::default(), "{relative:?}");
        assert!(!rects.is_visible());
    }
}

// ---- sizes ----------------------------------------------------------------

#[test]
fn percent_sizes_are_of_the_target_and_of_the_screen_for_the_cursor() {
    let mut world = World::new(SCREEN);
    world.panels.insert("p".into(), Rect::new(0, 0, 40, 10));
    world.cursor = Some(Position::new(0, 0));
    let mut s = spec(WinSize::Percent(50), WinSize::Percent(50));
    assert_eq!(world.outer(&s).as_size(), (40, 12).into());
    s.relative = Relative::Panel("p".into());
    assert_eq!(world.outer(&s).as_size(), (20, 5).into());
    s.relative = Relative::Cursor;
    assert_eq!(world.outer(&s).as_size(), (40, 12).into());
}

#[test]
fn a_tiny_percent_of_a_small_target_is_still_one_cell() {
    let world = World::new(Rect::new(0, 0, 5, 3));
    let s = spec(WinSize::Percent(1), WinSize::Percent(1));
    assert_eq!(world.outer(&s).as_size(), (1, 1).into());
}

#[test]
fn clamp_order_is_min_then_max_then_screen() {
    let world = World::new(SCREEN);
    let mut s = cells(10, 2);
    s.min_width = Some(30);
    s.min_height = Some(6);
    assert_eq!(world.outer(&s).as_size(), (30, 6).into());
    // A max below the min wins: it is applied after.
    s.max_width = Some(WinLimit::Cells(20));
    s.max_height = Some(WinLimit::Percent(25));
    assert_eq!(world.outer(&s).as_size(), (20, 6).into());
    // The screen caps everything.
    let mut big = cells(500, 500);
    big.min_width = Some(600);
    assert_eq!(world.outer(&big), SCREEN);
}

#[test]
fn max_percent_limits_are_of_the_target() {
    let mut world = World::new(SCREEN);
    world.panels.insert("p".into(), Rect::new(0, 0, 40, 20));
    let mut s = cells(60, 20);
    s.relative = Relative::Panel("p".into());
    s.max_width = Some(WinLimit::Percent(50));
    s.max_height = Some(WinLimit::Percent(50));
    assert_eq!(world.outer(&s).as_size(), (20, 10).into());
}

#[test]
fn fit_gets_the_inner_room_and_the_window_adds_its_chrome() {
    let world = World::new(SCREEN);
    let mut s = spec(WinSize::Cells(40), WinSize::Fit);
    s.border = WinBorder::Rounded;
    s.padding = Padding {
        top: 1,
        right: 2,
        bottom: 1,
        left: 2,
    };
    s.max_height = Some(WinLimit::Cells(20));
    let mut asked = None;
    let rects = solve(&s, &world.ctx(), |w, h| {
        asked = Some((w, h));
        (999, 5)
    });
    // Exact on the fixed axis, the largest allowed on the fitted one.
    assert_eq!(asked, Some((40 - 2 - 4, 20 - 2 - 2)));
    // 5 content rows + 2 border + 2 padding; the width ignores the answer.
    assert_eq!(rects.outer.as_size(), (40, 9).into());
    assert_eq!(rects.inner, Rect::new(23, 10, 34, 5));
}

#[test]
fn fit_on_both_axes_shrinks_to_the_content_within_the_limits() {
    let world = World::new(SCREEN);
    let mut s = spec(WinSize::Fit, WinSize::Fit);
    s.border = WinBorder::Plain;
    s.max_width = Some(WinLimit::Cells(60));
    s.min_height = Some(6);
    let mut asked = None;
    let rects = solve(&s, &world.ctx(), |w, h| {
        asked = Some((w, h));
        (12, 1)
    });
    assert_eq!(asked, Some((58, 22)));
    assert_eq!(rects.outer.as_size(), (14, 6).into());
}

#[test]
fn fit_with_a_title_row_and_no_top_edge_counts_the_row() {
    let world = World::new(SCREEN);
    let mut s = spec(WinSize::Cells(20), WinSize::Fit);
    s.title = true;
    s.footer = true;
    let rects = solve(&s, &world.ctx(), |_, _| (20, 3));
    assert_eq!(rects.outer.height, 5);
    assert_eq!(rects.inner.height, 3);
}

#[test]
fn a_zero_size_is_not_visible() {
    let world = World::new(SCREEN);
    assert!(!world.solve(&cells(0, 5)).is_visible());
    let s = spec(WinSize::Fit, WinSize::Cells(3));
    assert!(!solve(&s, &world.ctx(), |_, _| (0, 0)).is_visible());
}

// ---- flip and clamp -------------------------------------------------------

#[test]
fn a_cursor_popup_that_overflows_below_flips_above() {
    let mut world = World::new(SCREEN);
    world.cursor = Some(Position::new(10, 21));
    let mut s = cells(20, 6);
    s.relative = Relative::Cursor;
    s.anchor = Anchor::NW;
    s.at = Anchor::SW;
    s.row = 1;
    // Below would start at 23; flipped, SW of the window sits on NW of the
    // cell, one row up.
    assert_eq!(world.outer(&s), Rect::new(10, 14, 20, 6));
}

#[test]
fn a_cursor_popup_that_overflows_right_flips_left() {
    let mut world = World::new(SCREEN);
    world.cursor = Some(Position::new(75, 2));
    let mut s = cells(20, 3);
    s.relative = Relative::Cursor;
    s.anchor = Anchor::NW;
    s.at = Anchor::SW;
    // Mirrored: the window's NE on the cell's SE, so it ends at column 76.
    assert_eq!(world.outer(&s), Rect::new(56, 3, 20, 3));
}

#[test]
fn a_flip_is_kept_only_when_it_overflows_less() {
    let mut world = World::new(SCREEN);
    // Row 3 of 24: 8 rows below overflow by 0, so no flip at all.
    world.cursor = Some(Position::new(0, 3));
    let mut s = cells(10, 8);
    s.relative = Relative::Cursor;
    s.anchor = Anchor::NW;
    s.at = Anchor::SW;
    assert_eq!(world.outer(&s).y, 4);
    // Row 12 with 20 rows: below overflows by 9, above by 8: flip, then shift.
    world.cursor = Some(Position::new(0, 12));
    s.height = WinSize::Cells(20);
    let outer = world.outer(&s);
    assert_eq!(outer, Rect::new(0, 0, 10, 20));
    // Row 10 with 20 rows: below overflows by 7, above by 10: no flip, shift.
    world.cursor = Some(Position::new(0, 10));
    assert_eq!(world.outer(&s), Rect::new(0, 4, 10, 20));
}

#[test]
fn a_panel_target_flips_and_negates_the_offset() {
    let mut world = World::new(SCREEN);
    world.panels.insert("top".into(), Rect::new(0, 0, 80, 2));
    // Above the panel, two rows up: off screen. Flipped: below it, two down.
    let mut s = cells(30, 4);
    s.relative = Relative::Panel("top".into());
    s.anchor = Anchor::S;
    s.at = Anchor::N;
    s.row = -2;
    assert_eq!(world.outer(&s), Rect::new(25, 4, 30, 4));
}

#[test]
fn an_editor_target_never_flips_it_shifts() {
    let world = World::new(SCREEN);
    let mut s = cells(20, 4);
    s.anchor = Anchor::NW;
    s.at = Anchor::SE;
    // Would start at (80, 24); shifted in, not mirrored to (60, 20).
    assert_eq!(world.outer(&s), Rect::new(60, 20, 20, 4));
    s.anchor = Anchor::SE;
    s.at = Anchor::NW;
    s.row = -5;
    s.col = -5;
    assert_eq!(world.outer(&s), Rect::new(0, 0, 20, 4));
}

#[test]
fn a_window_bigger_than_the_screen_is_cut_to_it() {
    let world = World::new(Rect::new(0, 0, 10, 4));
    let mut s = cells(30, 30);
    s.border = WinBorder::Rounded;
    let rects = world.solve(&s);
    assert_eq!(rects.outer, Rect::new(0, 0, 10, 4));
    assert_eq!(rects.inner, Rect::new(1, 1, 8, 2));
}

#[test]
fn tiny_screens_never_panic_and_stay_inside() {
    for (w, h) in [(0, 0), (1, 0), (0, 1), (1, 1), (2, 1), (1, 2), (3, 3)] {
        let screen = Rect::new(0, 0, w, h);
        let mut world = World::new(screen);
        world.cursor = Some(Position::new(0, 0));
        world.panels.insert("p".into(), screen);
        for relative in [
            Relative::Editor,
            Relative::Cursor,
            Relative::Panel("p".into()),
        ] {
            for anchor in ANCHORS {
                let mut s = spec(WinSize::Cells(5), WinSize::Fit);
                s.relative = relative.clone();
                s.anchor = anchor;
                s.at = anchor;
                s.border = WinBorder::Double;
                s.title = true;
                s.footer = true;
                s.padding = Padding {
                    top: 8,
                    right: 8,
                    bottom: 8,
                    left: 8,
                };
                let rects = solve(&s, &world.ctx(), |w, h| (w, h));
                if rects.is_visible() {
                    assert_eq!(rects.outer.intersection(screen), rects.outer);
                    assert_eq!(rects.inner.intersection(rects.outer), rects.inner);
                }
            }
        }
    }
}

// ---- the approval rect ----------------------------------------------------

#[test]
fn a_window_over_the_approval_card_moves_the_shortest_way_out() {
    let mut world = World::new(SCREEN);
    world.avoid = Some(Rect::new(0, 14, 80, 10));
    // Centered 20x6 at y 9 touches rows 14; moving up 1 clears it.
    assert_eq!(world.outer(&cells(20, 6)), Rect::new(30, 8, 20, 6));
}

#[test]
fn a_window_that_cannot_move_out_shrinks_into_the_largest_band() {
    let mut world = World::new(SCREEN);
    world.avoid = Some(Rect::new(0, 10, 80, 14));
    let mut s = cells(40, 20);
    s.border = WinBorder::Rounded;
    let rects = world.solve(&s);
    assert_eq!(rects.outer, Rect::new(20, 0, 40, 10));
    assert!(rects.outer.intersection(world.avoid.unwrap()).is_empty());
    assert_eq!(rects.inner.height, 8);
}

#[test]
fn a_window_is_hidden_when_the_approval_takes_the_screen() {
    let mut world = World::new(SCREEN);
    world.avoid = Some(SCREEN);
    assert!(!world.solve(&cells(5, 2)).is_visible());
    // Also an approval rect that reaches past the screen.
    world.avoid = Some(Rect::new(0, 0, 200, 200));
    assert!(!world.solve(&cells(5, 2)).is_visible());
}

#[test]
fn a_window_clear_of_the_approval_card_stays_put() {
    let mut world = World::new(SCREEN);
    world.avoid = Some(Rect::new(0, 18, 80, 6));
    let mut s = cells(30, 4);
    s.anchor = Anchor::NE;
    s.at = Anchor::NE;
    assert_eq!(world.outer(&s), Rect::new(50, 0, 30, 4));
}

#[test]
fn a_side_approval_rect_pushes_sideways_when_that_is_shorter() {
    let mut world = World::new(SCREEN);
    world.avoid = Some(Rect::new(50, 0, 30, 24));
    let mut s = cells(20, 6);
    s.anchor = Anchor::E;
    s.at = Anchor::E;
    s.col = -25;
    // At x 35..55, five cells into the avoided columns: moves left by five.
    assert_eq!(world.outer(&s), Rect::new(30, 9, 20, 6));
}

// ---- chrome rects ---------------------------------------------------------

#[test]
fn chrome_puts_the_title_on_the_top_edge_minus_the_corners() {
    let outer = Rect::new(10, 5, 20, 6);
    let rects = chrome_rects(outer, &WinBorder::Rounded, Padding::default(), true, true);
    assert_eq!(rects.title, Some(Rect::new(11, 5, 18, 1)));
    assert_eq!(rects.footer, Some(Rect::new(11, 10, 18, 1)));
    assert_eq!(rects.inner, Rect::new(11, 6, 18, 4));
}

#[test]
fn chrome_without_edges_gives_the_title_and_footer_rows_of_their_own() {
    let outer = Rect::new(0, 0, 20, 6);
    let rects = chrome_rects(outer, &WinBorder::None, Padding::default(), true, true);
    assert_eq!(rects.title, Some(Rect::new(0, 0, 20, 1)));
    assert_eq!(rects.footer, Some(Rect::new(0, 5, 20, 1)));
    assert_eq!(rects.inner, Rect::new(0, 1, 20, 4));
}

#[test]
fn a_horizontal_border_has_no_corners_so_the_title_spans_the_row() {
    let outer = Rect::new(0, 0, 20, 6);
    let rects = chrome_rects(
        outer,
        &WinBorder::Horizontal,
        Padding::default(),
        true,
        false,
    );
    assert_eq!(rects.title, Some(Rect::new(0, 0, 20, 1)));
    assert_eq!(rects.footer, None);
    assert_eq!(rects.inner, Rect::new(0, 1, 20, 4));
}

#[test]
fn custom_border_drops_the_sides_with_empty_edges() {
    let chars = ["", "", "", "|", "", "-", "", "|"].map(String::from);
    let border = WinBorder::Custom(Box::new(chars));
    assert_eq!(
        border.edges(),
        Edges {
            top: false,
            right: true,
            bottom: true,
            left: true
        }
    );
    let rects = chrome_rects(
        Rect::new(0, 0, 10, 5),
        &border,
        Padding::default(),
        true,
        false,
    );
    // No top edge: the title takes the first row between the sides.
    assert_eq!(rects.title, Some(Rect::new(1, 0, 8, 1)));
    assert_eq!(rects.inner, Rect::new(1, 1, 8, 3));
}

#[test]
fn padding_comes_off_all_four_sides() {
    let padding = Padding {
        top: 1,
        right: 2,
        bottom: 3,
        left: 4,
    };
    let rects = chrome_rects(
        Rect::new(0, 0, 20, 10),
        &WinBorder::Plain,
        padding,
        false,
        false,
    );
    assert_eq!(rects.inner, Rect::new(5, 2, 12, 4));
    // Too much padding leaves an empty inner rect inside the outer one.
    let rects = chrome_rects(
        Rect::new(0, 0, 4, 3),
        &WinBorder::Plain,
        padding,
        true,
        true,
    );
    assert!(rects.inner.is_empty());
    assert_eq!(rects.inner.intersection(rects.outer), rects.inner);
}

#[test]
fn a_one_row_window_keeps_its_title_and_drops_its_footer() {
    let rects = chrome_rects(
        Rect::new(0, 0, 10, 1),
        &WinBorder::Plain,
        Padding::default(),
        true,
        true,
    );
    assert_eq!(rects.title, Some(Rect::new(1, 0, 8, 1)));
    assert_eq!(rects.footer, None);
    assert!(rects.inner.is_empty());
}

// ---- docks ----------------------------------------------------------------

fn dock(side: Dock, size: WinSize) -> WinGeometry {
    let mut s = spec(size, size);
    s.dock = Some(side);
    s
}

#[test]
fn a_bottom_dock_takes_rows_from_the_layout() {
    let s = dock(Dock::Bottom, WinSize::Percent(30));
    let (layout, docks) = solve_docks(SCREEN, &[(1, &s)], false);
    assert_eq!(layout, Rect::new(0, 0, 80, 17));
    assert_eq!(
        docks,
        vec![(
            1,
            chrome_rects(
                Rect::new(0, 17, 80, 7),
                &WinBorder::None,
                Padding::default(),
                false,
                false
            )
        )]
    );
}

#[test]
fn docks_stack_in_open_order_each_on_what_is_left() {
    let top = dock(Dock::Top, WinSize::Cells(3));
    let left = dock(Dock::Left, WinSize::Cells(10));
    let bottom = dock(Dock::Bottom, WinSize::Percent(50));
    let right = dock(Dock::Right, WinSize::Cells(5));
    let (layout, docks) = solve_docks(
        SCREEN,
        &[(1, &top), (2, &left), (3, &bottom), (4, &right)],
        false,
    );
    let outers: Vec<(WinId, Rect)> = docks.iter().map(|(id, r)| (*id, r.outer)).collect();
    assert_eq!(
        outers,
        vec![
            (1, Rect::new(0, 0, 80, 3)),
            (2, Rect::new(0, 3, 10, 21)),
            // Half of the 21 rows left, beside the left dock.
            (3, Rect::new(10, 14, 70, 10)),
            (4, Rect::new(75, 3, 5, 11)),
        ]
    );
    assert_eq!(layout, Rect::new(10, 3, 65, 11));
}

#[test]
fn docks_yield_everything_while_an_approval_is_up() {
    let s = dock(Dock::Bottom, WinSize::Cells(8));
    let (layout, docks) = solve_docks(SCREEN, &[(1, &s), (2, &s)], true);
    assert_eq!(layout, SCREEN);
    assert_eq!(
        docks,
        vec![(1, WinRects::default()), (2, WinRects::default())]
    );
}

#[test]
fn a_dock_never_cuts_the_layout_below_its_minimum() {
    let s = dock(Dock::Bottom, WinSize::Percent(100));
    let (layout, docks) = solve_docks(SCREEN, &[(1, &s), (2, &s)], false);
    assert_eq!(layout.height, DOCK_LAYOUT_MIN_ROWS);
    assert_eq!(docks[0].1.outer.height, 24 - DOCK_LAYOUT_MIN_ROWS);
    // Nothing left for the second.
    assert!(!docks[1].1.is_visible());
    let s = dock(Dock::Left, WinSize::Cells(500));
    let (layout, _) = solve_docks(SCREEN, &[(1, &s)], false);
    assert_eq!(layout.width, DOCK_LAYOUT_MIN_COLS);
}

#[test]
fn a_dock_respects_its_limits_on_the_docked_axis() {
    let mut s = dock(Dock::Top, WinSize::Percent(80));
    s.max_height = Some(WinLimit::Cells(4));
    let (_, docks) = solve_docks(SCREEN, &[(1, &s)], false);
    assert_eq!(docks[0].1.outer, Rect::new(0, 0, 80, 4));
    let mut s = dock(Dock::Right, WinSize::Cells(2));
    s.min_width = Some(12);
    let (_, docks) = solve_docks(SCREEN, &[(1, &s)], false);
    assert_eq!(docks[0].1.outer, Rect::new(68, 0, 12, 24));
}

#[test]
fn a_dock_carries_its_chrome() {
    let mut s = dock(Dock::Bottom, WinSize::Cells(6));
    s.border = WinBorder::Horizontal;
    s.title = true;
    let (_, docks) = solve_docks(SCREEN, &[(1, &s)], false);
    let rects = docks[0].1;
    assert_eq!(rects.title, Some(Rect::new(0, 18, 80, 1)));
    assert_eq!(rects.inner, Rect::new(0, 19, 80, 4));
}

#[test]
fn docks_on_a_tiny_screen_are_hidden_not_negative() {
    let s = dock(Dock::Top, WinSize::Cells(3));
    let (layout, docks) = solve_docks(Rect::new(0, 0, 10, 2), &[(1, &s)], false);
    assert_eq!(layout, Rect::new(0, 0, 10, 2));
    assert!(!docks[0].1.is_visible());
}

// ---- properties -----------------------------------------------------------

fn anchor_strategy() -> impl Strategy<Value = Anchor> {
    proptest::sample::select(ANCHORS.to_vec())
}

fn size_strategy() -> impl Strategy<Value = WinSize> {
    prop_oneof![
        (0u16..200).prop_map(WinSize::Cells),
        (1u16..=100).prop_map(WinSize::Percent),
        Just(WinSize::Fit),
    ]
}

fn limit_strategy() -> impl Strategy<Value = Option<WinLimit>> {
    prop_oneof![
        Just(None),
        (0u16..200).prop_map(|n| Some(WinLimit::Cells(n))),
        (1u16..=100).prop_map(|p| Some(WinLimit::Percent(p))),
    ]
}

fn border_strategy() -> impl Strategy<Value = WinBorder> {
    prop_oneof![
        Just(WinBorder::None),
        Just(WinBorder::Plain),
        Just(WinBorder::Rounded),
        Just(WinBorder::Horizontal),
        proptest::collection::vec(proptest::bool::ANY, 8).prop_map(|on| {
            let chars: [String; 8] =
                std::array::from_fn(|i| if on[i] { "*".into() } else { String::new() });
            WinBorder::Custom(Box::new(chars))
        }),
    ]
}

fn rect_strategy() -> impl Strategy<Value = Rect> {
    (0u16..120, 0u16..60, 0u16..120, 0u16..60).prop_map(|(x, y, w, h)| Rect::new(x, y, w, h))
}

prop_compose! {
    fn geometry_strategy()(
        relative in prop_oneof![
            Just(Relative::Editor),
            Just(Relative::Cursor),
            Just(Relative::Panel("p".into())),
            Just(Relative::Win(1)),
        ],
        anchor in anchor_strategy(),
        at in anchor_strategy(),
        row in -512i16..=512,
        col in -512i16..=512,
        width in size_strategy(),
        height in size_strategy(),
        min_width in proptest::option::of(0u16..200),
        max_width in limit_strategy(),
        min_height in proptest::option::of(0u16..200),
        max_height in limit_strategy(),
        border in border_strategy(),
        pad in (0u16..=8, 0u16..=8, 0u16..=8, 0u16..=8),
        title in proptest::bool::ANY,
        footer in proptest::bool::ANY,
    ) -> WinGeometry {
        WinGeometry {
            relative, anchor, at, row, col, width, height,
            min_width, max_width, min_height, max_height, border,
            padding: Padding { top: pad.0, right: pad.1, bottom: pad.2, left: pad.3 },
            dock: None, title, footer,
        }
    }
}

fn inside(inner: Rect, outer: Rect) -> bool {
    inner.is_empty() || inner.intersection(outer) == inner
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn a_solved_window_stays_on_the_screen_and_off_the_approval_rect(
        spec in geometry_strategy(),
        screen in (0u16..20, 0u16..10, 0u16..200, 0u16..80)
            .prop_map(|(x, y, w, h)| Rect::new(x, y, w, h)),
        cursor in (0u16..220, 0u16..90),
        panel in rect_strategy(),
        win in rect_strategy(),
        avoid in proptest::option::of(rect_strategy()),
        fit in (0u16..300, 0u16..300),
    ) {
        let panels = HashMap::from([("p".to_string(), panel)]);
        let wins = HashMap::from([(1, win)]);
        let ctx = GeometryCtx {
            screen,
            cursor: Some(Position::new(cursor.0, cursor.1)),
            panels: &panels,
            wins: &wins,
            avoid,
        };
        let mut calls = 0;
        let rects = solve(&spec, &ctx, |_, _| { calls += 1; fit });
        prop_assert!(calls <= 1);
        if rects.is_visible() {
            prop_assert_eq!(rects.outer.intersection(screen), rects.outer);
            if let Some(avoid) = avoid {
                prop_assert!(rects.outer.intersection(avoid).is_empty(),
                    "{:?} overlaps {:?}", rects.outer, avoid);
            }
            prop_assert!(inside(rects.inner, rects.outer));
            for label in [rects.title, rects.footer].into_iter().flatten() {
                prop_assert!(inside(label, rects.outer));
                prop_assert!(label.intersection(rects.inner).is_empty());
            }
        } else {
            prop_assert_eq!(rects, WinRects::default());
        }
    }

    #[test]
    fn docks_and_the_layout_tile_the_screen_without_overlap(
        screen in (0u16..20, 0u16..10, 0u16..200, 0u16..80)
            .prop_map(|(x, y, w, h)| Rect::new(x, y, w, h)),
        docks in proptest::collection::vec(
            (0usize..4, size_strategy(), proptest::option::of(0u16..100), limit_strategy()),
            0..6,
        ),
        yield_all in proptest::bool::ANY,
    ) {
        let specs: Vec<WinGeometry> = docks
            .iter()
            .map(|(side, size, min, max)| {
                let side = [Dock::Top, Dock::Bottom, Dock::Left, Dock::Right][*side];
                let size = if *size == WinSize::Fit { WinSize::Cells(3) } else { *size };
                let mut s = dock(side, size);
                s.min_width = *min;
                s.min_height = *min;
                s.max_width = *max;
                s.max_height = *max;
                s.border = WinBorder::Rounded;
                s
            })
            .collect();
        let input: Vec<(WinId, &WinGeometry)> =
            specs.iter().enumerate().map(|(i, s)| (i as WinId, s)).collect();
        let (layout, solved) = solve_docks(screen, &input, yield_all);
        prop_assert_eq!(solved.len(), specs.len());
        if yield_all {
            prop_assert_eq!(layout, screen);
        }
        prop_assert!(inside(layout, screen));
        let shown: Vec<Rect> = solved.iter().filter(|(_, r)| r.is_visible()).map(|(_, r)| r.outer).collect();
        for (i, a) in shown.iter().enumerate() {
            prop_assert!(!yield_all);
            prop_assert!(inside(*a, screen));
            prop_assert!(a.intersection(layout).is_empty());
            for b in &shown[i + 1..] {
                prop_assert!(a.intersection(*b).is_empty());
            }
        }
        let covered: u32 = shown.iter().map(|r| r.area()).sum::<u32>() + layout.area();
        prop_assert_eq!(covered, screen.area());
    }
}
