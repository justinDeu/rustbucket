//! Layout tree types, validation, and constraint solving.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

// ---------------------------------------------------------------------------
// Layout types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutSpec {
    pub id: String,
    pub root: LayoutNode,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LayoutNode {
    Split(SplitNode),
    Panel(PanelNode),
    Container(ContainerNode),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContainerNode {
    pub child: Box<LayoutNode>,
    pub constraint: PanelConstraint,
    pub max_width: Option<u16>,
    pub max_height: Option<u16>,
    pub align_x: ContainerAlignment,
    pub align_y: ContainerAlignment,
    pub padding: u16,
    pub when_callback: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContainerAlignment {
    #[default]
    Start,
    Center,
    End,
}

impl ContainerNode {
    fn inner(&self, area: ratatui::layout::Rect) -> ratatui::layout::Rect {
        let pad_x = self.padding.min(area.width / 2);
        let pad_y = self.padding.min(area.height / 2);
        let mut inner = ratatui::layout::Rect::new(
            area.x + pad_x,
            area.y + pad_y,
            area.width - 2 * pad_x,
            area.height - 2 * pad_y,
        );
        let width = self.max_width.unwrap_or(inner.width).min(inner.width);
        let height = self.max_height.unwrap_or(inner.height).min(inner.height);
        let offset = |free, alignment| match alignment {
            ContainerAlignment::Start => 0,
            ContainerAlignment::Center => free / 2,
            ContainerAlignment::End => free,
        };
        inner.x += offset(inner.width - width, self.align_x);
        inner.y += offset(inner.height - height, self.align_y);
        inner.width = width;
        inner.height = height;
        inner
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SplitNode {
    pub direction: SplitDirection,
    pub children: Vec<LayoutNode>,
    pub constraint: PanelConstraint,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PanelNode {
    pub panel_id: String,
    pub constraint: PanelConstraint,
    pub min_width: u16,
    pub min_height: u16,
    pub when_callback: Option<String>,
    /// Isolated Lua function source: `function(state, width) return rows end`.
    pub measure: Option<String>,
    /// Shrink a vertical leaf to this frame's prepared intrinsic rows.
    pub fit_content: bool,
    /// The leaf is skipped while no panel of its id is registered, instead
    /// of making the layout invalid. For panels of components that can be off.
    pub optional: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitDirection {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelConstraint {
    Grow(u16),
    Fixed(u16),
    Percent(u16),
}

// ---------------------------------------------------------------------------
// Layout registry
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct LayoutRegistry {
    layouts: BTreeMap<String, LayoutSpec>,
    /// Id of the layout `draw()` should solve. Selectable at runtime via
    /// `rb.ui.layout.activate(id)` or the `/layout <id>` command.
    active: String,
}

impl Default for LayoutRegistry {
    fn default() -> Self {
        Self {
            layouts: BTreeMap::new(),
            active: "default".to_string(),
        }
    }
}

impl LayoutRegistry {
    pub fn register(&mut self, spec: LayoutSpec) -> Result<(), LayoutError> {
        if self.layouts.contains_key(&spec.id) {
            return Err(LayoutError::DuplicateId {
                id: spec.id.clone(),
            });
        }
        self.validate_node(&spec.root)?;
        self.layouts.insert(spec.id.clone(), spec);
        Ok(())
    }

    pub fn replace(&mut self, spec: LayoutSpec) -> Result<(), LayoutError> {
        self.validate_node(&spec.root)?;
        self.layouts.insert(spec.id.clone(), spec);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&LayoutSpec> {
        self.layouts.get(id)
    }

    pub fn entries(&self) -> impl Iterator<Item = &LayoutSpec> {
        self.layouts.values()
    }

    /// Id of the currently active layout (defaults to `"default"`).
    pub fn active(&self) -> &str {
        &self.active
    }

    /// Make `id` the active layout. Returns `UnknownLayout` (leaving the
    /// current active layout unchanged) if no layout with that id is
    /// registered.
    pub fn activate(&mut self, id: &str) -> Result<(), LayoutError> {
        if !self.layouts.contains_key(id) {
            return Err(LayoutError::UnknownLayout { id: id.to_string() });
        }
        self.active = id.to_string();
        Ok(())
    }

    /// `(panel_id, when_callback_id)` pairs for every panel in `layout_id`
    /// that carries a `when` predicate, in tree order. Empty if the layout is
    /// unknown or no panel gates its visibility.
    /// The ids of the optional leaves of a layout.
    pub fn optional_panels(&self, layout_id: &str) -> Vec<String> {
        fn walk(node: &LayoutNode, out: &mut Vec<String>) {
            match node {
                LayoutNode::Container(container) => walk(&container.child, out),
                LayoutNode::Split(split) => split.children.iter().for_each(|c| walk(c, out)),
                LayoutNode::Panel(panel) if panel.optional => out.push(panel.panel_id.clone()),
                LayoutNode::Panel(_) => {}
            }
        }
        let mut out = Vec::new();
        if let Some(spec) = self.layouts.get(layout_id) {
            walk(&spec.root, &mut out);
        }
        out
    }

    pub fn when_callbacks(&self, layout_id: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(spec) = self.layouts.get(layout_id) {
            collect_when_callbacks(&spec.root, &mut out);
        }
        out
    }

    /// Drop one layout. The active one falls back to `default`.
    pub fn remove(&mut self, id: &str) {
        self.layouts.remove(id);
        if self.active == id {
            self.active = "default".to_string();
        }
    }

    pub fn clear(&mut self) {
        self.layouts.clear();
        self.active = "default".to_string();
    }

    pub fn is_empty(&self) -> bool {
        self.layouts.is_empty()
    }

    fn validate_node(&self, node: &LayoutNode) -> Result<(), LayoutError> {
        match node {
            LayoutNode::Container(container) => self.validate_node(&container.child)?,
            LayoutNode::Split(split) => {
                if split.children.is_empty() {
                    return Err(LayoutError::EmptySplit);
                }
                for child in &split.children {
                    self.validate_node(child)?;
                }
            }
            LayoutNode::Panel(_) => {
                // Panel existence is validated against PanelRegistry at
                // activation time, not at layout registration time, because
                // panels may be registered after layouts.
            }
        }
        Ok(())
    }

    /// Solve a layout into ratatui Rects given a terminal area.
    /// Returns a map from panel_id to Rect.
    pub fn solve(
        &self,
        layout_id: &str,
        area: ratatui::layout::Rect,
    ) -> Option<BTreeMap<String, ratatui::layout::Rect>> {
        self.solve_with_hidden(layout_id, area, &BTreeSet::new())
    }

    /// Solve a layout into ratatui Rects, excluding panels listed in
    /// `hidden`. Hidden panels receive no entry in the result and their
    /// space is redistributed to remaining siblings.
    pub fn solve_with_hidden(
        &self,
        layout_id: &str,
        area: ratatui::layout::Rect,
        hidden: &BTreeSet<String>,
    ) -> Option<BTreeMap<String, ratatui::layout::Rect>> {
        self.solve_measured(layout_id, area, hidden, &mut |_, _| None)
    }

    /// Resolve measurements at the width allocated by the parent split.
    /// A failed measurement (`None`) retains the declared constraint.
    pub fn solve_measured(
        &self,
        layout_id: &str,
        area: ratatui::layout::Rect,
        hidden: &BTreeSet<String>,
        measure: &mut impl FnMut(&PanelNode, u16) -> Option<u16>,
    ) -> Option<BTreeMap<String, ratatui::layout::Rect>> {
        self.solve_measured_checked(layout_id, area, hidden, measure)
            .ok()
            .flatten()
    }

    /// Like `solve_measured`, but reports ambiguous simultaneously visible leaves.
    pub fn solve_measured_checked(
        &self,
        layout_id: &str,
        area: ratatui::layout::Rect,
        hidden: &BTreeSet<String>,
        measure: &mut impl FnMut(&PanelNode, u16) -> Option<u16>,
    ) -> Result<Option<BTreeMap<String, ratatui::layout::Rect>>, LayoutError> {
        let Some(spec) = self.layouts.get(layout_id) else {
            return Ok(None);
        };
        let mut result = BTreeMap::new();
        self.solve_node(&spec.root, area, &mut result, hidden, measure)?;
        Ok(Some(result))
    }

    fn solve_node(
        &self,
        node: &LayoutNode,
        area: ratatui::layout::Rect,
        result: &mut BTreeMap<String, ratatui::layout::Rect>,
        hidden: &BTreeSet<String>,
        measure: &mut impl FnMut(&PanelNode, u16) -> Option<u16>,
    ) -> Result<(), LayoutError> {
        if is_fully_hidden(node, hidden) {
            return Ok(());
        }
        match node {
            LayoutNode::Container(container) => {
                self.solve_node(
                    &container.child,
                    container.inner(area),
                    result,
                    hidden,
                    measure,
                )?;
            }
            LayoutNode::Split(split) => {
                // Measure vertical leaves before allocating rows. Horizontal
                // constraints continue to describe widths, never heights.
                let mut children = split.children.clone();
                let mut hidden = hidden.clone();
                if split.direction == SplitDirection::Vertical {
                    for child in &mut children {
                        if let LayoutNode::Panel(panel) = child
                            && !hidden.contains(&panel.panel_id)
                            && !panel
                                .when_callback
                                .as_ref()
                                .is_some_and(|key| hidden.contains(key))
                            && panel.measure.is_some()
                            && !panel.fit_content
                        {
                            if let Some(height) = measure(panel, area.width) {
                                if height == 0 {
                                    hidden.insert(panel.panel_id.clone());
                                } else {
                                    panel.constraint =
                                        PanelConstraint::Fixed(height.min(area.height));
                                }
                            }
                            // The leaf must not measure a second time.
                            panel.measure = None;
                        }
                        // A fitted leaf with a fixed height is a ceiling:
                        // its rows are known before the split, so the rows
                        // it does not need go to the growing siblings.
                        // Fixed siblings below it keep their place.
                        if let LayoutNode::Panel(panel) = child
                            && panel.fit_content
                            && !hidden.contains(&panel.panel_id)
                            && !panel
                                .when_callback
                                .as_ref()
                                .is_some_and(|key| hidden.contains(key))
                            && let PanelConstraint::Fixed(ceiling) = panel.constraint
                            && let Some(rows) = measure(panel, area.width)
                        {
                            if rows == 0 {
                                hidden.insert(panel.panel_id.clone());
                            } else {
                                panel.constraint = PanelConstraint::Fixed(rows.min(ceiling));
                            }
                            panel.fit_content = false;
                            panel.measure = None;
                        }
                    }
                }
                let visible: Vec<&LayoutNode> = children
                    .iter()
                    .filter(|c| !is_fully_hidden(c, &hidden))
                    .collect();

                if visible.is_empty() {
                    return Ok(());
                }

                let direction = match split.direction {
                    SplitDirection::Vertical => ratatui::layout::Direction::Vertical,
                    SplitDirection::Horizontal => ratatui::layout::Direction::Horizontal,
                };
                let constraints: Vec<ratatui::layout::Constraint> = visible
                    .iter()
                    .map(|child| match child {
                        LayoutNode::Panel(p) => p.constraint.to_ratatui(),
                        LayoutNode::Split(s) => s.constraint.to_ratatui(),
                        LayoutNode::Container(c) => c.constraint.to_ratatui(),
                    })
                    .collect();

                let rects = ratatui::layout::Layout::default()
                    .direction(direction)
                    .constraints(constraints)
                    .split(area);

                // Fit leaves keep their ordinary allocation as an upper bound.
                // Released space follows the siblings, not between transcript
                // and input, and cannot steal rows from fixed safety surfaces.
                let mut released = 0;
                for (child, rect) in visible.iter().zip(rects.iter()) {
                    let mut rect = *rect;
                    if split.direction == SplitDirection::Vertical {
                        rect.y = rect.y.saturating_sub(released);
                        if let LayoutNode::Panel(panel) = child
                            && panel.fit_content
                            && let Some(rows) = measure(panel, rect.width)
                        {
                            let height = rows.min(rect.height);
                            released += rect.height - height;
                            rect.height = height;
                        }
                    }
                    self.solve_node(child, rect, result, &hidden, measure)?;
                }
            }
            LayoutNode::Panel(panel) => {
                if !hidden.contains(&panel.panel_id) {
                    let mut area = area;
                    if panel.measure.is_some()
                        && !panel.fit_content
                        && let Some(height) = measure(panel, area.width)
                    {
                        if height == 0 {
                            return Ok(());
                        }
                        area.height = height.min(area.height);
                    }
                    if result.insert(panel.panel_id.clone(), area).is_some() {
                        return Err(LayoutError::Unsatisfiable {
                            reason: format!("panel '{}' is visible more than once", panel.panel_id),
                        });
                    }
                }
            }
        }
        Ok(())
    }
}

/// Collect `(panel_id, when_callback_id)` pairs from the subtree rooted at
/// `node`, preserving tree order.
fn collect_when_callbacks(node: &LayoutNode, out: &mut Vec<(String, String)>) {
    match node {
        LayoutNode::Container(container) => {
            if let Some(cb) = &container.when_callback {
                out.push((cb.clone(), cb.clone()));
            }
            collect_when_callbacks(&container.child, out);
        }
        LayoutNode::Panel(panel) => {
            if let Some(cb) = &panel.when_callback {
                out.push((panel.panel_id.clone(), cb.clone()));
            }
        }
        LayoutNode::Split(split) => {
            for child in &split.children {
                collect_when_callbacks(child, out);
            }
        }
    }
}

/// User hides apply to panel IDs; predicate hides apply only to their node's
/// callback ID, so an inactive occurrence cannot hide an active sibling.
fn is_fully_hidden(node: &LayoutNode, hidden: &BTreeSet<String>) -> bool {
    match node {
        LayoutNode::Container(c) => {
            c.when_callback
                .as_ref()
                .is_some_and(|key| hidden.contains(key))
                || is_fully_hidden(&c.child, hidden)
        }
        LayoutNode::Panel(p) => {
            hidden.contains(&p.panel_id)
                || p.when_callback
                    .as_ref()
                    .is_some_and(|key| hidden.contains(key))
        }
        LayoutNode::Split(s) => s.children.iter().all(|c| is_fully_hidden(c, hidden)),
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutError {
    DuplicateId { id: String },
    EmptySplit,
    UnknownPanel { panel_id: String },
    UnknownLayout { id: String },
    Unsatisfiable { reason: String },
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateId { id } => write!(f, "layout '{id}' already exists"),
            Self::EmptySplit => write!(f, "layout split has no children"),
            Self::UnknownPanel { panel_id } => {
                write!(f, "layout references unknown panel '{panel_id}'")
            }
            Self::UnknownLayout { id } => write!(f, "unknown layout '{id}'"),
            Self::Unsatisfiable { reason } => write!(f, "layout unsatisfiable: {reason}"),
        }
    }
}
impl std::error::Error for LayoutError {}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_default_layout() -> LayoutSpec {
        LayoutSpec {
            id: "default".into(),
            root: LayoutNode::Split(SplitNode {
                direction: SplitDirection::Vertical,
                constraint: PanelConstraint::Grow(1),
                children: vec![
                    LayoutNode::Panel(PanelNode {
                        panel_id: "transcript".into(),
                        constraint: PanelConstraint::Grow(1),
                        min_width: 0,
                        min_height: 5,
                        when_callback: None,
                        measure: None,
                        fit_content: false,
                        optional: false,
                    }),
                    LayoutNode::Panel(PanelNode {
                        panel_id: "statusline".into(),
                        constraint: PanelConstraint::Fixed(1),
                        min_width: 0,
                        min_height: 0,
                        when_callback: None,
                        measure: None,
                        fit_content: false,
                        optional: false,
                    }),
                    LayoutNode::Panel(PanelNode {
                        panel_id: "input".into(),
                        constraint: PanelConstraint::Fixed(3),
                        min_width: 0,
                        min_height: 0,
                        when_callback: None,
                        measure: None,
                        fit_content: false,
                        optional: false,
                    }),
                ],
            }),
            source: "test".into(),
        }
    }

    #[test]
    fn bounded_container_padding_alignment_and_duplicate_visibility() {
        use ratatui::layout::Rect;
        let child = transcript_only_layout("child").root;
        let container = ContainerNode {
            child: Box::new(child.clone()),
            constraint: PanelConstraint::Grow(1),
            max_width: Some(75),
            max_height: Some(10),
            align_x: ContainerAlignment::End,
            align_y: ContainerAlignment::Center,
            padding: 2,
            when_callback: None,
        };
        let mut reg = LayoutRegistry::default();
        reg.register(LayoutSpec {
            id: "bounded".into(),
            root: LayoutNode::Container(container),
            source: "test".into(),
        })
        .unwrap();
        assert_eq!(
            reg.solve("bounded", Rect::new(5, 7, 100, 30)).unwrap()["transcript"],
            Rect::new(28, 17, 75, 10)
        );
        for width in 0..6 {
            for height in 0..6 {
                let area = Rect::new(5, 7, width, height);
                let rect = reg.solve("bounded", area).unwrap()["transcript"];
                assert_eq!(rect.intersection(area), rect);
            }
        }
        reg.register(LayoutSpec {
            id: "duplicate".into(),
            source: "test".into(),
            root: LayoutNode::Split(SplitNode {
                direction: SplitDirection::Vertical,
                constraint: PanelConstraint::Grow(1),
                children: vec![child.clone(), child],
            }),
        })
        .unwrap();
        assert!(matches!(
            reg.solve_measured_checked(
                "duplicate",
                Rect::new(0, 0, 80, 24),
                &BTreeSet::new(),
                &mut |_, _| None
            ),
            Err(LayoutError::Unsatisfiable { .. })
        ));
    }

    #[test]
    fn duplicate_layout_fails() {
        let mut reg = LayoutRegistry::default();
        reg.register(make_default_layout()).unwrap();
        let err = reg.register(make_default_layout()).unwrap_err();
        assert!(matches!(err, LayoutError::DuplicateId { .. }));
    }

    #[test]
    fn empty_split_fails() {
        let spec = LayoutSpec {
            id: "bad".into(),
            root: LayoutNode::Split(SplitNode {
                direction: SplitDirection::Vertical,
                children: vec![],
                constraint: PanelConstraint::Grow(1),
            }),
            source: "test".into(),
        };
        let mut reg = LayoutRegistry::default();
        let err = reg.register(spec).unwrap_err();
        assert_eq!(err, LayoutError::EmptySplit);
    }

    fn panel(id: &str, constraint: PanelConstraint, fit: bool) -> LayoutNode {
        LayoutNode::Panel(PanelNode {
            panel_id: id.into(),
            constraint,
            min_width: 0,
            min_height: 0,
            when_callback: None,
            measure: None,
            fit_content: fit,
            optional: false,
        })
    }

    // A fitted leaf with a fixed height is a ceiling: the rows it does not
    // need go to the growing sibling, not to the end of the split.
    #[test]
    fn a_fitted_fixed_leaf_returns_unused_rows_to_the_growing_sibling() {
        let spec = LayoutSpec {
            id: "fit".into(),
            root: LayoutNode::Split(SplitNode {
                direction: SplitDirection::Vertical,
                constraint: PanelConstraint::Grow(1),
                children: vec![
                    panel("transcript", PanelConstraint::Grow(1), false),
                    panel("todo", PanelConstraint::Fixed(7), true),
                    panel("input", PanelConstraint::Fixed(3), false),
                    panel("statusline", PanelConstraint::Fixed(1), false),
                ],
            }),
            source: "test".into(),
        };
        let mut reg = LayoutRegistry::default();
        reg.register(spec).unwrap();
        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let solve = |rows: Option<u16>| {
            reg.solve_measured("fit", area, &BTreeSet::new(), &mut |p, _| {
                (p.panel_id == "todo").then_some(rows).flatten()
            })
            .unwrap()
        };

        let three = solve(Some(3));
        assert_eq!(three["todo"].height, 3);
        assert_eq!(three["transcript"].height, 24 - 3 - 3 - 1);
        assert_eq!(three["input"].bottom() + 1, 24);

        let none = solve(Some(0));
        assert!(!none.contains_key("todo"));
        assert_eq!(none["transcript"].height, 24 - 3 - 1);

        let big = solve(Some(40));
        assert_eq!(big["todo"].height, 7);

        // A failed measurement keeps the declared height.
        let failed = solve(None);
        assert_eq!(failed["todo"].height, 7);
    }

    #[test]
    fn layout_solve_distributes_rects() {
        let mut reg = LayoutRegistry::default();
        reg.register(make_default_layout()).unwrap();

        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let rects = reg.solve("default", area).unwrap();

        assert!(rects.contains_key("transcript"));
        assert!(rects.contains_key("statusline"));
        assert!(rects.contains_key("input"));

        // Total height should be 24.
        let total: u16 = rects.values().map(|r| r.height).sum();
        assert_eq!(total, 24);

        // Statusline should be 1 high, input should be 3 high.
        assert_eq!(rects.get("statusline").unwrap().height, 1);
        assert_eq!(rects.get("input").unwrap().height, 3);

        // Transcript gets the rest: 24 - 1 - 3 = 20.
        assert_eq!(rects.get("transcript").unwrap().height, 20);
    }

    #[test]
    fn nested_split_can_reserve_fixed_sidebar_width() {
        let spec = LayoutSpec {
            id: "sidebar".into(),
            root: LayoutNode::Split(SplitNode {
                direction: SplitDirection::Horizontal,
                constraint: PanelConstraint::Grow(1),
                children: vec![
                    LayoutNode::Panel(PanelNode {
                        panel_id: "transcript".into(),
                        constraint: PanelConstraint::Grow(1),
                        min_width: 0,
                        min_height: 0,
                        when_callback: None,
                        measure: None,
                        fit_content: false,
                        optional: false,
                    }),
                    LayoutNode::Split(SplitNode {
                        direction: SplitDirection::Vertical,
                        constraint: PanelConstraint::Fixed(32),
                        children: vec![
                            LayoutNode::Panel(PanelNode {
                                panel_id: "team_messages".into(),
                                constraint: PanelConstraint::Grow(1),
                                min_width: 0,
                                min_height: 0,
                                when_callback: None,
                                measure: None,
                                fit_content: false,
                                optional: false,
                            }),
                            LayoutNode::Panel(PanelNode {
                                panel_id: "run_progress".into(),
                                constraint: PanelConstraint::Fixed(6),
                                min_width: 0,
                                min_height: 0,
                                when_callback: None,
                                measure: None,
                                fit_content: false,
                                optional: false,
                            }),
                        ],
                    }),
                ],
            }),
            source: "test".into(),
        };
        let mut reg = LayoutRegistry::default();
        reg.register(spec).unwrap();

        let rects = reg
            .solve("sidebar", ratatui::layout::Rect::new(0, 0, 100, 30))
            .unwrap();
        assert_eq!(rects.get("team_messages").unwrap().width, 32);
        assert_eq!(rects.get("run_progress").unwrap().width, 32);
    }

    #[test]
    fn replace_allows_overwrite() {
        let mut reg = LayoutRegistry::default();
        reg.register(make_default_layout()).unwrap();

        let mut replacement = make_default_layout();
        replacement.root = LayoutNode::Split(SplitNode {
            direction: SplitDirection::Horizontal,
            constraint: PanelConstraint::Grow(1),
            children: vec![LayoutNode::Panel(PanelNode {
                panel_id: "transcript".into(),
                constraint: PanelConstraint::Grow(1),
                min_width: 50,
                min_height: 0,
                when_callback: None,
                measure: None,
                fit_content: false,
                optional: false,
            })],
        });
        reg.replace(replacement).unwrap();

        // Should have been replaced.
        let spec = reg.get("default").unwrap();
        match &spec.root {
            LayoutNode::Split(s) => {
                assert_eq!(s.direction, SplitDirection::Horizontal);
            }
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn clear_removes_all() {
        let mut reg = LayoutRegistry::default();
        reg.register(make_default_layout()).unwrap();
        reg.clear();
        assert!(reg.is_empty());
    }

    fn transcript_only_layout(id: &str) -> LayoutSpec {
        LayoutSpec {
            id: id.into(),
            root: LayoutNode::Panel(PanelNode {
                panel_id: "transcript".into(),
                constraint: PanelConstraint::Grow(1),
                min_width: 0,
                min_height: 0,
                when_callback: None,
                measure: None,
                fit_content: false,
                optional: false,
            }),
            source: "test".into(),
        }
    }

    #[test]
    fn activate_switches_the_solved_layout() {
        let mut reg = LayoutRegistry::default();
        reg.register(make_default_layout()).unwrap();
        reg.register(transcript_only_layout("minimal")).unwrap();

        let area = ratatui::layout::Rect::new(0, 0, 80, 24);

        // Default layout carries the statusline panel.
        let rects = reg.solve(reg.active(), area).unwrap();
        assert!(rects.contains_key("statusline"));

        // Activating the minimal layout changes what solves.
        reg.activate("minimal").unwrap();
        assert_eq!(reg.active(), "minimal");
        let rects = reg.solve(reg.active(), area).unwrap();
        assert!(rects.contains_key("transcript"));
        assert!(!rects.contains_key("statusline"));
    }

    #[test]
    fn activate_unknown_errors_and_keeps_current() {
        let mut reg = LayoutRegistry::default();
        reg.register(make_default_layout()).unwrap();
        let err = reg.activate("nope").unwrap_err();
        assert!(matches!(err, LayoutError::UnknownLayout { .. }));
        // Active layout is unchanged.
        assert_eq!(reg.active(), "default");
    }

    #[test]
    fn clear_resets_active_to_default() {
        let mut reg = LayoutRegistry::default();
        reg.register(make_default_layout()).unwrap();
        reg.register(transcript_only_layout("minimal")).unwrap();
        reg.activate("minimal").unwrap();
        reg.clear();
        assert_eq!(reg.active(), "default");
    }

    #[test]
    fn when_callbacks_collects_gated_panels_in_order() {
        let spec = LayoutSpec {
            id: "gated".into(),
            root: LayoutNode::Split(SplitNode {
                direction: SplitDirection::Vertical,
                constraint: PanelConstraint::Grow(1),
                children: vec![
                    LayoutNode::Panel(PanelNode {
                        panel_id: "transcript".into(),
                        constraint: PanelConstraint::Grow(1),
                        min_width: 0,
                        min_height: 0,
                        when_callback: None,
                        measure: None,
                        fit_content: false,
                        optional: false,
                    }),
                    LayoutNode::Panel(PanelNode {
                        panel_id: "sidebar".into(),
                        constraint: PanelConstraint::Fixed(3),
                        min_width: 0,
                        min_height: 0,
                        when_callback: Some("cb.sidebar".into()),
                        measure: None,
                        fit_content: false,
                        optional: false,
                    }),
                ],
            }),
            source: "test".into(),
        };
        let mut reg = LayoutRegistry::default();
        reg.register(spec).unwrap();

        let pairs = reg.when_callbacks("gated");
        assert_eq!(
            pairs,
            vec![("sidebar".to_string(), "cb.sidebar".to_string())]
        );
        // Panels without a predicate are omitted.
        assert!(reg.when_callbacks("missing").is_empty());
    }
}
