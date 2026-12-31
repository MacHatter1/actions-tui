use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use anyhow::{Context, ensure};
use ratatui::layout::{Position, Rect};
use serde::{Deserialize, Serialize};

use crate::types::PanelId;

const MIN_SPLIT_RATIO: f32 = 0.15;
const MAX_SPLIT_RATIO: f32 = 0.85;
const MAX_LAYOUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LayoutNode {
    Leaf(PanelId),
    Split {
        axis: SplitAxis,
        ratio: f32,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

enum PanelResize {
    Missing,
    NeedsSplit,
    FoundSplit(bool),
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

    fn divider_at(
        &self,
        area: Rect,
        position: Position,
        path: &mut Vec<bool>,
    ) -> Option<DividerHandle> {
        let Self::Split {
            axis,
            ratio,
            first,
            second,
        } = self
        else {
            return None;
        };

        let (first_area, second_area) = split_rect(area, *axis, *ratio);
        let (child, child_area, in_second) = if first_area.contains(position) {
            (first, first_area, false)
        } else {
            (second, second_area, true)
        };
        path.push(in_second);
        let child_divider = child.divider_at(child_area, position, path);
        path.pop();

        child_divider.or_else(|| {
            let (coordinate, second_origin, nonempty) = match axis {
                SplitAxis::Horizontal => (
                    position.x,
                    second_area.x,
                    first_area.width > 0 && second_area.width > 0,
                ),
                SplitAxis::Vertical => (
                    position.y,
                    second_area.y,
                    first_area.height > 0 && second_area.height > 0,
                ),
            };
            let on_seam = nonempty && (second_origin - 1..=second_origin).contains(&coordinate);
            on_seam.then(|| DividerHandle {
                path: path.clone(),
                axis: *axis,
                split_area: area,
                grab_offset: (i32::from(coordinate) - i32::from(second_origin)) as i16,
            })
        })
    }

    fn resize_panel(&mut self, panel: PanelId, axis: SplitAxis, delta: f32) -> PanelResize {
        match self {
            Self::Leaf(id) if *id == panel => PanelResize::NeedsSplit,
            Self::Leaf(_) => PanelResize::Missing,
            Self::Split {
                axis: split_axis,
                ratio,
                first,
                second,
            } => {
                let (result, ratio_delta) = match first.resize_panel(panel, axis, delta) {
                    PanelResize::Missing => (second.resize_panel(panel, axis, delta), -delta),
                    result => (result, delta),
                };
                match result {
                    PanelResize::NeedsSplit if *split_axis == axis => {
                        PanelResize::FoundSplit(set_split_ratio(ratio, *ratio + ratio_delta))
                    }
                    result => result,
                }
            }
        }
    }

    fn normalize_ratios(&mut self) -> anyhow::Result<()> {
        if let Self::Split {
            ratio,
            first,
            second,
            ..
        } = self
        {
            ensure!(ratio.is_finite(), "split ratio must be finite");
            *ratio = ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
            first.normalize_ratios()?;
            second.normalize_ratios()?;
        }
        Ok(())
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DividerHandle {
    /// Path from the root, with `false` for the first child and `true` for the second.
    pub path: Vec<bool>,
    pub axis: SplitAxis,
    pub split_area: Rect,
    grab_offset: i16,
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

    pub fn compute_rects_with_zoom(
        &self,
        area: Rect,
        zoomed: Option<PanelId>,
    ) -> Vec<(PanelId, Rect)> {
        match zoomed {
            Some(panel) => vec![(panel, area)],
            None => self.compute_rects(area),
        }
    }

    pub fn divider_at(&self, area: Rect, col: u16, row: u16) -> Option<DividerHandle> {
        let area = Rect::new(area.x, area.y, area.width, area.height);
        let position = Position::new(col, row);
        if !area.contains(position) {
            return None;
        }
        self.root.divider_at(area, position, &mut Vec::new())
    }

    pub fn resize_divider(&mut self, handle: &DividerHandle, col: u16, row: u16) -> bool {
        let area = handle.split_area;
        if area.is_empty() {
            return false;
        }

        let mut node = &mut self.root;
        for &in_second in &handle.path {
            let LayoutNode::Split { first, second, .. } = node else {
                return false;
            };
            node = if in_second { second } else { first };
        }

        let LayoutNode::Split { axis, ratio, .. } = node else {
            return false;
        };
        if *axis != handle.axis {
            return false;
        }
        let (_, second_area) = split_rect(area, *axis, *ratio);
        let (coordinate, origin, second_origin, size) = match axis {
            SplitAxis::Horizontal => (col, area.x, second_area.x, area.width),
            SplitAxis::Vertical => (row, area.y, second_area.y, area.height),
        };
        let divider = f32::from(coordinate) - f32::from(handle.grab_offset);
        if divider == f32::from(second_origin) {
            return false;
        }
        set_split_ratio(ratio, (divider - f32::from(origin)) / f32::from(size))
    }

    /// Resize the nearest enclosing split on the given axis. Positive deltas grow the panel.
    pub fn resize_panel(&mut self, panel: PanelId, axis: SplitAxis, delta: f32) -> bool {
        !delta.is_nan()
            && matches!(
                self.root.resize_panel(panel, axis, delta),
                PanelResize::FoundSplit(true)
            )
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

    pub fn save_to_path(&self, path: &Path) -> anyhow::Result<()> {
        static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(0);

        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create layout directory {}", parent.display()))?;
        let json = serde_json::to_vec_pretty(&self.root).context("failed to serialize layout")?;
        let (temp_path, mut file) = loop {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let name = format!(".actions-tui-layout-{}-{id}.tmp", std::process::id());
            if path
                .file_name()
                .is_some_and(|target| target == name.as_str())
            {
                continue;
            }
            let temp_path = parent.join(name);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
            {
                Ok(file) => break (temp_path, file),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("failed to create temporary layout {}", temp_path.display())
                    });
                }
            }
        };

        let written = file.write_all(&json).and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&temp_path, path));
        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result.with_context(|| format!("failed to save layout {}", path.display()))
    }

    pub fn load_from_path(path: &Path) -> anyhow::Result<Self> {
        let mut json = Vec::new();
        File::open(path)
            .and_then(|file| {
                file.take(MAX_LAYOUT_BYTES as u64 + 1)
                    .read_to_end(&mut json)
            })
            .with_context(|| format!("failed to read layout {}", path.display()))?;
        ensure!(
            json.len() <= MAX_LAYOUT_BYTES,
            "layout {} exceeds {MAX_LAYOUT_BYTES} bytes",
            path.display()
        );
        let mut root: LayoutNode = serde_json::from_slice(&json)
            .with_context(|| format!("failed to parse layout {}", path.display()))?;
        let mut panels = Vec::with_capacity(PanelId::ALL.len());
        root.collect_panels(&mut panels);
        for panel in PanelId::ALL {
            ensure!(
                panels.iter().filter(|&&id| id == panel).count() == 1,
                "layout must contain panel {panel:?} exactly once"
            );
        }
        ensure!(
            panels.len() == PanelId::ALL.len(),
            "layout has extra panels"
        );
        root.normalize_ratios()?;
        Ok(Self {
            root,
            preset: Preset::Dashboard,
        })
    }

    pub fn default_config_path() -> Option<PathBuf> {
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|home| !home.is_empty())
                    .map(|home| PathBuf::from(home).join(".config"))
            })?;
        Some(config_dir.join("actions-tui").join("layout.json"))
    }
}

fn set_split_ratio(ratio: &mut f32, candidate: f32) -> bool {
    let candidate = candidate.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
    if *ratio == candidate {
        return false;
    }
    *ratio = candidate;
    true
}

fn split_rect(area: Rect, axis: SplitAxis, ratio: f32) -> (Rect, Rect) {
    let ratio = ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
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
    use SplitAxis::{Horizontal, Vertical};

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

    struct TempDirectory(PathBuf);

    impl TempDirectory {
        fn new() -> Self {
            static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

            loop {
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("actions-tui-layout-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("failed to create {}: {error}", path.display()),
                }
            }
        }

        fn layout_path(&self) -> PathBuf {
            self.0.join("config").join("layout.json")
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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
    fn zoom_fills_the_area_including_zero_dimensions() {
        let layout = PanelLayout::default_layout();
        for (width, height) in [(100, 80), (0, 80), (100, 0), (0, 0)] {
            let area = Rect::new(7, 9, width, height);
            assert_eq!(
                layout.compute_rects_with_zoom(area, None),
                layout.compute_rects(area)
            );
            for panel in PanelId::ALL {
                assert_eq!(
                    layout.compute_rects_with_zoom(area, Some(panel)),
                    [(panel, area)]
                );
            }
        }
    }

    #[test]
    fn divider_hit_testing_prefers_children_on_both_sides_of_the_root_seam() {
        let layout = PanelLayout::default_layout();
        let area = Rect::new(7, 9, 100, 100);
        let root = DividerHandle {
            path: vec![],
            axis: Horizontal,
            split_area: area,
            grab_offset: 0,
        };
        let left = DividerHandle {
            path: vec![false],
            axis: Vertical,
            split_area: Rect::new(7, 9, 34, 100),
            grab_offset: 0,
        };
        let right = DividerHandle {
            path: vec![true],
            axis: Vertical,
            split_area: Rect::new(41, 9, 66, 100),
            grab_offset: 0,
        };

        for (col, row, divider, grab_offset) in [
            (40, 9, &root, -1),
            (41, 108, &root, 0),
            (7, 56, &left, -1),
            (7, 57, &left, 0),
            (40, 56, &left, -1),
            (40, 57, &left, 0),
            (41, 86, &right, -1),
            (41, 87, &right, 0),
            (106, 86, &right, -1),
            (106, 87, &right, 0),
            (41, 57, &root, 0),
            (40, 87, &root, -1),
        ] {
            assert_eq!(
                layout.divider_at(area, col, row),
                Some(DividerHandle {
                    grab_offset,
                    ..divider.clone()
                })
            );
        }

        for (col, row) in [
            (39, 9),
            (42, 108),
            (7, 55),
            (7, 58),
            (106, 85),
            (106, 88),
            (6, 57),
            (107, 87),
            (40, 8),
            (41, 109),
        ] {
            assert_eq!(layout.divider_at(area, col, row), None);
        }
        for (width, height) in [(0, 100), (100, 0), (0, 0), (1, 1)] {
            let area = Rect::new(7, 9, width, height);
            assert_eq!(layout.divider_at(area, area.x, area.y), None);
        }
    }

    #[test]
    fn divider_grabs_preserve_the_split_until_the_pointer_moves() {
        let area = Rect::new(7, 9, 101, 101);
        for (col, row, dx, dy, panel) in [
            (40, 12, 1, 0, 0),
            (41, 12, 1, 0, 0),
            (42, 87, 0, 1, 2),
            (42, 88, 0, 1, 2),
        ] {
            let mut layout = PanelLayout::default_layout();
            let original = layout.root.clone();
            let before = layout.compute_rects(area);
            let handle = layout.divider_at(area, col, row).unwrap();
            assert!(!layout.resize_divider(&handle, col, row));
            assert_eq!(layout.root, original);
            assert_eq!(layout.compute_rects(area), before);

            assert!(layout.resize_divider(&handle, col + dx, row + dy));
            let after = layout.compute_rects(area);
            assert_eq!(after[panel].1.width, before[panel].1.width + dx);
            assert_eq!(after[panel].1.height, before[panel].1.height + dy);
        }
    }

    #[test]
    fn resizing_dividers_uses_their_own_axis_origin_and_limits() {
        let mut layout = PanelLayout::default_layout();
        let area = Rect::new(7, 9, 100, 100);
        let horizontal = layout.divider_at(area, 41, 9).unwrap();
        let vertical = layout.divider_at(area, 42, 87).unwrap();

        assert!(layout.resize_divider(&vertical, 0, 69));
        assert!(!layout.resize_divider(&vertical, 0, 69));
        assert_eq!(
            layout.compute_rects(area)[2],
            (Logs, Rect::new(41, 9, 66, 60))
        );
        assert!(layout.resize_divider(&vertical, 0, 0));
        assert!(!layout.resize_divider(&vertical, 0, 24));
        assert_eq!(layout.compute_rects(area)[2].1.height, 15);
        assert!(layout.resize_divider(&vertical, 0, 120));
        assert!(!layout.resize_divider(&vertical, 0, 94));
        assert_eq!(layout.compute_rects(area)[2].1.height, 85);

        assert!(layout.resize_divider(&horizontal, 72, 0));
        assert!(!layout.resize_divider(&horizontal, 72, 0));
        assert_eq!(layout.compute_rects(area)[0].1.width, 65);
        assert!(layout.resize_divider(&horizontal, 0, 0));
        assert!(!layout.resize_divider(&horizontal, 22, 0));
        assert_eq!(layout.compute_rects(area)[0].1.width, 15);
        assert!(layout.resize_divider(&horizontal, 120, 0));
        assert!(!layout.resize_divider(&horizontal, 92, 0));
        assert_eq!(layout.compute_rects(area)[0].1.width, 85);
    }

    #[test]
    fn resizing_rejects_empty_divider_areas_and_invalid_paths() {
        let mut layout = PanelLayout::default_layout();
        let original = layout.root.clone();
        let area = Rect::new(7, 9, 100, 100);
        for (col, row) in [(41, 9), (42, 87)] {
            let divider = layout.divider_at(area, col, row).unwrap();
            for (width, height) in [(0, 100), (100, 0), (0, 0)] {
                let empty = DividerHandle {
                    split_area: Rect::new(7, 9, width, height),
                    ..divider.clone()
                };
                assert!(!layout.resize_divider(&empty, col, row));
            }
        }
        for path in [vec![true, false], vec![true, false, true]] {
            let invalid = DividerHandle {
                path,
                axis: Vertical,
                split_area: area,
                grab_offset: 0,
            };
            assert!(!layout.resize_divider(&invalid, 42, 87));
        }
        let wrong_axis = DividerHandle {
            path: vec![],
            axis: Vertical,
            split_area: area,
            grab_offset: 0,
        };
        assert!(!layout.resize_divider(&wrong_axis, 41, 9));
        assert_eq!(layout.root, original);
    }

    #[test]
    fn keyboard_resize_grows_and_shrinks_panels_on_either_side() {
        let area = Rect::new(7, 9, 100, 100);
        for (panel, axis, index, initial) in [
            (Runs, Horizontal, 0, 34),
            (Logs, Horizontal, 2, 66),
            (Runs, Vertical, 0, 48),
            (Jobs, Vertical, 1, 52),
        ] {
            let mut layout = PanelLayout::default_layout();
            let size = |layout: &PanelLayout| {
                let rect = layout.compute_rects(area)[index].1;
                match axis {
                    Horizontal => rect.width,
                    Vertical => rect.height,
                }
            };
            assert_eq!(size(&layout), initial);
            assert!(layout.resize_panel(panel, axis, 0.10));
            assert_eq!(size(&layout), initial + 10);
            assert!(layout.resize_panel(panel, axis, -0.20));
            assert_eq!(size(&layout), initial - 10);
            assert!(!layout.resize_panel(panel, axis, 0.0));
            assert!(!layout.resize_panel(panel, axis, f32::NAN));
            assert_eq!(size(&layout), initial - 10);
        }
    }

    #[test]
    fn keyboard_resize_uses_the_nearest_split_even_at_its_limit() {
        let mut layout = PanelLayout {
            root: Preset::Stacked.tree(),
            preset: Preset::Stacked,
        };
        let area = Rect::new(7, 9, 100, 200);
        let initial = layout.compute_rects(area);
        assert!(!layout.resize_panel(Runs, Horizontal, 0.10));
        assert_eq!(layout.compute_rects(area), initial);

        assert!(layout.resize_panel(Jobs, Vertical, 1.0));
        assert!(!layout.resize_panel(Jobs, Vertical, 0.10));
        let grown = layout.compute_rects(area);
        assert_eq!((grown[0].1.height, grown[1].1.height), (15, 85));
        assert_eq!(grown[2..], initial[2..]);

        assert!(layout.resize_panel(Jobs, Vertical, -1.0));
        assert!(!layout.resize_panel(Jobs, Vertical, -0.10));
        let shrunk = layout.compute_rects(area);
        assert_eq!((shrunk[0].1.height, shrunk[1].1.height), (85, 15));
        assert_eq!(shrunk[2..], initial[2..]);
    }

    #[test]
    fn layout_json_round_trips_a_custom_layout_and_creates_parent_directories() {
        let directory = TempDirectory::new();
        let path = directory.layout_path();
        let mut layout = PanelLayout::default_layout();
        assert!(layout.move_panel(Runs, Jobs, Right));
        assert!(layout.resize_panel(Runs, Horizontal, 0.15));
        layout.save_to_path(&path).unwrap();

        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\n  \"Split\": {\n"));
        assert_eq!(
            serde_json::from_str::<LayoutNode>(&json).unwrap(),
            layout.root
        );
        let mut loaded = PanelLayout::load_from_path(&path).unwrap();
        assert_eq!(loaded.root, layout.root);
        loaded.cycle_preset();
        assert_eq!(loaded.root, Preset::FocusLogs.tree());
    }

    #[test]
    fn layout_save_atomically_replaces_an_existing_file() {
        let directory = TempDirectory::new();
        let path = directory.layout_path();
        let mut layout = PanelLayout::default_layout();
        layout.save_to_path(&path).unwrap();
        let original = layout.root.clone();
        let mut old_file = File::open(&path).unwrap();

        layout.cycle_preset();
        layout.save_to_path(&path).unwrap();
        assert_eq!(
            PanelLayout::load_from_path(&path).unwrap().root,
            layout.root
        );
        let mut old_json = Vec::new();
        old_file.read_to_end(&mut old_json).unwrap();
        assert_eq!(
            serde_json::from_slice::<LayoutNode>(&old_json).unwrap(),
            original
        );
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn layout_save_cleans_up_when_the_destination_cannot_be_replaced() {
        let directory = TempDirectory::new();
        let path = directory.layout_path();
        fs::create_dir_all(&path).unwrap();

        assert!(PanelLayout::default_layout().save_to_path(&path).is_err());
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn loading_layout_accepts_the_size_limit_and_rejects_an_extra_byte() {
        let directory = TempDirectory::new();
        let path = directory.layout_path();
        let layout = PanelLayout::default_layout();
        layout.save_to_path(&path).unwrap();
        let mut json = fs::read(&path).unwrap();
        json.resize(MAX_LAYOUT_BYTES, b' ');
        fs::write(&path, &json).unwrap();
        assert_eq!(
            PanelLayout::load_from_path(&path).unwrap().root,
            layout.root
        );

        json.push(b' ');
        fs::write(&path, &json).unwrap();
        let error = PanelLayout::load_from_path(&path).unwrap_err();
        assert!(error.to_string().contains("exceeds 65536 bytes"));
    }

    #[test]
    fn loading_layout_clamps_finite_ratios_at_every_level() {
        let directory = TempDirectory::new();
        let path = directory.layout_path();
        let layout = PanelLayout {
            root: LayoutNode::split(
                Horizontal,
                -1.0,
                LayoutNode::split(
                    Vertical,
                    1.5,
                    LayoutNode::Leaf(Runs),
                    LayoutNode::Leaf(Jobs),
                ),
                LayoutNode::split(
                    Vertical,
                    0.85,
                    LayoutNode::Leaf(Logs),
                    LayoutNode::Leaf(Details),
                ),
            ),
            preset: Preset::Dashboard,
        };
        layout.save_to_path(&path).unwrap();
        let loaded = PanelLayout::load_from_path(&path).unwrap();
        assert_eq!(
            loaded.root,
            LayoutNode::split(
                Horizontal,
                0.15,
                LayoutNode::split(
                    Vertical,
                    0.85,
                    LayoutNode::Leaf(Runs),
                    LayoutNode::Leaf(Jobs)
                ),
                LayoutNode::split(
                    Vertical,
                    0.85,
                    LayoutNode::Leaf(Logs),
                    LayoutNode::Leaf(Details)
                ),
            )
        );
    }

    #[test]
    fn loading_layout_rejects_duplicate_or_missing_panels() {
        let directory = TempDirectory::new();
        let path = directory.layout_path();
        let mut duplicate = PanelLayout::default_layout();
        *duplicate.root.find_panel_mut(Jobs).unwrap() = LayoutNode::Leaf(Runs);
        duplicate.save_to_path(&path).unwrap();
        let error = PanelLayout::load_from_path(&path).unwrap_err();
        assert!(error.to_string().contains("panel Runs exactly once"));

        let missing = PanelLayout {
            root: Preset::Dashboard.tree().without(Details).unwrap(),
            preset: Preset::Dashboard,
        };
        missing.save_to_path(&path).unwrap();
        let error = PanelLayout::load_from_path(&path).unwrap_err();
        assert!(error.to_string().contains("panel Details exactly once"));
    }

    #[test]
    fn loading_layout_rejects_nonfinite_ratios() {
        let directory = TempDirectory::new();
        let path = directory.layout_path();
        let mut layout = PanelLayout::default_layout();
        let LayoutNode::Split { second, .. } = &mut layout.root else {
            unreachable!()
        };
        let LayoutNode::Split { ratio, .. } = second.as_mut() else {
            unreachable!()
        };
        *ratio = f32::NAN;
        layout.save_to_path(&path).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(json.contains("\"ratio\": null"));
        assert!(PanelLayout::load_from_path(&path).is_err());
        for value in ["NaN", "1e39", "-1e39"] {
            let invalid = json.replace("\"ratio\": null", &format!("\"ratio\": {value}"));
            fs::write(&path, invalid).unwrap();
            assert!(PanelLayout::load_from_path(&path).is_err());
        }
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
