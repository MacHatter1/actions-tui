use ratatui::layout::{Position, Rect};

use crate::types::PanelId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitAxis {
    /// Place the first panel on the left and the second on the right.
    Horizontal,
    /// Place the first panel above the second.
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropZone {
    Center,
    Left,
    Right,
    Top,
    Bottom,
}

impl DropZone {
    /// For an edge drop, return the split axis and whether the source comes first.
    fn split(self) -> Option<(SplitAxis, bool)> {
        match self {
            Self::Center => None,
            Self::Left => Some((SplitAxis::Horizontal, true)),
            Self::Right => Some((SplitAxis::Horizontal, false)),
            Self::Top => Some((SplitAxis::Vertical, true)),
            Self::Bottom => Some((SplitAxis::Vertical, false)),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LayoutNode {
    Leaf(PanelId),
    Split {
        axis: SplitAxis,
        ratio: f32,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

impl LayoutNode {
    fn split(axis: SplitAxis, ratio: f32, first: Self, second: Self) -> Self {
        Self::Split {
            axis,
            ratio,
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    fn collect_rects(&self, area: Rect, rects: &mut Vec<(PanelId, Rect)>) {
        match self {
            Self::Leaf(panel) => rects.push((*panel, area)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (first_area, second_area) = split_rect(area, *axis, *ratio);
                first.collect_rects(first_area, rects);
                second.collect_rects(second_area, rects);
            }
        }
    }

    fn collect_panels(&self, panels: &mut Vec<PanelId>) {
        match self {
            Self::Leaf(panel) => panels.push(*panel),
            Self::Split { first, second, .. } => {
                first.collect_panels(panels);
                second.collect_panels(panels);
            }
        }
    }

    fn without(self, source: PanelId) -> Option<Self> {
        match self {
            Self::Leaf(panel) => (panel != source).then_some(self),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => match (first.without(source), second.without(source)) {
                (Some(first), Some(second)) => Some(Self::split(axis, ratio, first, second)),
                (remaining, None) | (None, remaining) => remaining,
            },
        }
    }

    fn find_panel_mut(&mut self, target: PanelId) -> Option<&mut Self> {
        match self {
            Self::Leaf(panel) if *panel == target => Some(self),
            Self::Leaf(_) => None,
            Self::Split { first, second, .. } => first
                .find_panel_mut(target)
                .or_else(|| second.find_panel_mut(target)),
        }
    }

    fn visit_panels_mut(&mut self, update: &mut impl FnMut(&mut PanelId)) {
        match self {
            Self::Leaf(panel) => update(panel),
            Self::Split { first, second, .. } => {
                first.visit_panels_mut(update);
                second.visit_panels_mut(update);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragState {
    pub source: PanelId,
    pub cursor: (u16, u16),
    pub hover_target: Option<(PanelId, DropZone)>,
}

#[derive(Debug, Clone, Copy)]
enum Preset {
    Dashboard,
    FocusLogs,
    Stacked,
}

impl Preset {
    fn tree(self) -> LayoutNode {
        use LayoutNode::Leaf;
        use PanelId::{Details, Jobs, Logs, Runs};
        use SplitAxis::{Horizontal, Vertical};

        match self {
            Self::Dashboard => LayoutNode::split(
                Horizontal,
                0.34,
                LayoutNode::split(Vertical, 0.48, Leaf(Runs), Leaf(Jobs)),
                LayoutNode::split(Vertical, 0.78, Leaf(Logs), Leaf(Details)),
            ),
            Self::FocusLogs => LayoutNode::split(
                Horizontal,
                0.25,
                LayoutNode::split(
                    Vertical,
                    1.0 / 3.0,
                    Leaf(Runs),
                    LayoutNode::split(Vertical, 0.5, Leaf(Jobs), Leaf(Details)),
                ),
                Leaf(Logs),
            ),
            Self::Stacked => LayoutNode::split(
                Vertical,
                0.5,
                LayoutNode::split(Vertical, 0.5, Leaf(Runs), Leaf(Jobs)),
                LayoutNode::split(Vertical, 0.5, Leaf(Logs), Leaf(Details)),
            ),
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Dashboard => Self::FocusLogs,
            Self::FocusLogs => Self::Stacked,
            Self::Stacked => Self::Dashboard,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PanelLayout {
    root: LayoutNode,
    preset: Preset,
}

impl PanelLayout {
    pub fn default_layout() -> Self {
        let preset = Preset::Dashboard;
        Self {
            root: preset.tree(),
            preset,
        }
    }

    pub fn compute_rects(&self, area: Rect) -> Vec<(PanelId, Rect)> {
        let mut rects = Vec::with_capacity(PanelId::ALL.len());
        self.root.collect_rects(
            Rect::new(area.x, area.y, area.width, area.height),
            &mut rects,
        );
        rects
    }

    pub fn panel_at(&self, area: Rect, col: u16, row: u16) -> Option<PanelId> {
        self.compute_rects(area)
            .into_iter()
            .find(|(_, rect)| rect.contains(Position::new(col, row)))
            .map(|(panel, _)| panel)
    }

    pub fn title_bar_panel_at(&self, area: Rect, col: u16, row: u16) -> Option<PanelId> {
        self.compute_rects(area)
            .into_iter()
            .find(|(_, rect)| row == rect.y && rect.contains(Position::new(col, row)))
            .map(|(panel, _)| panel)
    }

    /// Pick the closest edge within a quarter of the panel, using cell centers.
    /// At corners, horizontal edges win exact ties.
    pub fn drop_zone_for(&self, rect: Rect, col: u16, row: u16) -> DropZone {
        if !rect.contains(Position::new(col, row)) {
            return DropZone::Center;
        }

        let width = u64::from(rect.right() - rect.x);
        let height = u64::from(rect.bottom() - rect.y);
        // Express normalized cell-center distances with the same denominator.
        let span = 2 * width * height;
        let x = (2 * u64::from(col - rect.x) + 1) * height;
        let y = (2 * u64::from(row - rect.y) + 1) * width;
        [
            (x, DropZone::Left),
            (span - x, DropZone::Right),
            (y, DropZone::Top),
            (span - y, DropZone::Bottom),
        ]
        .into_iter()
        .filter(|(distance, _)| 4 * distance <= span)
        .min_by_key(|(distance, _)| *distance)
        .map_or(DropZone::Center, |(_, zone)| zone)
    }

    /// Show the destination within the current target rectangle.
    pub fn drop_preview_rect(&self, target_rect: Rect, zone: DropZone) -> Rect {
        let Some((axis, source_first)) = zone.split() else {
            return target_rect;
        };
        let (first, second) = split_rect(target_rect, axis, 0.5);
        if source_first { first } else { second }
    }

    pub fn move_panel(&mut self, source: PanelId, target: PanelId, zone: DropZone) -> bool {
        if source == target {
            return false;
        }
        let Some((axis, source_first)) = zone.split() else {
            return self.swap_panels(source, target);
        };

        let Some(mut root) = self.root.clone().without(source) else {
            return false;
        };
        let (first, second) = if source_first {
            (source, target)
        } else {
            (target, source)
        };
        let Some(target_node) = root.find_panel_mut(target) else {
            return false;
        };
        *target_node =
            LayoutNode::split(axis, 0.5, LayoutNode::Leaf(first), LayoutNode::Leaf(second));
        self.root = root;
        true
    }

    pub fn swap_panels(&mut self, a: PanelId, b: PanelId) -> bool {
        if a == b {
            return false;
        }

        self.root.visit_panels_mut(&mut |panel| {
            if *panel == a {
                *panel = b;
            } else if *panel == b {
                *panel = a;
            }
        });
        true
    }

    pub fn reset(&mut self) {
        *self = Self::default_layout();
    }

    pub fn cycle_preset(&mut self) {
        self.preset = self.preset.next();
        self.root = self.preset.tree();
    }

    pub fn panels(&self) -> Vec<PanelId> {
        let mut panels = Vec::with_capacity(PanelId::ALL.len());
        self.root.collect_panels(&mut panels);
        panels
    }
}

fn split_rect(area: Rect, axis: SplitAxis, ratio: f32) -> (Rect, Rect) {
    let ratio = ratio.clamp(0.15, 0.85);
    let width = area.right() - area.x;
    let height = area.bottom() - area.y;
    match axis {
        SplitAxis::Horizontal => {
            let first_width = (f32::from(width) * ratio).round() as u16;
            (
                Rect::new(area.x, area.y, first_width, height),
                Rect::new(area.x + first_width, area.y, width - first_width, height),
            )
        }
        SplitAxis::Vertical => {
            let first_height = (f32::from(height) * ratio).round() as u16;
            (
                Rect::new(area.x, area.y, width, first_height),
                Rect::new(area.x, area.y + first_height, width, height - first_height),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DropZone::{Bottom, Center, Left, Right, Top};
    use PanelId::{Details, Jobs, Logs, Runs};

    const ZONES: [DropZone; 5] = [Center, Left, Right, Top, Bottom];

    fn assert_all_panels(layout: &PanelLayout) {
        let panels = layout.panels();
        assert_eq!(panels.len(), PanelId::ALL.len());
        for panel in PanelId::ALL {
            assert_eq!(panels.iter().filter(|&&id| id == panel).count(), 1);
        }
    }

    fn assert_partition(layout: &PanelLayout, area: Rect) {
        let rects = layout.compute_rects(area);
        assert_eq!(rects.len(), PanelId::ALL.len());
        assert_eq!(
            rects.iter().map(|(_, rect)| rect.area()).sum::<u32>(),
            area.area()
        );
        for (index, (_, rect)) in rects.iter().enumerate() {
            assert!(rect.x >= area.x && rect.y >= area.y);
            assert!(rect.right() <= area.right() && rect.bottom() <= area.bottom());
            for (_, other) in &rects[index + 1..] {
                assert!(rect.intersection(*other).is_empty());
            }
        }
    }

    #[test]
    fn dashboard_tiles_the_area_in_traversal_order() {
        let layout = PanelLayout::default_layout();
        let area = Rect::new(7, 9, 100, 100);
        assert_all_panels(&layout);
        assert_partition(&layout, area);
        assert_eq!(layout.panels(), PanelId::ALL);
        assert_eq!(
            layout.compute_rects(area),
            [
                (Runs, Rect::new(7, 9, 34, 48)),
                (Jobs, Rect::new(7, 57, 34, 52)),
                (Logs, Rect::new(41, 9, 66, 78)),
                (Details, Rect::new(41, 87, 66, 22)),
            ]
        );
    }

    #[test]
    fn tiny_and_empty_areas_still_partition() {
        let mut layout = PanelLayout::default_layout();
        for _ in 0..3 {
            for (width, height) in [(0, 0), (0, 3), (3, 0), (1, 1), (3, 3)] {
                let area = Rect::new(5, 7, width, height);
                assert_partition(&layout, area);
                for (panel, rect) in layout.compute_rects(area) {
                    if !rect.is_empty() {
                        assert_eq!(layout.panel_at(area, rect.x, rect.y), Some(panel));
                        assert_eq!(layout.title_bar_panel_at(area, rect.x, rect.y), Some(panel));
                    }
                }
                if area.is_empty() {
                    assert_eq!(layout.panel_at(area, area.x, area.y), None);
                    assert_eq!(layout.title_bar_panel_at(area, area.x, area.y), None);
                }
            }
            layout.cycle_preset();
        }
        assert_partition(&layout, Rect::new(u16::MAX - 3, u16::MAX - 3, 3, 3));
    }

    #[test]
    fn split_ratios_clamp_at_both_limits() {
        let area = Rect::new(2, 4, 100, 100);
        for (ratio, size) in [(0.0, 15), (0.15, 15), (0.85, 85), (1.0, 85)] {
            let (left, right) = split_rect(area, SplitAxis::Horizontal, ratio);
            assert_eq!((left.width, right.width), (size, 100 - size));
            let (top, bottom) = split_rect(area, SplitAxis::Vertical, ratio);
            assert_eq!((top.height, bottom.height), (size, 100 - size));
        }
    }

    #[test]
    fn hit_testing_respects_title_rows_and_exclusive_edges() {
        let layout = PanelLayout::default_layout();
        let area = Rect::new(7, 9, 100, 100);
        for (panel, rect) in layout.compute_rects(area) {
            assert_eq!(layout.title_bar_panel_at(area, rect.x, rect.y), Some(panel));
            assert_eq!(
                layout.title_bar_panel_at(area, rect.right() - 1, rect.y),
                Some(panel)
            );
            assert_eq!(layout.title_bar_panel_at(area, rect.x, rect.y + 1), None);
            assert_eq!(layout.panel_at(area, rect.x, rect.y + 1), Some(panel));
            assert_eq!(
                layout.panel_at(area, rect.right() - 1, rect.bottom() - 1),
                Some(panel)
            );
        }
        assert_eq!(layout.panel_at(area, 41, 9), Some(Logs));
        assert_eq!(layout.title_bar_panel_at(area, 41, 9), Some(Logs));
        assert_eq!(layout.panel_at(area, 7, 57), Some(Jobs));
        assert_eq!(layout.title_bar_panel_at(area, 7, 57), Some(Jobs));
        assert_eq!(layout.panel_at(area, area.x, area.bottom()), None);
        assert_eq!(layout.panel_at(area, area.right(), area.y), None);
        assert_eq!(layout.title_bar_panel_at(area, area.right(), area.y), None);
    }

    #[test]
    fn drop_zones_use_nearest_quarter_edges() {
        let layout = PanelLayout::default_layout();
        let rect = Rect::new(10, 20, 10, 10);
        for (col, row, zone) in [
            (12, 25, Left),
            (17, 25, Right),
            (15, 22, Top),
            (15, 27, Bottom),
            (13, 25, Center),
            (16, 25, Center),
            (15, 23, Center),
            (15, 26, Center),
            (10, 20, Left),
            (19, 29, Right),
            (11, 20, Top),
            (9, 25, Center),
            (20, 25, Center),
        ] {
            assert_eq!(layout.drop_zone_for(rect, col, row), zone);
        }
        assert_eq!(layout.drop_zone_for(Rect::new(0, 0, 0, 3), 0, 0), Center);
        assert_eq!(layout.drop_zone_for(Rect::new(0, 0, 1, 1), 0, 0), Center);
        assert_eq!(layout.drop_zone_for(Rect::new(0, 0, 1, 3), 0, 0), Top);
        assert_eq!(layout.drop_zone_for(Rect::new(0, 0, 3, 1), 2, 0), Right);
    }

    #[test]
    fn previews_share_the_split_rounding() {
        let layout = PanelLayout::default_layout();
        let target = Rect::new(10, 20, 9, 7);
        for (zone, expected) in [
            (Center, target),
            (Left, Rect::new(10, 20, 5, 7)),
            (Right, Rect::new(15, 20, 4, 7)),
            (Top, Rect::new(10, 20, 9, 4)),
            (Bottom, Rect::new(10, 24, 9, 3)),
        ] {
            assert_eq!(layout.drop_preview_rect(target, zone), expected);
        }
        for zone in ZONES {
            assert!(
                layout
                    .drop_preview_rect(Rect::new(10, 20, 0, 0), zone)
                    .is_empty()
            );
        }
    }

    #[test]
    fn moves_preserve_all_panels_for_every_pair_and_zone() {
        let area = Rect::new(0, 0, 101, 71);
        for source in PanelId::ALL {
            for target in PanelId::ALL {
                for zone in ZONES {
                    let mut layout = PanelLayout::default_layout();
                    let original = layout.compute_rects(area);
                    assert_eq!(layout.move_panel(source, target, zone), source != target);
                    assert_all_panels(&layout);
                    assert_partition(&layout, area);

                    let moved = layout.compute_rects(area);
                    if source == target {
                        assert_eq!(moved, original);
                    } else if zone == Center {
                        let mut expected = original;
                        for (panel, _) in &mut expected {
                            if *panel == source {
                                *panel = target;
                            } else if *panel == target {
                                *panel = source;
                            }
                        }
                        assert_eq!(moved, expected);
                    } else {
                        let rect = |id| moved.iter().find(|(panel, _)| *panel == id).unwrap().1;
                        let source_rect = rect(source);
                        let target_rect = rect(target);
                        let combined = source_rect.union(target_rect);
                        assert_eq!(source_rect.area() + target_rect.area(), combined.area());
                        assert_eq!(layout.drop_preview_rect(combined, zone), source_rect);
                    }
                }
            }
        }
    }

    #[test]
    fn moving_a_sibling_collapses_its_old_split() {
        let area = Rect::new(0, 0, 100, 100);
        let mut layout = PanelLayout::default_layout();
        assert!(layout.move_panel(Runs, Jobs, Right));
        assert_eq!(
            layout.compute_rects(area),
            [
                (Jobs, Rect::new(0, 0, 17, 100)),
                (Runs, Rect::new(17, 0, 17, 100)),
                (Logs, Rect::new(34, 0, 66, 78)),
                (Details, Rect::new(34, 78, 66, 22)),
            ]
        );
    }

    #[test]
    fn repeated_moves_preserve_invariants() {
        let area = Rect::new(2, 4, 121, 81);
        let mut layout = PanelLayout::default_layout();
        for _ in 0..10 {
            for (source, target, zone) in [
                (Jobs, Runs, Right),
                (Logs, Jobs, Top),
                (Details, Runs, Bottom),
                (Runs, Logs, Left),
                (Jobs, Details, Center),
            ] {
                assert!(layout.move_panel(source, target, zone));
                assert_all_panels(&layout);
                assert_partition(&layout, area);
            }
        }
    }

    #[test]
    fn presets_cycle_and_reset_restores_dashboard() {
        let area = Rect::new(0, 0, 100, 100);
        let mut layout = PanelLayout::default_layout();
        let dashboard = layout.compute_rects(area);

        assert!(layout.swap_panels(Runs, Logs));
        assert!(!layout.swap_panels(Runs, Runs));
        assert_eq!(layout.panels(), [Logs, Jobs, Runs, Details]);
        layout.cycle_preset();
        assert_all_panels(&layout);
        assert_partition(&layout, area);
        let focus = layout.compute_rects(area);
        assert_eq!(focus.last(), Some(&(Logs, Rect::new(25, 0, 75, 100))));

        layout.cycle_preset();
        assert_all_panels(&layout);
        assert_partition(&layout, area);
        for (index, (panel, rect)) in layout.compute_rects(area).into_iter().enumerate() {
            assert_eq!(panel, PanelId::ALL[index]);
            assert_eq!(rect, Rect::new(0, index as u16 * 25, 100, 25));
        }
        layout.cycle_preset();
        assert_eq!(layout.compute_rects(area), dashboard);

        layout.cycle_preset();
        assert!(layout.move_panel(Logs, Details, Bottom));
        layout.reset();
        assert_eq!(layout.compute_rects(area), dashboard);
        layout.cycle_preset();
        assert_eq!(layout.compute_rects(area), focus);
    }
}
