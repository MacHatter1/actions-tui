use std::{borrow::Cow, ops::Range};

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, StyledGrapheme},
    widgets::{Block, BorderType, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    layout::{DragState, DropZone},
    types::{
        Conclusion, Job, JobStep, JobsViewMode, ListHit, LogGroup, PanelId, RunStatus, ThemeMode,
        UiState, format_duration, workspace_area,
    },
};

struct Palette {
    background: Color,
    surface: Color,
    text: Color,
    bar: Color,
    bar_text: Color,
    bar_muted: Color,
    selected: Color,
    selected_text: Color,
    border: Color,
    muted: Color,
    dim: Color,
    running: Color,
    running_est: Color,
    dock_tint: Color,
    accent_ink: Color,
    accent: Color,
    good: Color,
    warning: Color,
    error: Color,
    warning_background: Color,
    error_background: Color,
}

impl Palette {
    fn new(theme: ThemeMode, truecolor: bool) -> Self {
        let dark = Self {
            background: Color::Indexed(234),
            surface: Color::Indexed(235),
            text: Color::Indexed(255),
            bar: Color::Indexed(236),
            bar_text: Color::Indexed(255),
            bar_muted: Color::Indexed(249),
            selected: Color::Indexed(238),
            selected_text: Color::Indexed(255),
            border: Color::Indexed(240),
            muted: Color::Indexed(249),
            dim: Color::Indexed(242),
            running: Color::Indexed(141),
            running_est: Color::Indexed(60),
            dock_tint: Color::Indexed(24),
            accent_ink: Color::Black,
            accent: Color::LightCyan,
            good: Color::LightGreen,
            warning: Color::LightYellow,
            error: Color::LightRed,
            warning_background: Color::Indexed(235),
            error_background: Color::Indexed(52),
        };
        match theme {
            ThemeMode::Auto => Self {
                background: Color::Reset,
                surface: Color::Reset,
                text: Color::Reset,
                selected: Color::Indexed(236),
                border: Color::DarkGray,
                muted: Color::DarkGray,
                accent: Color::Cyan,
                good: Color::Green,
                warning: Color::Yellow,
                error: Color::Red,
                warning_background: Color::Reset,
                error_background: Color::Reset,
                ..dark
            },
            ThemeMode::Dark if truecolor => Self {
                background: Color::Rgb(14, 17, 23),
                surface: Color::Rgb(20, 25, 34),
                bar: Color::Rgb(27, 34, 48),
                selected: Color::Rgb(38, 49, 69),
                border: Color::Rgb(43, 52, 68),
                text: Color::Rgb(230, 234, 242),
                bar_text: Color::Rgb(230, 234, 242),
                selected_text: Color::Rgb(230, 234, 242),
                muted: Color::Rgb(142, 154, 175),
                bar_muted: Color::Rgb(142, 154, 175),
                dim: Color::Rgb(82, 93, 115),
                accent: Color::Rgb(124, 199, 255),
                running: Color::Rgb(183, 156, 255),
                running_est: Color::Rgb(74, 63, 115),
                good: Color::Rgb(111, 208, 140),
                warning: Color::Rgb(242, 184, 75),
                error: Color::Rgb(255, 107, 112),
                warning_background: Color::Rgb(38, 30, 19),
                error_background: Color::Rgb(42, 21, 25),
                dock_tint: Color::Rgb(23, 48, 74),
                accent_ink: Color::Black,
            },
            ThemeMode::Dark => dark,
            ThemeMode::Light => Self {
                background: Color::Indexed(255),
                surface: Color::Indexed(231),
                text: Color::Indexed(233),
                bar: Color::Indexed(253),
                bar_text: Color::Indexed(233),
                bar_muted: Color::Indexed(239),
                selected: Color::Indexed(252),
                selected_text: Color::Indexed(233),
                border: Color::Indexed(244),
                muted: Color::Indexed(240),
                dim: Color::Indexed(245),
                running: Color::Indexed(55),
                running_est: Color::Indexed(104),
                dock_tint: Color::Indexed(153),
                accent_ink: Color::White,
                accent: Color::Indexed(24),
                good: Color::Indexed(22),
                warning: Color::Indexed(94),
                error: Color::Indexed(124),
                warning_background: Color::Indexed(230),
                error_background: Color::Indexed(224),
            },
        }
    }

    fn panel_fill(&self, focused: bool) -> Color {
        if focused {
            self.surface
        } else {
            self.background
        }
    }

    fn selection_fill(&self, focused: bool) -> Color {
        if focused { self.selected } else { self.bar }
    }

    fn chip(&self, text: &'static str) -> Span<'static> {
        Span::styled(text, Style::new().fg(self.accent).bg(self.bar))
    }

    fn muted<'a>(&self, text: impl Into<Cow<'a, str>>) -> Span<'a> {
        Span::styled(text, self.muted)
    }

    fn bar_muted<'a>(&self, text: impl Into<Cow<'a, str>>) -> Span<'a> {
        Span::styled(text, self.bar_muted)
    }
}

pub fn render(frame: &mut Frame<'_>, state: &UiState<'_>) {
    let area = frame.area();
    if area.is_empty() {
        return;
    }

    let palette = Palette::new(state.theme, state.truecolor);
    frame
        .buffer_mut()
        .set_style(area, Style::new().fg(palette.text).bg(palette.background));
    render_header(frame, row(area, 0), state, &palette);
    let rects = state
        .layout
        .compute_rects_with_zoom(workspace_area(area), state.zoomed);
    if area.height > 1 {
        render_footer(frame, row(area, area.height - 1), state, &palette, &rects);
    }

    for &(panel, rect) in &rects {
        if rect.is_empty() {
            continue;
        }
        let block = panel_block(panel, rect, state, &palette);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        if !inner.is_empty() {
            match panel {
                PanelId::Runs => render_runs(frame, inner, state, &palette),
                PanelId::Jobs => render_jobs(frame, inner, state, &palette),
                PanelId::Logs => render_logs(frame, inner, state, &palette),
                PanelId::Details => render_details(frame, inner, state, &palette),
            }
        }
        if state.drag.is_some_and(|drag| drag.source == panel) {
            frame
                .buffer_mut()
                .set_style(rect, Style::new().add_modifier(Modifier::DIM));
        }
    }

    if let Some(drag) = state.drag {
        let preview_label = drag.hover_target.and_then(|(target, zone)| {
            let (_, rect) = rects.iter().find(|&&(panel, _)| panel == target)?;
            render_drop_preview(
                frame,
                state.layout.drop_preview_rect(*rect, zone),
                zone,
                &palette,
            )
        });
        render_drag_ghost(frame, area, drag, preview_label);
    }
    if state.show_help {
        render_help(frame, area, state, &palette);
    } else if state.quick_switch_open {
        render_quick_switcher(frame, area, state, &palette);
    }
}

fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(area.x, area.y + offset, area.width, 1)
}

// Give the right-hand field its own cells so a long name cannot hide timing or progress.
fn render_columns(frame: &mut Frame<'_>, area: Rect, left: Line<'_>, right: Line<'_>) {
    let width = usize::from(area.width);
    let right_width = right.width().min(width.saturating_sub((width / 3).max(4))) as u16;
    let left_width = area.width - right_width;
    frame.render_widget(left, Rect::new(area.x, area.y, left_width, 1));
    frame.render_widget(
        right.right_aligned(),
        Rect::new(area.x + left_width, area.y, right_width, 1),
    );
}

fn bold(color: Color) -> Style {
    Style::new().fg(color).add_modifier(Modifier::BOLD)
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    frame
        .buffer_mut()
        .set_style(area, Style::new().fg(palette.bar_text).bg(palette.bar));

    let mut identity = vec![Span::styled(
        format!(" {}", state.repo_label),
        bold(palette.text),
    )];
    if let Some(run) = state.runs.get(state.selected_run) {
        identity.push(palette.bar_muted(format!(" › #{}", run.run_number)));
    }
    if let Some(job) = state.jobs.get(state.selected_job) {
        identity.extend([
            palette.bar_muted(" › "),
            Span::styled(job.name.as_str(), bold(palette.text)),
        ]);
    }
    if state.is_demo {
        identity.push(Span::styled("  [DEMO]", bold(palette.warning)));
    }
    if state.resize_active {
        identity.push(palette.bar_muted("  [RESIZING]"));
    }

    let mut indicators = Vec::new();
    if let Some(remaining) = state
        .rate_limit_remaining
        .filter(|&remaining| remaining <= 100)
    {
        indicators.push(Span::styled(
            format!("! API {remaining} left  "),
            bold(palette.warning),
        ));
    }
    indicators.push(if state.idle_mode {
        palette.bar_muted("○ IDLE 0% CPU ")
    } else {
        Span::styled("● LIVE ", bold(palette.good))
    });

    let mut identity = Line::from(identity);
    let indicators = Line::from(indicators);
    if let Some(error) = state.error_banner {
        let alert = [
            Span::styled(" ! ", bold(palette.error)),
            Span::styled(error, palette.error),
        ];
        if identity.width() + indicators.width() + Line::from(alert.to_vec()).width()
            < usize::from(area.width)
        {
            identity.spans.extend(alert);
        } else {
            identity = Line::from(alert.to_vec());
        }
    }
    render_columns(frame, area, identity, indicators);
}

fn panel_block(
    panel: PanelId,
    area: Rect,
    state: &UiState<'_>,
    palette: &Palette,
) -> Block<'static> {
    let focused = panel == state.focused;
    let title_style = if focused {
        bold(palette.text)
    } else {
        Style::new().fg(palette.muted)
    };
    let mut title = vec![Span::styled(
        format!(" {} {} ", panel.short_key(), panel.title()),
        title_style,
    )];
    if focused {
        title.push(Span::styled("⠿ ", palette.accent));
    }
    let inner = Block::bordered().inner(area);
    let jobs_done = (panel == PanelId::Jobs).then(|| {
        let done = state
            .jobs
            .iter()
            .filter(|job| job.status == RunStatus::Completed)
            .count();
        format!(" {done}/{} done ", state.jobs.len())
    });
    let mut available = usize::from(inner.width).saturating_sub(
        title.iter().map(Span::width).sum::<usize>()
            + jobs_done.as_deref().map_or(0, UnicodeWidthStr::width),
    );
    for (enabled, chip) in [
        (
            panel == PanelId::Jobs && is_waterfall(inner, state),
            " WATERFALL ",
        ),
        (state.zoomed == Some(panel), " ZOOM "),
        (panel == PanelId::Logs && state.log_wrap, " WRAP "),
        (panel == PanelId::Logs && state.errors_only, " FILTER "),
        (panel == PanelId::Logs && state.follow_log, " FOLLOW "),
    ] {
        if enabled && chip.len() < available {
            title.extend([palette.chip(chip), Span::raw(" ")]);
            available -= chip.len() + 1;
        }
    }

    let border = if focused {
        palette.accent
    } else {
        palette.border
    };
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .style(Style::new().bg(palette.panel_fill(focused)))
        .title(Line::from(title));
    if let Some(done) = jobs_done {
        block = block.title_top(Line::from(palette.muted(done)).right_aligned());
    }
    if panel == PanelId::Logs {
        let modes = [
            (state.log_wrap, "wrap"),
            (state.show_timestamps, "timestamps"),
            (state.follow_log, "follow"),
        ]
        .into_iter()
        .filter_map(|(enabled, label)| enabled.then_some(label))
        .collect::<Vec<_>>()
        .join(" · ");
        let count = if !state.search_active && !state.search_query.is_empty() {
            match_summary(state)
        } else {
            format!("{} lines", grouped_count(state.log.line_count()))
        };
        if !modes.is_empty() && modes.width() + count.width() + 4 <= usize::from(inner.width) {
            block = block.title_bottom(Line::from(palette.muted(format!(" {modes} "))));
        }
        block = block.title_bottom(Line::from(palette.muted(format!(" {count} "))).right_aligned());
    }
    block
}

fn grouped_count(count: usize) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + (digits.len() - 1) / 3);
    for (i, digit) in digits.bytes().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(char::from(digit));
    }
    grouped
}

fn count_label(count: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if count == 1 { singular } else { plural }
}

fn status_symbol(
    status: RunStatus,
    conclusion: Option<Conclusion>,
    state: &UiState<'_>,
    palette: &Palette,
) -> (&'static str, Color) {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    match conclusion {
        Some(Conclusion::Success) => ("✓", palette.good),
        Some(conclusion) if conclusion.is_failure() => ("✗", palette.error),
        Some(Conclusion::Cancelled) => ("⊘", palette.warning),
        Some(_) => ("○", palette.muted),
        None if status == RunStatus::InProgress => {
            let glyph = if state.idle_mode {
                "●"
            } else {
                SPINNER[state.spinner_frame % SPINNER.len()]
            };
            (glyph, palette.running)
        }
        None => ("○", palette.muted),
    }
}

fn status_glyph(
    status: RunStatus,
    conclusion: Option<Conclusion>,
    state: &UiState<'_>,
    palette: &Palette,
) -> Span<'static> {
    let (glyph, color) = status_symbol(status, conclusion, state, palette);
    Span::styled(glyph, bold(color))
}

fn selection_marker(selected: bool, focused: bool, palette: &Palette) -> Span<'static> {
    if selected {
        Span::styled(
            "▌",
            if focused {
                palette.accent
            } else {
                palette.muted
            },
        )
    } else {
        Span::raw(" ")
    }
}

fn record_timing(elapsed: u64, remaining: Option<u64>, palette: &Palette) -> Line<'static> {
    let mut line = Line::from(palette.muted(format!(" {} ", format_duration(elapsed))));
    if let Some(left) = remaining {
        line.spans.push(Span::styled(
            format!(" ~{} left ", format_duration(left)),
            palette.running,
        ));
    }
    line
}

fn render_runs(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    if state.runs.is_empty() {
        frame.render_widget(Line::from(palette.muted(" No workflow runs.")), area);
        return;
    }

    let focused = state.focused == PanelId::Runs;
    for item in run_rows(area, state) {
        let run = &state.runs[item.index];
        let selected = item.index == state.selected_run;
        let title = if run.display_title.is_empty() {
            &run.name
        } else {
            &run.display_title
        };
        let name = Line::from(vec![
            selection_marker(selected, focused, palette),
            status_glyph(run.status, run.conclusion, state, palette),
            Span::styled(format!(" #{} ", run.run_number), palette.muted),
            Span::styled(
                title.as_str(),
                if selected {
                    bold(palette.selected_text)
                } else {
                    Style::new()
                },
            ),
        ]);
        let branch = palette.muted(format!("   {}", run.head_branch));
        let mut timing = record_timing(
            run.elapsed_secs(state.now),
            run.remaining_secs(state.now),
            palette,
        );

        let first = row(area, item.offset);
        if selected {
            frame.buffer_mut().set_style(
                Rect {
                    height: item.height,
                    ..first
                },
                Style::new()
                    .fg(palette.selected_text)
                    .bg(palette.selection_fill(focused)),
            );
        }
        if item.height == 2 {
            frame.render_widget(name, first);
            render_columns(
                frame,
                row(area, item.offset + 1),
                Line::from(branch),
                timing,
            );
        } else {
            timing.spans.insert(0, branch);
            render_columns(frame, first, name, timing);
        }
    }
}

struct ListRow {
    index: usize,
    offset: u16,
    height: u16,
    expanded_height: u16,
}

fn list_rows(
    area: Rect,
    len: usize,
    selected: usize,
    height: u16,
    expanded_rows: usize,
) -> impl Iterator<Item = ListRow> {
    let expanded = expanded_rows.min(usize::from(area.height.saturating_sub(height))) as u16;
    let capacity = usize::from((area.height.saturating_sub(expanded) / height).max(1));
    let start = if selected < len {
        selected
            .saturating_sub(capacity / 2)
            .min(len.saturating_sub(capacity))
    } else {
        0
    };

    let mut offset = 0;
    (start..len).map_while(move |index| {
        if area.height - offset < height {
            return None;
        }
        let expanded_height = if index == selected {
            expanded.min(area.height - offset - height)
        } else {
            0
        };
        let row = ListRow {
            index,
            offset,
            height,
            expanded_height,
        };
        offset += height + expanded_height;
        Some(row)
    })
}

fn run_rows(area: Rect, state: &UiState<'_>) -> impl Iterator<Item = ListRow> {
    let height = if area.width < 78 && area.height >= 2 {
        2
    } else {
        1
    };
    list_rows(area, state.runs.len(), state.selected_run, height, 0)
}

fn is_waterfall(area: Rect, state: &UiState<'_>) -> bool {
    state.jobs_view == JobsViewMode::Waterfall && area.width >= 32
}

fn job_rows(area: Rect, state: &UiState<'_>) -> impl Iterator<Item = ListRow> {
    let waterfall = is_waterfall(area, state);
    let axis = u16::from(waterfall);
    let expanded = if waterfall {
        0
    } else {
        state
            .jobs
            .get(state.selected_job)
            .map_or(0, |job| job.steps.len())
    };
    list_rows(
        Rect {
            height: area.height.saturating_sub(axis),
            ..area
        },
        state.jobs.len(),
        state.selected_job,
        if waterfall { 2 } else { 1 },
        expanded,
    )
    .map(move |item| ListRow {
        offset: item.offset + axis,
        ..item
    })
}

#[allow(
    dead_code,
    reason = "Compatibility helper for callers that only select runs or jobs"
)]
pub(crate) fn item_index_at(
    panel: PanelId,
    rect: Rect,
    col: u16,
    row: u16,
    state: &UiState<'_>,
) -> Option<usize> {
    match list_hit_at(panel, rect, col, row, state)? {
        ListHit::Run(index) | ListHit::Job(index) => Some(index),
        ListHit::Step { .. } => None,
    }
}

pub(crate) fn list_hit_at(
    panel: PanelId,
    rect: Rect,
    col: u16,
    row: u16,
    state: &UiState<'_>,
) -> Option<ListHit> {
    let inner = Block::bordered().inner(rect);
    if !inner.contains(ratatui::layout::Position::new(col, row)) {
        return None;
    }
    let offset = row - inner.y;
    match panel {
        PanelId::Runs => run_rows(inner, state)
            .find(|item| (item.offset..item.offset + item.height).contains(&offset))
            .map(|item| ListHit::Run(item.index)),
        PanelId::Jobs => job_rows(inner, state).find_map(|item| {
            let within_item = offset.checked_sub(item.offset)?;
            if within_item < item.height {
                return Some(ListHit::Job(item.index));
            }
            let step = usize::from(within_item - item.height);
            let visible =
                visible_step_count(state.jobs[item.index].steps.len(), item.expanded_height);
            (step < visible).then_some(ListHit::Step {
                job: item.index,
                step,
            })
        }),
        PanelId::Logs | PanelId::Details => None,
    }
}

fn render_jobs(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    if state.jobs.is_empty() {
        frame.render_widget(
            Line::from(palette.muted(" No jobs available for this run.")),
            area,
        );
        return;
    }

    let timeline = is_waterfall(area, state).then(|| Timeline::new(area, state));
    if let Some(timeline) = &timeline {
        timeline.render_axis(frame, row(area, 0), palette);
    }

    let focused = state.focused == PanelId::Jobs;
    for item in job_rows(area, state) {
        let job = &state.jobs[item.index];
        let selected = item.index == state.selected_job;
        let first = row(area, item.offset);
        let name = Line::from(vec![
            selection_marker(selected, focused, palette),
            status_glyph(job.status, job.conclusion, state, palette),
            Span::raw(" "),
            Span::styled(
                job.name.as_str(),
                if selected {
                    bold(palette.text)
                } else {
                    Style::new()
                },
            ),
        ]);
        if selected {
            frame.buffer_mut().set_style(
                Rect {
                    height: item.height,
                    ..first
                },
                Style::new().bg(palette.selection_fill(focused)),
            );
        }

        let mut timing = if job.conclusion == Some(Conclusion::Skipped) {
            Line::from(palette.muted(" skipped "))
        } else if job.status.is_active() && job.status != RunStatus::InProgress {
            Line::from(palette.muted(if timeline.is_some() {
                " waiting "
            } else {
                " queued "
            }))
        } else {
            let mut timing = Line::from(palette.muted(format!(
                " {} ",
                format_duration(job.elapsed_secs(state.now))
            )));
            if let Some(eta) = job.remaining_secs(state.now) {
                timing.spans.push(Span::styled(
                    format!("~{} ", format_duration(eta)),
                    palette.running,
                ));
            }
            timing
        };
        if let Some(timeline) = &timeline {
            timeline.render_track(frame, row(area, item.offset + 1), job, palette);
        } else if job.status == RunStatus::InProgress {
            let cells = usize::from(area.width)
                .saturating_sub(timing.width() + name.width() + 1)
                .min(10);
            if cells > 0 {
                timing.spans.splice(
                    ..0,
                    std::iter::once(Span::raw(" ")).chain(job_progress(job, state, cells, palette)),
                );
            }
        }
        render_columns(frame, first, name, timing);
        if item.expanded_height > 0 {
            let steps_area = Rect {
                height: item.expanded_height,
                ..row(area, item.offset + item.height)
            };
            render_steps(frame, steps_area, &job.steps, state, palette);
        }
    }
}

fn job_progress(
    job: &Job,
    state: &UiState<'_>,
    cells: usize,
    palette: &Palette,
) -> [Span<'static>; 2] {
    const EIGHTHS: [char; 8] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    let eighths = (job.progress_ratio(state.now) * (cells * EIGHTHS.len()) as f64).floor() as usize;
    let solid = eighths / EIGHTHS.len();
    let partial = eighths % EIGHTHS.len();
    let mut filled = "█".repeat(solid);
    if partial > 0 {
        filled.push(EIGHTHS[partial - 1]);
    }
    [
        Span::styled(
            filled,
            Style::new().fg(palette.running).bg(palette.running_est),
        ),
        Span::styled(
            "░".repeat(cells - solid - usize::from(partial > 0)),
            palette.running_est,
        ),
    ]
}

struct Timeline {
    start: chrono::DateTime<chrono::Utc>,
    elapsed: u64,
    duration: u64,
    width: u16,
}

impl Timeline {
    fn new(area: Rect, state: &UiState<'_>) -> Self {
        let run = state.runs.get(state.selected_run);
        let start = run.map_or_else(
            || {
                state
                    .jobs
                    .iter()
                    .filter_map(|job| job.started_at)
                    .min()
                    .unwrap_or(state.now)
            },
            |run| run.run_started_at.unwrap_or(run.created_at),
        );
        let seconds = |end| Self::seconds_since(start, end);
        let elapsed = run.map_or_else(|| seconds(state.now), |run| run.elapsed_secs(state.now));
        let max_job_end = state
            .jobs
            .iter()
            .map(|job| {
                let actual = job.completed_at.map_or(0, seconds);
                let estimate = if job.status == RunStatus::InProgress {
                    job.started_at
                        .zip(job.estimated_duration_secs)
                        .map_or(0, |(start, duration)| {
                            seconds(start).saturating_add(duration)
                        })
                } else {
                    0
                };
                actual.max(estimate)
            })
            .max()
            .unwrap_or(0);
        let duration = elapsed
            .max(run.and_then(|run| run.estimated_duration_secs).unwrap_or(0))
            .max(max_job_end)
            .max(1);
        Self {
            start,
            elapsed,
            duration,
            width: area.width - 2,
        }
    }

    fn seconds_since(
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
    ) -> u64 {
        (end - start).num_seconds().max(0) as u64
    }

    fn column(&self, seconds: u64) -> u16 {
        (u128::from(seconds.min(self.duration)) * u128::from(self.width - 1)
            / u128::from(self.duration)) as u16
    }

    fn render_axis(&self, frame: &mut Frame<'_>, area: Rect, palette: &Palette) {
        let buffer = frame.buffer_mut();
        let x = area.x + 1;
        let now = self.column(self.elapsed);
        let mut previous = None;
        for tick in 0..=3 {
            let secs = (u128::from(self.duration) * tick / 3) as u64;
            if previous == Some(secs) {
                continue;
            }
            previous = Some(secs);
            let label = format_duration(secs);
            let label = label
                .split_once(' ')
                .map_or(label.as_str(), |(unit, _)| unit);
            let width = label.len() as u16;
            let mut col = self.column(secs).min(self.width - width);
            if (col..col + width).contains(&now) {
                col = if secs <= self.elapsed && now >= width {
                    now - width
                } else if now + width < self.width {
                    now + 1
                } else {
                    continue;
                };
            }
            buffer.set_string(x + col, area.y, label, palette.muted);
        }
        buffer[(x + now, area.y)]
            .set_symbol("▼")
            .set_fg(palette.accent);
    }

    fn render_track(&self, frame: &mut Frame<'_>, area: Rect, job: &Job, palette: &Palette) {
        let buffer = frame.buffer_mut();
        let now = self.column(self.elapsed);
        let queued = job.status.is_active() && job.status != RunStatus::InProgress;
        let seconds = |time| Self::seconds_since(self.start, time);
        let start_secs = job.started_at.map_or(0, seconds);
        let start = self.column(start_secs);
        let end = self
            .column(job.completed_at.map_or(self.elapsed, seconds))
            .max(start);
        let estimate_secs = job
            .estimated_duration_secs
            .map(|duration| start_secs.saturating_add(duration));
        for col in 0..self.width {
            let (symbol, color) = if col == now {
                ("┊", palette.accent)
            } else if queued {
                ("┄", palette.border)
            } else if job.started_at.is_none() || col < start {
                (" ", palette.border)
            } else if col <= end {
                let color = match job.status {
                    RunStatus::InProgress
                        if estimate_secs
                            .is_some_and(|secs| self.elapsed > secs && col > self.column(secs)) =>
                    {
                        palette.warning
                    }
                    RunStatus::InProgress => palette.running,
                    _ if job.is_failed() => palette.error,
                    _ if job.conclusion == Some(Conclusion::Success) => palette.good,
                    _ => palette.muted,
                };
                ("█", color)
            } else if job.status == RunStatus::InProgress
                && estimate_secs.is_some_and(|secs| col <= self.column(secs))
            {
                ("░", palette.running_est)
            } else {
                (" ", palette.border)
            };
            buffer[(area.x + 1 + col, area.y)]
                .set_symbol(symbol)
                .set_fg(color);
        }
    }
}

fn visible_step_count(total: usize, height: u16) -> usize {
    let available = usize::from(height);
    total.min(available) - usize::from(total > available && available > 1)
}

fn render_steps(
    frame: &mut Frame<'_>,
    area: Rect,
    steps: &[JobStep],
    state: &UiState<'_>,
    palette: &Palette,
) {
    let visible = visible_step_count(steps.len(), area.height);
    for (offset, step) in steps.iter().take(visible).enumerate() {
        let (glyph, color) = status_symbol(step.status, step.conclusion, state, palette);
        let highlighted = step.status == RunStatus::InProgress
            || step.conclusion.is_some_and(Conclusion::is_failure);
        let connector = if offset + 1 == steps.len() {
            "   └─ "
        } else {
            "   ├─ "
        };
        let label = Line::from(vec![
            Span::styled(connector, palette.dim),
            Span::styled(glyph, bold(color)),
            Span::raw(" "),
            Span::styled(
                step.name.as_str(),
                if highlighted {
                    bold(color)
                } else {
                    Style::new().fg(palette.muted)
                },
            ),
        ]);
        let duration = step.elapsed_secs(state.now).map_or_else(
            || palette.muted(" — "),
            |secs| palette.muted(format!(" {} ", format_duration(secs))),
        );
        render_columns(frame, row(area, offset as u16), label, Line::from(duration));
    }
    if visible < usize::from(area.height) && visible < steps.len() {
        let summary = Span::styled(
            format!("   └─ +{} more steps", steps.len() - visible),
            palette.dim,
        );
        frame.render_widget(Line::from(summary), row(area, visible as u16));
    }
}

fn source_line_at(state: &UiState<'_>, position: usize) -> Option<usize> {
    match state.visible_log_indices {
        Some(indices) => indices.get(position).copied(),
        None => (position < state.log.line_count()).then_some(position),
    }
}

fn folded_group<'a>(state: &UiState<'a>, line: usize) -> Option<&'a LogGroup> {
    if !state.errors_only && state.folded_groups.contains(&line) {
        state.log.group_at_start(line)
    } else {
        None
    }
}

fn sticky_group<'a>(state: &UiState<'a>, scroll: usize, height: u16) -> Option<&'a LogGroup> {
    if height < 10 || state.log_loading {
        return None;
    }
    let top = source_line_at(state, scroll)?;
    state
        .log
        .group_containing(top)
        .filter(|group| group.start_line < top)
}

const ERROR_DRAWER_MIN_WIDTH: u16 = 85;
const ERROR_DRAWER_WIDTH: u16 = 28;

struct LogViewport<'a> {
    stream: Rect,
    failure_rows: u16,
    sticky: Option<&'a LogGroup>,
    drawer: Rect,
    drawer_at_side: bool,
}

impl<'a> LogViewport<'a> {
    fn new(area: Rect, state: &UiState<'a>, scroll: usize) -> Self {
        let failure_rows = if !state.log_loading
            && state.failure_banner_visible
            && state
                .jobs
                .get(state.selected_job)
                .is_some_and(Job::is_failed)
            && !state.log.error_lines().is_empty()
            && area.height >= 2
            && area.width > 0
        {
            if state.failure_card_expanded && area.height >= 4 {
                3
            } else {
                1
            }
        } else {
            0
        };
        let sticky = sticky_group(state, scroll, area.height);
        let pinned = failure_rows + u16::from(sticky.is_some());
        let mut stream = Rect {
            y: area.y + pinned,
            height: area.height - pinned,
            ..area
        };
        let show_drawer =
            !state.log_loading && state.error_drawer_open && !state.log.error_lines().is_empty();
        let drawer_at_side = show_drawer && area.width >= ERROR_DRAWER_MIN_WIDTH;
        let mut drawer = Rect::default();
        if drawer_at_side {
            stream.width -= ERROR_DRAWER_WIDTH;
            drawer = Rect {
                x: stream.right(),
                width: ERROR_DRAWER_WIDTH,
                ..stream
            };
        } else if show_drawer {
            let rows =
                (state.log.error_lines().len().min(5) as u16).min(stream.height.saturating_sub(1));
            drawer = Rect {
                height: rows,
                ..stream
            };
            stream.y += rows;
            stream.height -= rows;
        }
        Self {
            stream,
            failure_rows,
            sticky,
            drawer,
            drawer_at_side,
        }
    }
}

pub(crate) fn log_stream_height(logs_rect: Rect, state: &UiState<'_>) -> usize {
    let inner = Block::bordered().inner(logs_rect);
    if inner.is_empty() {
        return 0;
    }
    usize::from(
        LogViewport::new(inner, state, state.log_scroll)
            .stream
            .height,
    )
}

pub(crate) fn log_stream_text_width(logs_rect: Rect, state: &UiState<'_>) -> usize {
    let inner = Block::bordered().inner(logs_rect);
    let stream = LogViewport::new(inner, state, state.log_scroll).stream;
    usize::from(
        log_body(stream)
            .width
            .saturating_sub(log_gutter(state.log.line_count())),
    )
}

fn log_body(area: Rect) -> Rect {
    Rect {
        width: area.width - u16::from(area.width >= 8),
        ..area
    }
}

fn log_gutter(count: usize) -> u16 {
    count.max(1).ilog10() as u16 + 5
}

pub(crate) fn last_log_page(rect: Rect, state: &UiState<'_>) -> usize {
    let inner = Block::bordered().inner(rect);
    let count = state.log.line_count();
    let total = state.visible_log_indices.map_or(count, <[usize]>::len);
    let base = LogViewport::new(inner, state, total).stream;
    if base.is_empty() {
        return total;
    }
    let width = usize::from(log_body(base).width.saturating_sub(log_gutter(count)));
    let height = usize::from(base.height);
    let mut used = 0;
    let mut next = None;
    let mut start = total.saturating_sub(1);
    for position in (0..total).rev() {
        let Some(index) = source_line_at(state, position) else {
            break;
        };
        let gap = usize::from(state.errors_only && next.is_some_and(|next| next > index + 1));
        let Some(budget) = height.checked_sub(used + gap).filter(|&budget| budget > 0) else {
            break;
        };
        let rows = if state.log_wrap && width > 0 && folded_group(state, index).is_none() {
            state
                .log
                .clean_line_with_timestamp(index, state.show_timestamps)
                .map_or(1, |text| wrapped_row_count(&text, width, budget))
        } else {
            1
        };
        if rows > budget {
            break;
        }
        used += gap + rows;
        next = Some(index);
        // A sticky header changes the height for this candidate only.
        if used <= usize::from(LogViewport::new(inner, state, position).stream.height) {
            start = position;
        }
    }
    start
}

fn wrapped_row_count(text: &str, width: usize, budget: usize) -> usize {
    let text = Span::raw(text);
    let (mut rows, mut column) = (1, 0);
    for (_, _, cells) in log_graphemes(&text).filter(|&(_, _, cells)| cells <= width) {
        if column + cells > width {
            rows += 1;
            if rows > budget {
                break;
            }
            column = 0;
        }
        column += cells;
    }
    rows
}

const ACTIVE_MATCH: Style = Style::new()
    .fg(Color::Black)
    .bg(Color::LightCyan)
    .add_modifier(Modifier::BOLD);
const OTHER_MATCH: Style = Style::new()
    .fg(Color::Black)
    .bg(Color::Indexed(229))
    .add_modifier(Modifier::BOLD);

fn error_band(frame: &mut Frame<'_>, area: Rect, palette: &Palette) {
    let buffer = frame.buffer_mut();
    buffer.set_style(
        area,
        Style::new().fg(palette.text).bg(palette.error_background),
    );
    for y in area.top()..area.bottom() {
        buffer[(area.x, y)].set_symbol("▌").set_fg(palette.error);
    }
}

fn failed_step(job: &Job) -> Option<&JobStep> {
    job.steps
        .iter()
        .find(|step| step.conclusion.is_some_and(Conclusion::is_failure))
}

fn error_headline(log: &crate::log_index::LogIndex, line: usize) -> String {
    match log.failure_summary(line) {
        Some(summary) => match summary.code {
            Some(code) => format!("{code}: {}", summary.headline),
            None => summary.headline,
        },
        None => log
            .clean_line(line)
            .map_or_else(String::new, Cow::into_owned),
    }
}

fn render_failure_card(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    let errors = state.log.error_lines();
    let selected = state.active_error_index.min(errors.len() - 1);
    let index = errors[selected];
    let summary = state.log.failure_summary(index);
    let expanded = area.height == 3;
    error_band(frame, area, palette);
    let content = Rect {
        x: area.x + 1,
        width: area.width - 1,
        ..area
    };
    let mut headline = vec![Span::styled(" ✗ ", bold(palette.error))];
    if let Some(summary) = &summary {
        if let Some(code) = &summary.code {
            headline.extend([
                Span::styled(format!(" {code} "), bold(palette.error).bg(palette.bar)),
                Span::raw(" "),
            ]);
        }
        headline.push(Span::styled(summary.headline.as_str(), bold(palette.text)));
        if let Some(location) = &summary.location {
            headline.push(palette.muted(" · "));
            let style = if expanded {
                Style::new()
                    .fg(palette.accent)
                    .add_modifier(Modifier::UNDERLINED)
            } else {
                Style::new().fg(palette.muted)
            };
            headline.push(Span::styled(location.as_str(), style));
        }
    } else {
        headline.push(Span::styled(
            error_headline(state.log, index),
            bold(palette.text),
        ));
    }
    let join = if expanded { " of " } else { "/" };
    let mut controls = vec![
        palette.muted(format!("{}{}{} ", selected + 1, join, errors.len())),
        Span::styled("‹N n› ", bold(palette.accent)),
    ];
    if !expanded {
        controls.extend(key_hints(&[("x", "card"), ("D", "list")], palette).spans);
    }
    render_columns(
        frame,
        row(content, 0),
        Line::from(headline),
        Line::from(controls),
    );

    if expanded {
        let source = summary
            .as_ref()
            .and_then(|summary| summary.source_line.as_deref())
            .map(Cow::Borrowed)
            .or_else(|| state.log.clean_line(index + 1))
            .unwrap_or_default();
        let mut context = vec![palette.muted(" "), Span::raw(source.trim())];
        if let Some(caret) = summary
            .as_ref()
            .and_then(|summary| summary.caret_line.as_deref())
        {
            context.push(Span::styled(format!("  {}", caret.trim()), palette.warning));
        }
        frame.render_widget(Line::from(context), row(content, 1));
        let job = &state.jobs[state.selected_job];
        let step = failed_step(job)
            .map(|step| step.name.as_str())
            .or_else(|| {
                state
                    .log
                    .group_containing(index)
                    .map(|group| group.title.as_str())
            })
            .unwrap_or(&job.name);
        let context = Line::from(palette.muted(format!(
            " {step} · failed after {}",
            format_duration(job.elapsed_secs(state.now))
        )));
        render_columns(
            frame,
            row(content, 2),
            context,
            key_hints(&[("y", "copy"), ("o", "open"), ("x", "collapse")], palette),
        );
    }
}

fn render_sticky_group(frame: &mut Frame<'_>, area: Rect, group: &LogGroup, palette: &Palette) {
    frame
        .buffer_mut()
        .set_style(area, Style::new().bg(palette.bar));
    let label = Line::from(vec![
        palette.muted(format!(" ▾ {}  ", grouped_count(group.start_line + 1))),
        Span::styled(group.title.as_str(), bold(palette.text)),
    ]);
    render_columns(
        frame,
        area,
        label,
        Line::from(palette.muted("[ / ] group · Enter fold ")),
    );
}

fn render_folded_group(buffer: &mut Buffer, area: Rect, group: &LogGroup, palette: &Palette) {
    let mut label = vec![
        Span::styled(" ▸ ", palette.accent),
        Span::styled(group.title.as_str(), bold(palette.text)),
        palette.muted(format!(
            " · {} lines folded",
            grouped_count(group.end_line - group.start_line)
        )),
    ];
    if group.error_count > 0 {
        label.push(Span::styled(
            format!(
                " · {} {}",
                grouped_count(group.error_count),
                count_label(group.error_count, "error", "errors")
            ),
            palette.error,
        ));
    }
    buffer.set_line(area.x, area.y, &Line::from(label), area.width);
}

fn render_error_drawer(
    frame: &mut Frame<'_>,
    area: Rect,
    side: bool,
    state: &UiState<'_>,
    palette: &Palette,
) {
    if area.is_empty() {
        return;
    }
    let errors = state.log.error_lines();
    let selected = state.error_drawer_selected.min(errors.len() - 1);
    frame
        .buffer_mut()
        .set_style(area, Style::new().fg(palette.text).bg(palette.bar));
    let heading = Line::from(Span::styled(
        format!(" Errors ({}/{}) ", selected + 1, errors.len()),
        bold(palette.error),
    ));
    let header_rows = u16::from(side);
    if side {
        frame.render_widget(heading.clone(), row(area, 0));
    }
    let stride = if side { 2 } else { 1 };
    let capacity = usize::from((area.height - header_rows) / stride);
    let start = selected
        .saturating_sub(capacity / 2)
        .min(errors.len().saturating_sub(capacity));
    for (offset, &index) in errors.iter().enumerate().skip(start).take(capacity) {
        let offset_in_drawer = (offset - start) as u16 * stride + header_rows;
        let first = row(area, offset_in_drawer);
        let active = offset == selected;
        let marker = if active { " › " } else { "   " };
        let color = if active {
            palette.accent
        } else {
            palette.muted
        };
        let number = Span::styled(format!("{marker}{}", grouped_count(index + 1)), bold(color));
        let headline = error_headline(state.log, index);
        let preview = Span::styled(
            format!("  {headline}"),
            if active { palette.error } else { palette.muted },
        );
        if active {
            frame.buffer_mut().set_style(
                Rect {
                    height: stride,
                    ..first
                },
                Style::new().bg(palette.selected),
            );
        }
        if side {
            frame.render_widget(Line::from(number), first);
            frame.render_widget(Line::from(preview), row(area, offset_in_drawer + 1));
        } else {
            let label = Line::from(vec![number, preview]);
            if offset == start {
                render_columns(frame, first, label, heading.clone());
            } else {
                frame.render_widget(label, first);
            }
        }
    }
}

fn render_logs(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    if state.log_loading {
        frame.render_widget(
            Line::from(Span::styled(" ◌ Loading job logs…", bold(palette.accent))),
            area,
        );
        return;
    }
    if state.log.is_empty() {
        let message = if state.jobs.get(state.selected_job).is_some() {
            " No output is available for this job yet."
        } else {
            " Select a job to view its logs."
        };
        frame.render_widget(Line::from(palette.muted(message)), area);
        return;
    }

    let viewport = LogViewport::new(area, state, state.log_scroll);
    if viewport.failure_rows > 0 {
        render_failure_card(
            frame,
            Rect {
                height: viewport.failure_rows,
                ..area
            },
            state,
            palette,
        );
    }
    if let Some(group) = viewport.sticky {
        render_sticky_group(frame, row(area, viewport.failure_rows), group, palette);
    }
    render_error_drawer(
        frame,
        viewport.drawer,
        viewport.drawer_at_side,
        state,
        palette,
    );

    let area = viewport.stream;
    if area.is_empty() {
        return;
    }
    let count = state.log.line_count();
    let total = state.visible_log_indices.map_or(count, <[usize]>::len);
    let query = (!state.search_active && !state.search_query.is_empty())
        .then(|| state.search_query.to_lowercase());
    let matches = if query.is_some() {
        state.search_matches
    } else {
        &[]
    };
    let active_match = state
        .current_search_match
        .and_then(|index| matches.get(index));
    let text_gutter = log_gutter(count);
    let gutter = usize::from(text_gutter - 4);
    let body = log_body(area);
    let buffer = frame.buffer_mut();
    let mut used_rows = 0;
    let mut first = None;
    let mut previous: Option<usize> = None;
    if total == 0 {
        buffer.set_line(
            body.x,
            body.y,
            &Line::from(palette.muted(" No errors in this log.")),
            body.width,
        );
    }
    for position in state.log_scroll..total {
        if used_rows == body.height {
            break;
        }
        let Some(idx) = source_line_at(state, position) else {
            break;
        };
        if state.errors_only
            && let Some(last) = previous
            && idx > last + 1
        {
            // Keep a separator with the line that follows it.
            if body.height - used_rows == 1 {
                break;
            }
            let gap = format!("··· {} lines hidden ···", grouped_count(idx - last - 1));
            buffer.set_stringn(
                body.x + 1,
                body.y + used_rows,
                gap,
                usize::from(body.width.saturating_sub(1)),
                palette.muted,
            );
            used_rows += 1;
        }

        if let Some(group) = folded_group(state, idx) {
            render_folded_group(buffer, row(body, used_rows), group, palette);
            used_rows += 1;
            first.get_or_insert(idx);
            previous = Some(idx);
            continue;
        }
        let Some(raw) = state.log.raw_line_with_ansi(idx, state.show_timestamps) else {
            continue;
        };
        let is_match = matches.binary_search(&idx).is_ok();
        let is_active = active_match == Some(&idx);
        let (marker, foreground, background) = if state.log.is_error_line(idx) {
            ("▶", palette.error, palette.error_background)
        } else if state.log.is_warning_line(idx) {
            ("!", palette.warning, palette.warning_background)
        } else {
            (
                if is_match { "◆" } else { " " },
                palette.text,
                palette.panel_fill(state.focused == PanelId::Logs),
            )
        };
        let base = Style::new().fg(foreground).bg(background);
        let line = LogLine::parse(raw, base);
        let highlight = query
            .as_deref()
            .filter(|_| is_match)
            .map(|query| (query, if is_active { ACTIVE_MATCH } else { OTHER_MATCH }));
        let right_area = Rect {
            y: body.y + used_rows,
            height: body.height - used_rows,
            ..body
        };
        let number = format!(" {:>gutter$} ", idx + 1);
        let horizontal_scroll = (!state.log_wrap).then_some(state.log_hscroll);
        let visible_rows = render_log_text(
            buffer,
            right_area,
            text_gutter,
            &line,
            highlight,
            horizontal_scroll,
            state.follow_log && position + 1 == total,
        );
        let number_style = if is_active {
            bold(palette.accent)
        } else {
            Style::new().fg(palette.dim)
        };
        let (x, y) = buffer.set_stringn(
            body.x,
            right_area.y,
            number,
            usize::from(body.width),
            base.patch(number_style),
        );
        let marker_color = if marker == "◆" {
            palette.accent
        } else {
            foreground
        };
        buffer.set_stringn(
            x,
            y,
            marker,
            usize::from(body.right() - x),
            base.patch(bold(marker_color)),
        );
        used_rows += visible_rows;
        first.get_or_insert(idx);
        previous = Some(idx);
    }

    if body.width < area.width {
        let minimap = Rect {
            x: body.right(),
            width: 1,
            ..area
        };
        render_log_minimap(
            buffer,
            minimap,
            state,
            matches,
            first.zip(previous),
            palette,
        );
    }
}

fn render_log_minimap(
    buffer: &mut Buffer,
    area: Rect,
    state: &UiState<'_>,
    matches: &[usize],
    visible: Option<(usize, usize)>,
    palette: &Palette,
) {
    let height = u128::from(area.height);
    let count = state.log.line_count() as u128;
    let project = |idx: usize| (idx as u128 * height / count) as u16;
    let thumb = visible.map(|(first, last)| {
        project(first)..=project(last + 1).saturating_sub(1).max(project(last))
    });
    let errors = state.log.error_lines();

    for offset in 0..area.height {
        // Invert the projection so each track row can query the sorted indexes directly.
        let first = (u128::from(offset) * count).div_ceil(height) as usize;
        let end = (u128::from(offset + 1) * count).div_ceil(height) as usize;
        let has_tick = |indices: &[usize]| {
            indices
                .get(indices.partition_point(|&idx| idx < first))
                .is_some_and(|&idx| idx < end)
        };
        let (symbol, color) = if has_tick(errors) {
            ("▪", palette.error)
        } else if has_tick(matches) {
            ("▪", palette.accent)
        } else if thumb.as_ref().is_some_and(|rows| rows.contains(&offset)) {
            ("┃", palette.accent)
        } else {
            ("│", palette.border)
        };
        buffer[(area.x, area.y + offset)]
            .set_symbol(symbol)
            .set_fg(color);
    }
}

struct LogLine<'a> {
    text: Cow<'a, str>,
    base: Style,
    style_changes: Vec<(usize, Style)>,
}

impl<'a> LogLine<'a> {
    fn parse(raw: &'a str, base: Style) -> Self {
        let Some(escape) = memchr::memchr(0x1b, raw.as_bytes()) else {
            return Self {
                text: Cow::Borrowed(raw),
                base,
                style_changes: Vec::new(),
            };
        };
        let mut text = String::with_capacity(raw.len());
        text.push_str(&raw[..escape]);
        let mut rest = &raw[escape + 1..];
        let mut style_changes = Vec::new();
        let mut style = Style::new();
        loop {
            let (sgr, tail) = strip_escape(rest);
            if let Some(parameters) = sgr {
                let next = apply_sgr(style, parameters);
                if next != style {
                    style = next;
                    style_changes.push((text.len(), base.patch(style)));
                }
            }
            let Some(escape) = memchr::memchr(0x1b, tail.as_bytes()) else {
                text.push_str(tail);
                break;
            };
            text.push_str(&tail[..escape]);
            rest = &tail[escape + 1..];
        }
        Self {
            text: Cow::Owned(text),
            base,
            style_changes,
        }
    }
}

// Consume complete terminal controls. Only a numeric SGR sequence affects the displayed style.
fn strip_escape(rest: &str) -> (Option<&str>, &str) {
    if let Some(csi) = rest.strip_prefix('[') {
        let end = csi
            .bytes()
            .take_while(|byte| (0x20..=0x3f).contains(byte))
            .count();
        let parameters = &csi[..end];
        if let Some(&final_byte) = csi
            .as_bytes()
            .get(end)
            .filter(|&&byte| (0x40..=0x7e).contains(&byte))
        {
            let sgr = (final_byte == b'm'
                && parameters
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b';'))
            .then_some(parameters);
            return (sgr, &csi[end + 1..]);
        }
        return (None, &csi[end..]);
    }
    if let Some(mut osc) = rest.strip_prefix(']') {
        while let Some(end) = memchr::memchr2(0x07, 0x1b, osc.as_bytes()) {
            let tail = &osc[end + 1..];
            if osc.as_bytes()[end] == 0x07 {
                return (None, tail);
            }
            if let Some(tail) = tail.strip_prefix('\\') {
                return (None, tail);
            }
            osc = tail;
        }
        return (None, "");
    }
    if let Some(payload) = rest.strip_prefix(['P', 'X', '^', '_']) {
        return (
            None,
            payload.split_once("\x1b\\").map_or("", |(_, tail)| tail),
        );
    }
    let end = rest
        .bytes()
        .take_while(|byte| (0x20..=0x2f).contains(byte))
        .count();
    let final_byte = rest
        .as_bytes()
        .get(end)
        .is_some_and(|byte| (0x30..=0x7e).contains(byte));
    (None, &rest[end + usize::from(final_byte)..])
}

fn apply_sgr(mut style: Style, parameters: &str) -> Style {
    const COLORS: [Color; 8] = [
        Color::Black,
        Color::Red,
        Color::Green,
        Color::Yellow,
        Color::Blue,
        Color::Magenta,
        Color::Cyan,
        Color::Gray,
    ];
    const BRIGHT: [Color; 8] = [
        Color::DarkGray,
        Color::LightRed,
        Color::LightGreen,
        Color::LightYellow,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::White,
    ];
    let mut parts = parameters.split(';').map(|part| {
        if part.is_empty() {
            Some(0)
        } else {
            part.parse::<u16>().ok()
        }
    });
    while let Some(part) = parts.next() {
        let Some(code) = part else { continue };
        match code {
            0 => style = Style::new(),
            1 => style = style.add_modifier(Modifier::BOLD),
            2 => style = style.add_modifier(Modifier::DIM),
            3 => style = style.add_modifier(Modifier::ITALIC),
            4 => style = style.add_modifier(Modifier::UNDERLINED),
            22 => style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => style = style.remove_modifier(Modifier::ITALIC),
            24 => style = style.remove_modifier(Modifier::UNDERLINED),
            30..=37 => style.fg = Some(COLORS[usize::from(code - 30)]),
            90..=97 => style.fg = Some(BRIGHT[usize::from(code - 90)]),
            39 => style.fg = None,
            40..=47 => style.bg = Some(COLORS[usize::from(code - 40)]),
            100..=107 => style.bg = Some(BRIGHT[usize::from(code - 100)]),
            49 => style.bg = None,
            38 | 48 => {
                if let Some(color) = extended_sgr_color(&mut parts) {
                    if code == 38 {
                        style.fg = Some(color);
                    } else {
                        style.bg = Some(color);
                    }
                }
            }
            _ => {}
        }
    }
    style
}

fn extended_sgr_color(parts: &mut impl Iterator<Item = Option<u16>>) -> Option<Color> {
    let mode = parts.next().flatten()?;
    let mut byte = || u8::try_from(parts.next().flatten()?).ok();
    match mode {
        5 => byte().map(Color::Indexed),
        2 => {
            let (r, g, b) = (byte(), byte(), byte());
            Some(Color::Rgb(r?, g?, b?))
        }
        _ => None,
    }
}

// Map the result of the same lowercase comparison as LogIndex::search to original UTF-8 offsets.
fn match_ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    let folded = text.to_lowercase();
    let matches = folded.match_indices(query);
    if text.is_ascii() {
        return matches
            .map(|(start, _)| start..start + query.len())
            .collect();
    }

    let mut offsets = text
        .char_indices()
        .scan(0, |folded_offset, (original, ch)| {
            let offset = (*folded_offset, original);
            *folded_offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
            Some(offset)
        })
        .peekable();
    let mut original = 0;
    matches
        .map(|(start, _)| {
            while let Some((_, offset)) = offsets.next_if(|&(folded, _)| folded <= start) {
                original = offset;
            }
            let first = original;
            while let Some((_, offset)) =
                offsets.next_if(|&(folded, _)| folded < start + query.len())
            {
                original = offset;
            }
            first..offsets.peek().map_or(text.len(), |&(_, offset)| offset)
        })
        .collect()
}

const MATCH_WINDOW_BYTES: usize = 256;
const MAX_MATCH_CONTEXT_BYTES: usize = 4 * 1024;

fn visible_match_window(
    text: &str,
    query: &str,
    start: usize,
    previous_end: usize,
) -> (Vec<Range<usize>>, usize) {
    // Include clipped matches on either side. A lowercase byte can represent up to four input
    // bytes, so bound the extra context independently of the log line length.
    let context = query.len().saturating_mul(4).min(MAX_MATCH_CONTEXT_BYTES);
    let from = text
        .ceil_char_boundary(start.saturating_sub(context))
        .max(previous_end);
    let end = text.ceil_char_boundary(start.saturating_add(MATCH_WINDOW_BYTES));
    let through = text.ceil_char_boundary(end.saturating_add(context));
    let mut ranges = match_ranges(&text[from..through], query);
    ranges.retain_mut(|range| {
        range.start += from;
        range.end += from;
        range.start < end && range.end > start
    });

    // Resume past any match already highlighted across this window's right edge.
    let next = ranges.last().map_or(end, |range| end.max(range.end));
    (ranges, next)
}

fn render_log_text(
    buffer: &mut Buffer,
    area: Rect,
    gutter: u16,
    line: &LogLine<'_>,
    highlight: Option<(&str, Style)>,
    horizontal_scroll: Option<usize>,
    follow_tail: bool,
) -> u16 {
    let background = Style {
        bg: line.base.bg,
        ..Style::new()
    };
    buffer.set_style(row(area, 0), background);
    let width = usize::from(area.width.saturating_sub(gutter));
    if width == 0 {
        return 1;
    }

    let mut matches = Vec::<Range<usize>>::new().into_iter().peekable();
    let mut next_match_window = 0;
    let mut changes = line.style_changes.iter().peekable();
    let mut style = line.base;
    let mut skip = horizontal_scroll.unwrap_or(0);
    let mut x = 0;
    let mut y = 0;
    let mut skip_rows = if follow_tail && horizontal_scroll.is_none() {
        wrapped_row_count(&line.text, width, usize::MAX).saturating_sub(usize::from(area.height))
    } else {
        0
    };
    let text = Span::raw(line.text.as_ref());
    for (start, symbol, cells) in log_graphemes(&text) {
        if skip > 0 {
            // A partially clipped wide glyph leaves its remaining cells blank.
            x = cells.saturating_sub(skip);
            skip = skip.saturating_sub(cells);
            continue;
        }
        if cells > width && horizontal_scroll.is_none() {
            continue;
        }
        if x + cells > width {
            x = 0;
            if skip_rows > 0 {
                skip_rows -= 1;
            } else if horizontal_scroll.is_some() || y + 1 == area.height {
                break;
            } else {
                y += 1;
                buffer.set_style(row(area, y), background);
            }
        }
        if skip_rows > 0 {
            x += cells;
            continue;
        }

        while let Some(&(_, next)) = changes.next_if(|&&(offset, _)| offset <= start) {
            style = next;
        }
        let mut glyph_style = style;
        if let Some((query, match_style)) = highlight {
            if start >= next_match_window {
                let (ranges, next) =
                    visible_match_window(&line.text, query, start, next_match_window);
                matches = ranges.into_iter().peekable();
                next_match_window = next;
            }
            while matches.next_if(|range| range.end <= start).is_some() {}
            if matches
                .peek()
                .is_some_and(|range| range.start < start + symbol.len())
            {
                glyph_style = match_style;
            }
        }
        buffer.set_stringn(
            area.x + gutter + x as u16,
            area.y + y,
            symbol,
            cells,
            glyph_style,
        );
        x += cells;
    }
    y + 1
}

fn log_graphemes<'a>(text: &'a Span<'_>) -> impl Iterator<Item = (usize, &'a str, usize)> {
    text.styled_graphemes(Style::new())
        .scan(0, |offset, StyledGrapheme { symbol, .. }| {
            let start = *offset;
            *offset += symbol.len();
            Some((start, symbol))
        })
        .filter(|(_, symbol)| !symbol.chars().any(char::is_control))
        .filter_map(|(start, symbol)| {
            let cells = symbol.width();
            (cells > 0).then_some((start, symbol, cells))
        })
}

fn detail_field<'a>(
    label: &'static str,
    value: impl Into<Cow<'a, str>>,
    palette: &Palette,
) -> Line<'a> {
    Line::from(vec![
        palette.muted(format!(" {label:<9}")),
        Span::raw(value),
    ])
}

fn render_details(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    let run = state.runs.get(state.selected_run);
    let job = state.jobs.get(state.selected_job);
    let mut offset = 0;
    if let Some(error) = state.log.first_error()
        && (job.is_some_and(Job::is_failed) || run.is_some_and(|run| run.is_failed()))
    {
        let first = row(area, 0);
        error_band(frame, first, palette);
        let inner = Rect {
            x: first.x + 1,
            width: first.width - 1,
            ..first
        };
        let mut context = vec![
            Span::styled(" ✗ ", bold(palette.error)),
            Span::styled(
                job.map(|job| job.name.as_str())
                    .or_else(|| run.map(|run| run.name.as_str()))
                    .unwrap_or_default(),
                bold(palette.text),
            ),
        ];
        if let Some(step) = job
            .and_then(failed_step)
            .map(|step| step.name.as_str())
            .or_else(|| {
                state
                    .log
                    .group_containing(error)
                    .map(|group| group.title.as_str())
            })
        {
            context.push(palette.muted(format!(" › {step}")));
        }
        let mut jump = key_hints(&[("e", "Jump")], palette);
        jump.spans.insert(
            0,
            palette.muted(format!(" · Ln {} ", grouped_count(error + 1))),
        );
        render_columns(frame, inner, Line::from(context), jump);
        offset = 1;
    } else if let Some(job) = job.filter(|job| job.is_active()) {
        let name = job
            .steps
            .iter()
            .find(|step| step.status == RunStatus::InProgress)
            .map_or(job.name.as_str(), |step| step.name.as_str());
        let active = Line::from(vec![
            Span::raw(" "),
            status_glyph(job.status, job.conclusion, state, palette),
            Span::styled(format!(" {name}"), bold(palette.text)),
        ]);
        let timing = record_timing(
            job.elapsed_secs(state.now),
            job.remaining_secs(state.now),
            palette,
        );
        render_columns(frame, row(area, 0), active, timing);
        offset = 1;
    } else if let Some(run) = run.filter(|run| run.is_active()) {
        let active = Line::from(vec![
            Span::raw(" "),
            status_glyph(run.status, run.conclusion, state, palette),
            Span::styled(format!(" {}", run.name), bold(palette.text)),
        ]);
        let timing = record_timing(
            run.elapsed_secs(state.now),
            run.remaining_secs(state.now),
            palette,
        );
        render_columns(frame, row(area, 0), active, timing);
        offset = 1;
    }
    let Some(run) = run else {
        if offset == 0 {
            frame.render_widget(
                Line::from(palette.muted(" Select a run to view its details.")),
                area,
            );
        }
        return;
    };
    let sha_end = run
        .head_sha
        .char_indices()
        .nth(7)
        .map_or(run.head_sha.len(), |(i, _)| i);
    let actions = Line::from(vec![
        palette.muted(" Actions  "),
        Span::styled("o", bold(palette.accent)),
        palette.muted(" open · "),
        Span::styled("y", bold(palette.accent)),
        palette.muted(" copy"),
    ]);
    let grid = [
        [
            detail_field("Workflow", run.name.as_str(), palette),
            detail_field("Run", format_duration(run.elapsed_secs(state.now)), palette),
        ],
        [
            detail_field("Branch", run.head_branch.as_str(), palette),
            detail_field("Commit", &run.head_sha[..sha_end], palette),
        ],
        [
            detail_field(
                "Runner",
                job.and_then(|job| job.runner_name.as_deref())
                    .unwrap_or("—"),
                palette,
            ),
            actions,
        ],
    ];
    for (line, [left, right]) in (offset..area.height).zip(grid) {
        let first = row(area, line);
        let width = area.width / 2;
        frame.render_widget(left, Rect { width, ..first });
        frame.render_widget(
            right,
            Rect {
                x: area.x + width,
                width: area.width - width,
                ..first
            },
        );
    }
}

fn render_drop_preview(
    frame: &mut Frame<'_>,
    area: Rect,
    zone: DropZone,
    palette: &Palette,
) -> Option<u16> {
    if area.is_empty() {
        return None;
    }

    let label = match zone {
        DropZone::Center => " ⇄ Swap ",
        DropZone::Left => " ◧ Dock left ",
        DropZone::Right => " ◨ Dock right ",
        DropZone::Top => " ⬒ Dock top ",
        DropZone::Bottom => " ⬓ Dock bottom ",
    };
    frame
        .buffer_mut()
        .set_style(area, Style::new().bg(palette.dock_tint));
    let block = Block::bordered()
        .border_type(BorderType::Thick)
        .border_style(bold(palette.accent));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.is_empty() {
        return None;
    }
    let label_row = row(inner, inner.height / 2);
    frame.render_widget(
        Line::from(Span::styled(
            label,
            bold(palette.accent_ink).bg(palette.accent),
        ))
        .centered(),
        label_row,
    );
    Some(label_row.y)
}

fn render_drag_ghost(
    frame: &mut Frame<'_>,
    area: Rect,
    drag: DragState,
    preview_label: Option<u16>,
) {
    let label = format!(" ⠿ Moving: {} ", drag.source.title());
    let width = area.width.min(label.width() as u16);
    let x = drag
        .cursor
        .0
        .saturating_add(2)
        .clamp(area.x, area.right() - width);
    let cursor_y = drag.cursor.1.clamp(area.y, area.bottom() - 1);
    let y = [cursor_y.checked_add(1), cursor_y.checked_sub(1)]
        .into_iter()
        .flatten()
        .find(|&y| (area.y..area.bottom()).contains(&y) && Some(y) != preview_label)
        .unwrap_or(cursor_y);
    let pill = Rect::new(x, y, width, 1);
    frame.render_widget(Clear, pill);
    frame.render_widget(Line::from(Span::styled(label, ACTIVE_MATCH)), pill);
}

fn match_summary(state: &UiState<'_>) -> String {
    let count = state.search_matches.len();
    if let Some(index) = state.current_search_match.filter(|&index| index < count) {
        format!(
            "match {} of {}",
            grouped_count(index + 1),
            grouped_count(count)
        )
    } else {
        format!(
            "{} {}",
            grouped_count(count),
            count_label(count, "match", "matches")
        )
    }
}

fn key_hints<'a>(keys: &[(&'a str, &'a str)], palette: &Palette) -> Line<'a> {
    Line::from(
        keys.iter()
            .flat_map(|&(key, action)| {
                [
                    Span::styled(format!(" {key}"), bold(palette.accent)),
                    palette.bar_muted(format!(" {action} ")),
                ]
            })
            .collect::<Vec<_>>(),
    )
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState<'_>,
    palette: &Palette,
    panels: &[(PanelId, Rect)],
) {
    frame
        .buffer_mut()
        .set_style(area, Style::new().fg(palette.bar_text).bg(palette.bar));

    if state.search_active {
        let instructions = Line::from(vec![
            palette.bar_muted("  "),
            Span::styled("[Enter]", bold(palette.accent)),
            palette.bar_muted(" search  "),
            Span::styled("[Esc]", bold(palette.accent)),
            palette.bar_muted(" cancel"),
        ]);
        let instructions_width = instructions.width();
        let minimum_input_width = state.search_query.width().saturating_add(2).min(8);
        let reserved = if instructions_width + minimum_input_width <= usize::from(area.width) {
            instructions_width as u16
        } else {
            0
        };
        let input_width = area.width - reserved;
        let buffer = frame.buffer_mut();
        let input_style = bold(palette.accent).bg(palette.bar);
        let (x, y) = buffer.set_stringn(area.x, area.y, "/", usize::from(input_width), input_style);
        let (x, y) = buffer.set_stringn(
            x,
            y,
            state.search_query,
            usize::from(input_width.saturating_sub(2)),
            input_style,
        );
        let (x, y) = buffer.set_stringn(
            x,
            y,
            "█",
            usize::from(area.x + input_width - x),
            input_style,
        );
        buffer.set_line(x, y, &instructions, reserved);
        return;
    }

    let keys: &[(&str, &str)] = if state.error_drawer_open {
        &[
            ("j/k", "Preview"),
            ("Enter", "Jump"),
            ("x", "Card"),
            ("D/Esc", "Close"),
        ]
    } else if state.drag.is_some() {
        &[("Release", "Dock"), ("Esc", "Cancel")]
    } else {
        match state.focused {
            PanelId::Logs => &[
                ("/", "Search"),
                ("n/N", "Errors"),
                ("x", "Card"),
                ("D", "List"),
                ("z", "Zoom"),
                ("^K", "Switch"),
            ],
            PanelId::Jobs => &[
                ("j/k", "Select"),
                (
                    "v",
                    if panels.iter().any(|&(panel, rect)| {
                        panel == PanelId::Jobs && is_waterfall(Block::bordered().inner(rect), state)
                    }) {
                        "Tree"
                    } else {
                        "Waterfall"
                    },
                ),
                ("o", "Open"),
                ("z", "Zoom"),
                ("^K", "Switch"),
            ],
            PanelId::Runs => &[
                ("j/k", "Select"),
                ("r", "Refresh"),
                ("o", "Open"),
                ("z", "Zoom"),
                ("^K", "Switch"),
            ],
            PanelId::Details => &[
                ("e/Enter", "Jump"),
                ("o", "Open"),
                ("y", "Copy"),
                ("z", "Zoom"),
                ("^K", "Switch"),
            ],
        }
    };
    let hints = key_hints(keys, palette);
    let globals = key_hints(&[("?", "Help"), ("q", "Quit")], palette);
    let right_width = (globals.width() as u16).min(area.width);
    let globals_rect = Rect::new(area.right() - right_width, area.y, right_width, 1);
    frame.render_widget(globals.right_aligned(), globals_rect);

    let available = area.width - right_width;
    let hints_width = (hints.width() as u16).min(available);
    frame.render_widget(
        hints,
        Rect {
            width: hints_width,
            ..area
        },
    );
    if let Some(message) = state.status_message.filter(|_| hints_width < available) {
        let status = Line::from(Span::styled(format!("{message}  "), palette.warning));
        let status_width = (available - hints_width).min(status.width() as u16);
        frame.render_widget(
            status.right_aligned(),
            Rect::new(globals_rect.x - status_width, area.y, status_width, 1),
        );
    }
}

fn centered_popup(area: Rect, width: u16, height: u16) -> Rect {
    let width = area.width.min(width);
    let height = area.height.min(height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

fn render_quick_switcher(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &UiState<'_>,
    palette: &Palette,
) {
    frame
        .buffer_mut()
        .set_style(area, Style::new().add_modifier(Modifier::DIM));
    let popup = centered_popup(area, 58, 13);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(bold(palette.accent))
        .style(Style::new().fg(palette.text).bg(palette.surface))
        .title(Span::styled(" Quick Switcher ", bold(palette.text)));
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.is_empty() {
        return;
    }

    let count = state.quick_switch_items.len();
    let selected = state.quick_switch_selected.min(count.saturating_sub(1));
    let match_count = Line::from(palette.muted(format!(
        "{} {} · failures first ",
        grouped_count(count),
        count_label(count, "match", "matches")
    )));
    let input = row(inner, 0);
    frame
        .buffer_mut()
        .set_style(input, Style::new().bg(palette.bar));
    let matches_width = if match_count.width() + 8 <= usize::from(input.width) {
        match_count.width() as u16
    } else {
        0
    };
    let query_width = input.width - matches_width;
    let buffer = frame.buffer_mut();
    let (x, y) = buffer.set_stringn(
        input.x,
        input.y,
        "> ",
        usize::from(query_width.saturating_sub(1)),
        bold(palette.accent),
    );
    let (x, y) = buffer.set_stringn(
        x,
        y,
        state.quick_switch_query,
        usize::from((input.x + query_width - x).saturating_sub(1)),
        palette.text,
    );
    buffer.set_stringn(
        x,
        y,
        "█",
        usize::from(input.x + query_width - x),
        palette.accent,
    );
    buffer.set_line(
        input.right() - matches_width,
        input.y,
        &match_count,
        matches_width,
    );
    if inner.height == 1 {
        return;
    }

    let footer = row(inner, inner.height - 1);
    frame
        .buffer_mut()
        .set_style(footer, Style::new().bg(palette.bar));
    frame.render_widget(
        key_hints(
            &[("↑↓", "select"), ("Enter", "open"), ("Esc", "restore")],
            palette,
        ),
        footer,
    );

    let list_height = inner.height - 2;
    if count == 0 && list_height > 0 {
        frame.render_widget(
            Line::from(palette.muted(" No matching jobs or steps.")),
            row(inner, 1),
        );
    }
    let stride = if list_height == 1 { 1 } else { 2 };
    let capacity = usize::from(list_height / stride);
    let start = selected
        .saturating_sub(capacity / 2)
        .min(count.saturating_sub(capacity));
    for (index, item) in state
        .quick_switch_items
        .iter()
        .enumerate()
        .skip(start)
        .take(capacity)
    {
        let active = index == selected;
        let y = 1 + (index - start) as u16 * stride;
        let first = row(inner, y);
        if active {
            frame.buffer_mut().set_style(
                Rect {
                    height: stride,
                    ..first
                },
                Style::new().bg(palette.selected),
            );
        }
        let marker = if active {
            Span::styled(" › ", bold(palette.accent))
        } else {
            Span::raw("   ")
        };
        let status = if item.is_failed {
            Span::styled("✗", bold(palette.error))
        } else {
            status_glyph(item.status, item.conclusion, state, palette)
        };
        let label_style = if active {
            bold(palette.text)
        } else {
            Style::new()
        };
        let label = Line::from(vec![
            marker,
            status,
            Span::raw(" "),
            Span::styled(item.label.as_str(), label_style),
        ]);
        let kind = if item.step_index.is_some() {
            palette.chip(" STEP ")
        } else {
            palette.muted(" Job ")
        };
        render_columns(frame, first, label, Line::from(vec![kind, Span::raw(" ")]));
        if stride == 2 {
            frame.render_widget(
                Line::from(vec![
                    Span::raw("     "),
                    palette.muted(item.detail.as_str()),
                ]),
                row(inner, y + 1),
            );
        }
    }
}

fn render_help(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    let lines = [
        (
            "1–4 / Tab / ⇧Tab",
            "Focus a panel / cycle focus forward or back",
        ),
        ("j / k   ↑ / ↓", "Select a run or job, or scroll logs"),
        ("h / l   ← / →", "Scroll logs horizontally"),
        ("PgUp / PgDn", "Page through logs (also Ctrl+U / Ctrl+D)"),
        ("g / G", "Jump to the beginning / end of logs"),
        ("e / n / N", "First error / next or previous error or match"),
        ("/ / Backspace", "Start log search / delete a character"),
        ("Enter / Esc", "Apply search / clear or cancel it"),
        ("z / double-click title", "Toggle panel zoom"),
        (
            "E / w / t / f",
            "Toggle errors-only view / wrap / timestamps / follow",
        ),
        ("v / Ctrl+K", "Toggle Jobs waterfall / switch jobs or steps"),
        ("x / D", "Expand failure card / open error index"),
        ("[ / ] / Enter", "Previous or next log group / fold group"),
        ("o / y", "Open URL / copy error or URL"),
        ("H / J / K / L", "Resize the focused panel's split"),
        ("Drag border", "Resize a split"),
        ("Click step", "Jump to the step's logs"),
        ("p / R / s", "Cycle layouts / reset / swap with next panel"),
        ("r", "Refresh workflow data"),
        ("? / Esc / Click", "Open / close help"),
        ("q / Ctrl+C", "Quit"),
        (
            "Click / Wheel",
            "Focus or select an item / navigate a panel",
        ),
        ("Drag a title", "Drop at the center to swap panels"),
        ("Drop at an edge", "Dock on that side of the target panel"),
    ];
    let popup = centered_popup(area, 78, lines.len() as u16 + 3);
    let us = state.last_frame_us;
    let latency = if us < 1_000 {
        format!("{us}µs")
    } else {
        format!("{}.{:02}ms", us / 1_000, us % 1_000 / 10)
    };
    let display = |value: Option<u32>| value.map_or_else(|| "—".to_owned(), |n| n.to_string());
    let telemetry = format!(
        " API {}/{} · Frame {latency}",
        display(state.rate_limit_remaining),
        display(state.rate_limit_limit)
    );
    let mut content = vec![Line::from(palette.bar_muted(telemetry))];
    content.extend(lines.map(|(keys, action)| {
        Line::from(vec![
            Span::styled(format!(" {keys:<23}"), bold(palette.accent)),
            Span::raw(action),
        ])
    }));
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(content).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(bold(palette.accent))
                .style(Style::new().fg(palette.bar_text).bg(palette.bar))
                .title(Span::styled(" Keyboard & Mouse ", bold(palette.bar_text))),
        ),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    use super::*;
    use crate::{
        demo::DemoCluster,
        layout::{DragState, PanelLayout},
        log_index::LogIndex,
    };

    static EMPTY_FOLDS: std::sync::LazyLock<std::collections::HashSet<usize>> =
        std::sync::LazyLock::new(std::collections::HashSet::new);

    fn fixed_time() -> chrono::DateTime<chrono::Utc> {
        "2026-12-31T11:00:00Z".parse().unwrap()
    }

    fn empty_state<'a>(layout: &'a PanelLayout, log: &'a LogIndex) -> UiState<'a> {
        UiState {
            now: fixed_time(),
            repo_label: "harbor-labs/actions-tui",
            is_demo: true,
            theme: ThemeMode::Auto,
            truecolor: false,
            layout,
            zoomed: None,
            focused: PanelId::Logs,
            drag: None,
            resize_active: false,
            runs: &[],
            selected_run: 0,
            jobs: &[],
            selected_job: 0,
            jobs_view: JobsViewMode::Tree,
            log,
            log_scroll: 0,
            log_hscroll: 0,
            log_loading: false,
            errors_only: false,
            visible_log_indices: None,
            folded_groups: &EMPTY_FOLDS,
            failure_banner_visible: false,
            failure_card_expanded: false,
            active_error_index: 0,
            error_drawer_open: false,
            error_drawer_selected: 0,
            show_timestamps: false,
            log_wrap: false,
            follow_log: false,
            spinner_frame: 0,
            search_query: "",
            search_active: false,
            search_matches: &[],
            current_search_match: None,
            quick_switch_open: false,
            quick_switch_query: "",
            quick_switch_items: &[],
            quick_switch_selected: 0,
            status_message: None,
            error_banner: None,
            rate_limit_remaining: Some(4992),
            rate_limit_limit: Some(5000),
            show_help: false,
            last_frame_us: 180,
            idle_mode: false,
        }
    }

    fn draw(width: u16, height: u16, state: &UiState<'_>) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, state))
            .unwrap()
            .buffer
            .clone()
    }

    fn text_in(buffer: &Buffer, area: Rect) -> String {
        let mut text = String::new();
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn panel_rect(buffer: &Buffer, layout: &PanelLayout, panel: PanelId) -> Rect {
        layout
            .compute_rects(workspace_area(buffer.area))
            .into_iter()
            .find_map(|(id, rect)| (id == panel).then_some(rect))
            .unwrap()
    }

    #[test]
    fn renders_demo_dashboard_at_the_first_error_of_the_96000_line_log() {
        let demo = DemoCluster::new(fixed_time());
        let runs = demo.runs();
        let jobs = demo.jobs_for_run(runs[0].id);
        let live_log = LogIndex::from_text(demo.log_for_job(jobs[1].id));
        let layout = PanelLayout::default_layout();
        let state = UiState {
            runs,
            jobs: &jobs,
            selected_job: 1,
            ..empty_state(&layout, &live_log)
        };
        let buffer = draw(120, 40, &state);
        let text = text_in(&buffer, buffer.area);
        for expected in [
            "actions-tui",
            state.repo_label,
            "[DEMO]",
            "● LIVE",
            "› #1281 › cargo test (linux)",
            "1/4 done",
            "~5m 24s left",
            "~2m 38s",
            "Compile workspace",
            "Workflow CI / Build & Test",
            "Branch   main",
            "Commit   9d827fa",
            "Runner   GitHub Actions 4",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }

        for panel in PanelId::ALL {
            let rect = panel_rect(&buffer, &layout, panel);
            let title = format!(" {} {}", panel.short_key(), panel.title());
            assert!(text_in(&buffer, row(rect, 0)).contains(&title));
            assert_eq!(
                buffer[(rect.x, rect.y)].fg,
                if panel == state.focused {
                    Palette::new(state.theme, state.truecolor).accent
                } else {
                    Palette::new(state.theme, state.truecolor).border
                }
            );
        }

        let failed_jobs = demo.jobs_for_run(runs[1].id);
        let failed_log = LogIndex::from_text(demo.log_for_job(failed_jobs[0].id));
        let failed = UiState {
            selected_run: 1,
            jobs: &failed_jobs,
            selected_job: 0,
            log: &failed_log,
            log_scroll: failed_log.first_error().unwrap(),
            ..state
        };
        let buffer = draw(120, 40, &failed);
        let log_rect = panel_rect(&buffer, &layout, PanelId::Logs);
        let logs = text_in(&buffer, log_rect);
        for expected in [
            "96,000 lines",
            "Run cargo test",
            "64210 ▶ ##[error]error[E0308]: mismatched types",
        ] {
            assert!(logs.contains(expected), "missing {expected:?} in\n{logs}");
        }
        assert_eq!(
            buffer[(log_rect.x + 8, log_rect.y + 2)].fg,
            Palette::new(state.theme, state.truecolor).error
        );
        let details = panel_rect(&buffer, &layout, PanelId::Details);
        assert!(text_in(&buffer, details).contains("Ln 64,210"));
    }

    #[test]
    fn previews_all_five_drop_zones() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let target = PanelId::Logs;
        for (zone, expected) in [
            (DropZone::Center, "⇄ Swap"),
            (DropZone::Left, "◧ Dock left"),
            (DropZone::Right, "◨ Dock right"),
            (DropZone::Top, "⬒ Dock top"),
            (DropZone::Bottom, "⬓ Dock bottom"),
        ] {
            let state = UiState {
                drag: Some(DragState {
                    source: PanelId::Runs,
                    cursor: (60, 15),
                    hover_target: Some((target, zone)),
                }),
                ..empty_state(&layout, &log)
            };
            let buffer = draw(120, 40, &state);
            let preview = layout.drop_preview_rect(panel_rect(&buffer, &layout, target), zone);
            assert!(
                text_in(&buffer, row(preview, preview.height / 2)).contains(expected),
                "{zone:?}"
            );
            assert_eq!(buffer[(preview.x, preview.y)].symbol(), "┏");
            assert_eq!(
                buffer[(preview.x, preview.y)].fg,
                Palette::new(state.theme, state.truecolor).accent
            );
            let source = panel_rect(&buffer, &layout, PanelId::Runs);
            assert!(
                buffer[(source.x, source.y)]
                    .modifier
                    .contains(Modifier::DIM)
            );
        }
    }

    #[test]
    fn handles_degenerate_and_large_terminals_with_overlays() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let mut state = UiState {
            search_active: true,
            search_query: "🔎雪",
            show_help: true,
            error_banner: Some("失敗"),
            drag: Some(DragState {
                source: PanelId::Runs,
                cursor: (0, 0),
                hover_target: Some((PanelId::Logs, DropZone::Right)),
            }),
            ..empty_state(&layout, &log)
        };
        for (width, height) in [
            (0, 0),
            (0, 5),
            (5, 0),
            (1, 1),
            (2, 2),
            (5, 2),
            (10, 3),
            (10, 4),
            (20, 5),
            (512, 160),
            (u16::MAX, 3),
        ] {
            for show_help in [false, true] {
                state.show_help = show_help;
                state.quick_switch_open = !show_help;
                let buffer = draw(width, height, &state);
                assert_eq!(buffer.area, Rect::new(0, 0, width, height));
            }
        }
    }

    #[test]
    fn renders_empty_loading_and_out_of_bounds_states() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let mut state = empty_state(&layout, &log);
        let buffer = draw(120, 40, &state);
        let text = text_in(&buffer, buffer.area);
        for expected in [
            "No workflow runs",
            "No jobs available",
            "Select a job to view its logs",
            "Select a run to view its details",
            "0 lines",
        ] {
            assert!(text.contains(expected));
        }

        let demo = DemoCluster::new(fixed_time());
        let jobs = demo.jobs_for_run(demo.runs()[0].id);
        state.runs = demo.runs();
        state.jobs = &jobs;
        state.selected_run = usize::MAX;
        state.selected_job = usize::MAX;
        state.log_loading = true;
        state.log_scroll = usize::MAX;
        state.log_hscroll = usize::MAX;
        let buffer = draw(120, 40, &state);
        let text = text_in(&buffer, buffer.area);
        assert!(text.contains("Loading job logs"));
        assert!(text.contains("Select a run to view its details"));
        assert!(text.contains("cargo test (linux)"));
        assert!(!text.contains("▌"));
    }

    #[test]
    fn keeps_selections_visible_with_more_runs_and_jobs_than_rows() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let demo = DemoCluster::new(fixed_time());
        let mut runs = vec![demo.runs()[0].clone(); 50];
        runs[48].display_title = "Selected workflow".into();
        let template = demo.jobs_for_run(runs[0].id).remove(1);
        let mut jobs = vec![template; 50];
        jobs[48].name = "Selected job".into();
        jobs[48].steps[0].name = "Selected step".into();
        let state = UiState {
            runs: &runs,
            selected_run: 48,
            jobs: &jobs,
            selected_job: 48,
            ..empty_state(&layout, &log)
        };
        let buffer = draw(120, 25, &state);
        let runs = panel_rect(&buffer, &layout, PanelId::Runs);
        let jobs = panel_rect(&buffer, &layout, PanelId::Jobs);
        assert!(text_in(&buffer, runs).contains("Selected workflow"));
        assert!(text_in(&buffer, jobs).contains("Selected job"));
        assert!(text_in(&buffer, jobs).contains("Selected step"));
    }

    #[test]
    fn hit_testing_follows_rendered_entries_after_scrolling_and_resizing() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let demo = DemoCluster::new(fixed_time());
        let runs = vec![demo.runs()[0].clone(); 50];
        let jobs = vec![demo.jobs_for_run(runs[0].id).remove(1); 50];
        let state = UiState {
            runs: &runs,
            selected_run: 48,
            jobs: &jobs,
            selected_job: 48,
            ..empty_state(&layout, &log)
        };
        for (width, stride) in [(120, 2), (260, 1)] {
            let buffer = draw(width, 25, &state);
            for panel in [PanelId::Runs, PanelId::Jobs] {
                let stride = if panel == PanelId::Jobs { 1 } else { stride };
                let rect = panel_rect(&buffer, &layout, panel);
                let x = rect.x + 1;
                let y = (rect.y..rect.bottom())
                    .find(|&y| buffer[(x, y)].symbol() == "▌")
                    .unwrap();
                assert_eq!(item_index_at(panel, rect, x, rect.y, &state), None);
                assert_eq!(item_index_at(panel, rect, rect.x, y, &state), None);
                for offset in 0..stride {
                    assert_eq!(item_index_at(panel, rect, x, y + offset, &state), Some(48));
                }
                let following = item_index_at(panel, rect, x, y + stride, &state);
                if panel == PanelId::Jobs {
                    assert_eq!(following, None);
                } else {
                    assert_eq!(following, Some(49));
                }
            }
        }
    }

    #[test]
    fn hides_match_count_until_search_is_applied() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::from_text("test one\nother\ntest two".into());
        let mut state = UiState {
            search_active: true,
            search_query: "test",
            ..empty_state(&layout, &log)
        };

        let buffer = draw(120, 40, &state);
        let footer = text_in(&buffer, row(buffer.area, 39));
        assert_eq!(footer.trim_end(), "/test█  [Enter] search  [Esc] cancel");
        let logs = panel_rect(&buffer, &layout, PanelId::Logs);
        assert!(!text_in(&buffer, row(logs, logs.height - 1)).contains("0 matches"));
        for (width, expected) in [(35, "/test█"), (36, footer.trim_end())] {
            let buffer = draw(width, 2, &state);
            assert_eq!(text_in(&buffer, row(buffer.area, 1)).trim_end(), expected);
        }

        state.search_active = false;
        for (matches, summary) in [
            (&[][..], "0 matches"),
            (&[0], "1 match"),
            (&[0, 2], "2 matches"),
        ] {
            state.search_matches = matches;
            let buffer = draw(120, 40, &state);
            let footer = text_in(&buffer, row(buffer.area, 39));
            assert!(footer.contains("n/N Errors"), "{footer:?}");
            assert!(text_in(&buffer, row(logs, logs.height - 1)).contains(summary));
        }
    }

    #[test]
    fn renders_status_and_help() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let mut state = empty_state(&layout, &log);
        state.status_message = Some("Layout restored");
        state.error_banner = Some("GitHub API unavailable");
        state.idle_mode = true;
        state.last_frame_us = 1_234;
        state.show_help = true;
        let buffer = draw(120, 40, &state);
        let text = text_in(&buffer, buffer.area);
        for expected in [
            "○ IDLE 0% CPU",
            "GitHub API unavailable",
            "1.23ms",
            "Layout restored",
            "q Quit",
            "Keyboard & Mouse",
            "Drop at the center to swap panels",
        ] {
            assert!(text.contains(expected), "missing {expected:?}");
        }
    }

    #[test]
    fn scrolls_by_display_cells_without_splitting_graphemes() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::from_text("e\u{301}雪🧑🏽‍💻z".into());
        let mut state = empty_state(&layout, &log);
        for (scroll, expected) in [
            (0, "e\u{301}雪 🧑🏽‍💻 z"),
            (1, "雪 🧑🏽‍💻 z"),
            (2, " 🧑🏽‍💻 z"),
            (3, "🧑🏽‍💻 z"),
            (4, " z"),
            (5, "z"),
            (6, ""),
            (usize::MAX, ""),
        ] {
            state.log_hscroll = scroll;
            let buffer = draw(120, 40, &state);
            let logs = panel_rect(&buffer, &layout, PanelId::Logs);
            let body = Rect::new(logs.x + 6, logs.y + 1, logs.width - 8, 1);
            let visible = text_in(&buffer, body);
            assert_eq!(visible.trim_end(), expected, "scroll {scroll}");
        }
    }

    #[test]
    fn scrolls_multibyte_logs_and_colors_search_and_severity() {
        let layout = PanelLayout::default_layout();
        let log =
            LogIndex::from_text("é雪🦀 tail\nwarning: careful\nerror: broken\nother tail".into());
        let mut state = UiState {
            log_hscroll: 3,
            search_query: "tail",
            search_matches: &[0, 3],
            current_search_match: Some(1),
            ..empty_state(&layout, &log)
        };
        let buffer = draw(120, 40, &state);
        let logs = panel_rect(&buffer, &layout, PanelId::Logs);
        let body_first = logs.y + 1;
        assert!(text_in(&buffer, row(logs, 1)).contains("1 ◆ 🦀"));
        assert!(!text_in(&buffer, row(logs, 1)).contains("é雪"));
        assert_eq!(
            buffer[(logs.x + 4, body_first + 1)].fg,
            Palette::new(state.theme, state.truecolor).warning
        );
        assert_eq!(
            buffer[(logs.x + 4, body_first + 2)].fg,
            Palette::new(state.theme, state.truecolor).error
        );
        assert_ne!(
            buffer[(logs.x + 9, body_first)].bg,
            buffer[(logs.x + 12, body_first + 3)].bg
        );

        for scroll in [log.raw_line(0).unwrap().width(), usize::MAX] {
            state.log_hscroll = scroll;
            let buffer = draw(120, 40, &state);
            let visible = text_in(
                &buffer,
                Rect::new(logs.x + 1, logs.y + 1, logs.width - 3, 1),
            );
            assert_eq!(visible.trim(), "1 ◆");
        }
        state.log_scroll = usize::MAX;
        let buffer = draw(120, 40, &state);
        assert!(text_in(&buffer, row(logs, logs.height - 1)).contains("match 2 of 2"));
        assert!(!text_in(&buffer, row(logs, 1)).contains('◆'));
    }

    #[test]
    fn applies_adaptive_themes_to_canvas_bars_and_selection() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let demo = DemoCluster::new(fixed_time());
        for (theme, expected_surface) in [
            (ThemeMode::Auto, Color::Reset),
            (ThemeMode::Dark, Color::Indexed(235)),
            (ThemeMode::Light, Color::Indexed(231)),
        ] {
            let state = UiState {
                theme,
                focused: PanelId::Runs,
                zoomed: Some(PanelId::Runs),
                runs: demo.runs(),
                ..empty_state(&layout, &log)
            };
            let palette = Palette::new(theme, state.truecolor);
            let buffer = draw(100, 16, &state);
            assert_eq!(buffer[(0, 0)].bg, palette.bar);
            assert_eq!(buffer[(0, 1)].fg, palette.accent);
            assert_eq!(buffer[(1, 2)].symbol(), "▌");
            assert_eq!(buffer[(1, 2)].bg, palette.selected);
            assert_eq!(buffer[(99, 2)].bg, expected_surface);
            assert!(text_in(&buffer, row(buffer.area, 1)).contains(" ZOOM "));
        }
    }

    #[test]
    fn interprets_sgr_and_strips_other_escapes_in_the_visible_viewport() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::from_text(
            concat!(
                "\x1b[1;2;3;4;31;44mA\x1b[22;23;24;91;107mB",
                "\x1b[38;5;99;48;2;1;2;3mC\x1b[38;2;4;5;6;48;5;123mD",
                "\x1b[39;49mE\x1b[1mF\x1b[mG\x1b[2K\x1b]0;ignored\x07H",
                "\x1b]8;;https://example.com\x1b\\I\x1b]8;;\x1b\\J",
                "\x1bPignored\x1b\\K\x1b]0;unterminated\n",
                "warning: \x1b[35mwarning text\n",
                "\x1b[36merror: example\n",
                "\x1b[33mOFFSCREEN",
            )
            .into(),
        );
        let mut state = UiState {
            theme: ThemeMode::Dark,
            zoomed: Some(PanelId::Logs),
            ..empty_state(&layout, &log)
        };
        let palette = Palette::new(state.theme, state.truecolor);
        let buffer = draw(80, 7, &state);
        assert!(text_in(&buffer, row(buffer.area, 2)).contains("ABCDEFGHIJK"));
        assert!(!text_in(&buffer, buffer.area).contains("OFFSCREEN"));
        for (x, foreground, background) in [
            (6, Color::Red, Color::Blue),
            (7, Color::LightRed, Color::White),
            (8, Color::Indexed(99), Color::Rgb(1, 2, 3)),
            (9, Color::Rgb(4, 5, 6), Color::Indexed(123)),
            (10, palette.text, palette.surface),
        ] {
            assert_eq!(buffer[(x, 2)].fg, foreground);
            assert_eq!(buffer[(x, 2)].bg, background);
        }
        assert_eq!(
            buffer[(6, 2)].modifier,
            Modifier::BOLD | Modifier::DIM | Modifier::ITALIC | Modifier::UNDERLINED,
        );
        assert_eq!(buffer[(7, 2)].modifier, Modifier::empty());
        assert_eq!(buffer[(11, 2)].modifier, Modifier::BOLD);
        assert_eq!(buffer[(12, 2)].modifier, Modifier::empty());

        assert_eq!(buffer[(4, 3)].symbol(), "!");
        assert_eq!(buffer[(4, 3)].fg, palette.warning);
        assert_eq!(buffer[(15, 3)].fg, Color::Magenta);
        assert_eq!(buffer[(4, 4)].symbol(), "▶");
        assert_eq!(buffer[(4, 4)].fg, palette.error);
        assert_eq!(buffer[(6, 4)].fg, Color::Cyan);
        assert_eq!(buffer[(6, 4)].bg, palette.error_background);
        state.log_scroll = 1;
        let buffer = draw(80, 7, &state);
        assert!(text_in(&buffer, row(buffer.area, 4)).contains("OFFSCREEN"));
        assert_eq!(buffer[(6, 4)].fg, Color::Yellow);
    }

    #[test]
    fn highlights_case_insensitive_matches_across_sgr_boundaries() {
        let layout = PanelLayout::default_layout();
        let log =
            LogIndex::from_text("é \x1b[31;2mHi\x1b[32mT!\x1b[0m hIt\none HIT two\nİX".into());
        let matches = log.search("hit");
        let mut state = UiState {
            zoomed: Some(PanelId::Logs),
            search_query: "hIT",
            search_matches: &matches,
            current_search_match: Some(0),
            ..empty_state(&layout, &log)
        };
        let buffer = draw(50, 9, &state);
        for x in [8, 9, 10, 13, 14, 15] {
            assert_eq!(buffer[(x, 2)].fg, Color::Black);
            assert_eq!(buffer[(x, 2)].bg, ACTIVE_MATCH.bg.unwrap());
            assert_eq!(buffer[(x, 2)].modifier, Modifier::BOLD);
        }
        assert_eq!(buffer[(11, 2)].symbol(), "!");
        assert_eq!(buffer[(11, 2)].fg, Color::Green);
        assert_eq!(buffer[(11, 2)].bg, Color::Reset);
        for x in 10..13 {
            assert_eq!(buffer[(x, 3)].bg, OTHER_MATCH.bg.unwrap());
        }
        assert_eq!(buffer[(9, 3)].bg, Color::Reset);
        assert_eq!(buffer[(13, 3)].bg, Color::Reset);

        state.search_active = true;
        let buffer = draw(50, 9, &state);
        assert_eq!(buffer[(8, 2)].fg, Color::Red);
        assert_eq!(buffer[(8, 2)].bg, Color::Reset);
        assert_eq!(buffer[(8, 2)].modifier, Modifier::DIM);

        let matches = log.search("i\u{307}x");
        state.search_active = false;
        state.search_query = "i\u{307}x";
        state.search_matches = &matches;
        let buffer = draw(50, 9, &state);
        assert_eq!(buffer[(6, 4)].symbol(), "İ");
        assert_eq!(buffer[(6, 4)].bg, ACTIVE_MATCH.bg.unwrap());
        assert_eq!(buffer[(7, 4)].symbol(), "X");
        assert_eq!(buffer[(7, 4)].bg, ACTIVE_MATCH.bg.unwrap());
    }

    #[test]
    fn highlights_a_visible_window_of_a_long_non_ascii_line() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::from_text(format!("é{}", "a".repeat(1024 * 1024)));
        let text = log.raw_line(0).unwrap();
        let (ranges, next) = visible_match_window(text, "a", 0, 0);
        assert_eq!(next, MATCH_WINDOW_BYTES);
        assert_eq!(ranges.len(), MATCH_WINDOW_BYTES - "é".len());

        let state = UiState {
            zoomed: Some(PanelId::Logs),
            search_query: "a",
            search_matches: &[0],
            current_search_match: Some(0),
            ..empty_state(&layout, &log)
        };
        let start = std::time::Instant::now();
        let buffer = draw(50, 9, &state);
        eprintln!("long line render: {} µs", start.elapsed().as_micros());
        assert_eq!(buffer[(6, 2)].symbol(), "é");
        assert_eq!(buffer[(6, 2)].bg, Color::Reset);
        for x in 7..48 {
            assert_eq!(buffer[(x, 2)].symbol(), "a");
            assert_eq!(buffer[(x, 2)].bg, ACTIVE_MATCH.bg.unwrap());
        }
    }

    #[test]
    fn highlights_matches_crossing_window_and_viewport_edges() {
        let boundary = MATCH_WINDOW_BYTES;
        let text = format!("{}AbAb", ".".repeat(boundary - 1));
        let (ranges, next) = visible_match_window(&text, "ab", 0, 0);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0], boundary - 1..boundary + 1);
        assert_eq!(next, boundary + 1);
        let (ranges, _) = visible_match_window(&text, "ab", next, next);
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0], boundary + 1..boundary + 3);

        let line = LogLine::parse("éaB!cdAB!", Style::new());
        let area = Rect::new(0, 0, 2, 2);
        for (scroll, follow, cells) in [
            (Some(2), false, &[(0, 0)][..]),
            (None, false, &[(1, 0), (0, 1)]),
            (None, true, &[(0, 0), (1, 0)]),
        ] {
            let mut buffer = Buffer::empty(area);
            render_log_text(
                &mut buffer,
                area,
                0,
                &line,
                Some(("ab", ACTIVE_MATCH)),
                scroll,
                follow,
            );
            for y in 0..area.height {
                for x in 0..area.width {
                    assert_eq!(
                        buffer[(x, y)].bg == ACTIVE_MATCH.bg.unwrap(),
                        cells.contains(&(x, y))
                    );
                }
            }
        }
    }

    #[test]
    fn maps_viewport_and_error_and_search_ticks_onto_the_right_edge() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::from_text(
            (0..100)
                .map(|i| match i {
                    40 => "match",
                    80 => "error: match",
                    _ => "line",
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let matches = log.search("match");
        let state = UiState {
            zoomed: Some(PanelId::Logs),
            log_scroll: 20,
            search_query: "match",
            search_matches: &matches,
            ..empty_state(&layout, &log)
        };
        let palette = Palette::new(state.theme, state.truecolor);
        let buffer = draw(40, 14, &state);
        for (y, glyph, color) in [
            (2, "│", palette.border),
            (4, "┃", palette.accent),
            (6, "▪", palette.accent),
            (10, "▪", palette.error),
        ] {
            assert_eq!(buffer[(38, y)].symbol(), glyph);
            assert_eq!(buffer[(38, y)].fg, color);
            assert_eq!(buffer[(39, y)].symbol(), "│");
        }

        let narrow = draw(9, 14, &state);
        let exact = draw(10, 14, &state);
        assert_eq!(narrow[(7, 4)].symbol(), " ");
        assert_eq!(exact[(8, 4)].symbol(), "┃");
    }

    #[test]
    fn shows_eighth_cell_progress_and_animates_only_live_statuses() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let demo = DemoCluster::new(fixed_time());
        let mut job = demo.jobs_for_run(demo.runs()[0].id).remove(1);
        job.started_at = Some(fixed_time());
        job.estimated_duration_secs = Some(80);
        job.steps.clear();
        let jobs = [job];
        let mut state = UiState {
            focused: PanelId::Jobs,
            zoomed: Some(PanelId::Jobs),
            jobs: &jobs,
            spinner_frame: 13,
            ..empty_state(&layout, &log)
        };
        for (elapsed, expected) in [
            (0, "░░░░░░░░░░"),
            (1, "▏░░░░░░░░░"),
            (7, "▉░░░░░░░░░"),
            (8, "█░░░░░░░░░"),
        ] {
            state.now = fixed_time() + chrono::Duration::seconds(elapsed);
            let buffer = draw(62, 10, &state);
            assert!(text_in(&buffer, row(buffer.area, 2)).contains(expected));
            assert_eq!(buffer[(2, 2)].symbol(), "⠸");
            assert_eq!(
                buffer[(2, 2)].fg,
                Palette::new(state.theme, state.truecolor).running
            );
        }
        state.idle_mode = true;
        let buffer = draw(62, 10, &state);
        assert_eq!(buffer[(2, 2)].symbol(), "●");
    }

    #[test]
    fn renders_filtered_rows_and_gaps_with_mode_badges() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::from_text(format!(
            "error: first\n{}2026-12-31T11:00:00Z \x1b[31merror: last\x1b[0m\ncontext",
            "hidden\n".repeat(1240),
        ));
        let mut state = UiState {
            zoomed: Some(PanelId::Logs),
            resize_active: true,
            errors_only: true,
            visible_log_indices: Some(&[0, 1241, 1242]),
            log_wrap: true,
            show_timestamps: true,
            follow_log: true,
            ..empty_state(&layout, &log)
        };
        let buffer = draw(100, 8, &state);
        let text = text_in(&buffer, buffer.area);
        for expected in [
            "[RESIZING]",
            " ZOOM ",
            " FILTER ",
            " WRAP ",
            "timestamps",
            " FOLLOW ",
            "··· 1,240 lines hidden ···",
            "1242 ▶ 2026-12-31T11:00:00Z error: last",
        ] {
            assert!(text.contains(expected), "missing {expected:?}");
        }
        assert!(!text.contains("Workflow Runs"));
        assert!(!text.contains("Jobs & Steps"));
        let buffer = draw(100, 6, &state);
        assert!(!text_in(&buffer, buffer.area).contains("lines hidden"));
        let rect = workspace_area(buffer.area);
        assert_eq!(last_log_page(rect, &state), 1);
        assert_eq!(last_log_page(Rect::new(0, 0, 100, 2), &state), 3);

        state.log_scroll = 1;
        state.show_timestamps = false;
        let buffer = draw(100, 8, &state);
        let text = text_in(&buffer, buffer.area);
        assert!(text.contains("1242 ▶ error: last"));
        assert!(!text.contains("lines hidden"));
        assert!(!text.contains("error: first"));

        state.visible_log_indices = Some(&[]);
        let buffer = draw(100, 8, &state);
        assert!(text_in(&buffer, buffer.area).contains("No errors in this log."));
    }

    #[test]
    fn wraps_with_gutter_alignment_and_follows_the_end_of_an_oversized_line() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::from_text("abcde雪\x1b[31mF\x1b[0mghi\nsecond\noutside".into());
        let mut state = UiState {
            zoomed: Some(PanelId::Logs),
            log_wrap: true,
            log_hscroll: usize::MAX,
            ..empty_state(&layout, &log)
        };
        let buffer = draw(14, 7, &state);
        assert!(text_in(&buffer, row(buffer.area, 2)).contains("1   abcde"));
        assert_eq!(buffer[(6, 3)].symbol(), "雪");
        assert_eq!(buffer[(8, 3)].symbol(), "F");
        assert_eq!(buffer[(8, 3)].fg, Color::Red);
        assert_eq!(buffer[(4, 3)].symbol(), " ");
        assert!(text_in(&buffer, row(buffer.area, 4)).contains("2   second"));
        assert!(!text_in(&buffer, buffer.area).contains("outside"));

        let long_log = LogIndex::from_text("old\n123456abcdefUVWXYZ\x1b[31mTAIL!!".into());
        state.log = &long_log;
        state.follow_log = true;
        state.log_scroll = last_log_page(Rect::new(0, 1, 14, 5), &state);
        assert_eq!(state.log_scroll, 1);
        let buffer = draw(14, 7, &state);
        assert!(text_in(&buffer, row(buffer.area, 2)).contains("abcdef"));
        assert!(text_in(&buffer, row(buffer.area, 4)).contains("TAIL!!"));
        assert_eq!(buffer[(6, 4)].fg, Color::Red);
        assert!(!text_in(&buffer, buffer.area).contains("123456"));

        let narrow = draw(8, 7, &state);
        assert_eq!(narrow[(6, 4)].symbol(), "!");
    }

    #[test]
    fn keeps_the_drag_ghost_inside_the_frame_with_or_without_a_target() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let mut state = UiState {
            drag: Some(DragState {
                source: PanelId::Details,
                cursor: (4, 3),
                hover_target: None,
            }),
            ..empty_state(&layout, &log)
        };
        let label = " ⠿ Moving: Run Details ";
        let buffer = draw(60, 12, &state);
        assert!(text_in(&buffer, row(buffer.area, 4)).contains(label));
        assert_eq!(buffer[(7, 4)].bg, ACTIVE_MATCH.bg.unwrap());
        state.drag.as_mut().unwrap().cursor = (u16::MAX, u16::MAX);
        let buffer = draw(60, 12, &state);
        assert!(
            text_in(&buffer, row(buffer.area, 10))
                .trim_end_matches('\n')
                .ends_with(label)
        );
        assert_eq!(buffer[(59, 10)].bg, ACTIVE_MATCH.bg.unwrap());
    }

    #[test]
    fn step_hit_testing_excludes_the_collapsed_step_summary() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let demo = DemoCluster::new(fixed_time());
        let jobs = demo.jobs_for_run(demo.runs()[0].id);
        let mut state = UiState {
            focused: PanelId::Jobs,
            zoomed: Some(PanelId::Jobs),
            selected_job: 1,
            jobs: &jobs,
            ..empty_state(&layout, &log)
        };
        for width in [60, 100] {
            let stride = 1;
            let buffer = draw(width, 8, &state);
            let rect = workspace_area(buffer.area);
            let first = 2;
            assert_eq!(
                list_hit_at(PanelId::Jobs, rect, 2, first, &state),
                Some(ListHit::Job(1))
            );
            assert_eq!(
                list_hit_at(PanelId::Jobs, rect, 2, first + stride, &state),
                Some(ListHit::Step { job: 1, step: 0 }),
            );
            assert_eq!(
                item_index_at(PanelId::Jobs, rect, 2, first + stride, &state),
                None
            );
            assert!(text_in(&buffer, row(buffer.area, 5)).contains("more steps"));
            assert_eq!(list_hit_at(PanelId::Jobs, rect, 2, 5, &state), None);
            assert_eq!(
                list_hit_at(PanelId::Jobs, rect, 0, first + stride, &state),
                None
            );
        }
        state.runs = demo.runs();
        state.zoomed = Some(PanelId::Runs);
        let buffer = draw(60, 8, &state);
        assert_eq!(
            list_hit_at(PanelId::Runs, workspace_area(buffer.area), 2, 2, &state),
            Some(ListHit::Run(0))
        );
    }

    #[test]
    fn night_shift_separates_focus_running_and_dock_tint() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::from_text("output remains visible\nmore output".into());
        let demo = DemoCluster::new(fixed_time());
        let jobs = demo.jobs_for_run(demo.runs()[0].id);
        let mut state = UiState {
            theme: ThemeMode::Dark,
            truecolor: true,
            focused: PanelId::Jobs,
            jobs: &jobs,
            selected_job: 1,
            ..empty_state(&layout, &log)
        };
        let buffer = draw(120, 40, &state);
        let jobs_rect = panel_rect(&buffer, &layout, PanelId::Jobs);
        let logs = panel_rect(&buffer, &layout, PanelId::Logs);
        let selected = (jobs_rect.x + 1, jobs_rect.y + 2);
        let text_cell = (logs.x + 6, logs.y + 1);
        assert_eq!(
            buffer[(jobs_rect.x + 1, jobs_rect.bottom() - 2)].bg,
            Color::Rgb(20, 25, 34)
        );
        assert_eq!(
            buffer[(logs.x + 1, logs.bottom() - 2)].bg,
            Color::Rgb(14, 17, 23)
        );
        assert_eq!(
            buffer[(jobs_rect.x, jobs_rect.y)].fg,
            Color::Rgb(124, 199, 255)
        );
        assert!(text_in(&buffer, row(jobs_rect, 0)).contains('⠿'));
        assert_eq!(buffer[(logs.x, logs.y)].fg, Color::Rgb(43, 52, 68));
        assert!(!text_in(&buffer, row(logs, 0)).contains('⠿'));
        assert_eq!(buffer[selected].bg, Color::Rgb(38, 49, 69));
        assert_eq!(
            buffer[(selected.0 + 1, selected.1)].fg,
            Color::Rgb(183, 156, 255)
        );
        assert_eq!(buffer[text_cell].symbol(), "o");

        state.focused = PanelId::Logs;
        let inactive = draw(120, 40, &state);
        assert_eq!(inactive[selected].fg, Color::Rgb(142, 154, 175));
        assert_eq!(inactive[selected].bg, Color::Rgb(27, 34, 48));
        assert_eq!(inactive[text_cell].bg, Color::Rgb(20, 25, 34));

        state.drag = Some(DragState {
            source: PanelId::Jobs,
            cursor: (0, 0),
            hover_target: Some((PanelId::Logs, DropZone::Center)),
        });
        let preview = draw(120, 40, &state);
        assert_eq!(preview[text_cell].symbol(), buffer[text_cell].symbol());
        assert_eq!(preview[text_cell].fg, buffer[text_cell].fg);
        assert_eq!(preview[text_cell].bg, Color::Rgb(23, 48, 74));
        assert!(preview[selected].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn jobs_switch_between_compact_tree_and_scaled_waterfall_at_32_inner_columns() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let demo = DemoCluster::new(fixed_time());
        let mut run = demo.runs()[0].clone();
        let start = fixed_time();
        run.run_started_at = Some(start);
        run.estimated_duration_secs = Some(120);
        let mut jobs = demo.jobs_for_run(run.id);
        for (index, job) in jobs.iter_mut().enumerate() {
            job.name = ["lint", "linux", "macos", "release"][index].into();
            job.started_at = Some(start + chrono::Duration::seconds((index * 5) as i64));
            job.completed_at = Some(start + chrono::Duration::seconds(30));
        }
        jobs[1].status = RunStatus::Completed;
        jobs[1].conclusion = Some(Conclusion::Failure);
        jobs[2].status = RunStatus::InProgress;
        jobs[2].conclusion = None;
        jobs[2].completed_at = None;
        jobs[2].estimated_duration_secs = Some(50);
        jobs[3].status = RunStatus::Queued;
        jobs[3].conclusion = None;
        jobs[3].started_at = None;
        jobs[3].completed_at = None;
        let palette = Palette::new(ThemeMode::Dark, true);
        let mut state = UiState {
            theme: ThemeMode::Dark,
            truecolor: true,
            zoomed: Some(PanelId::Jobs),
            focused: PanelId::Jobs,
            runs: std::slice::from_ref(&run),
            jobs: &jobs,
            selected_job: 2,
            now: start + chrono::Duration::seconds(50),
            ..empty_state(&layout, &log)
        };

        for width in [33, 100] {
            let tree = draw(width, 22, &state);
            let rect = workspace_area(tree.area);
            assert!(text_in(&tree, row(rect, 0)).contains("2/4 done"));
            assert!(!text_in(&tree, row(tree.area, 2)).contains('█'));
            assert!(!text_in(&tree, row(tree.area, 3)).contains('█'));
            assert!(text_in(&tree, row(tree.area, 4)).contains("macos"));
            assert!(text_in(&tree, row(tree.area, 5)).contains("├─"));
            assert!(text_in(&tree, rect).contains("queued"));
            assert_eq!(
                list_hit_at(PanelId::Jobs, rect, 2, 4, &state),
                Some(ListHit::Job(2))
            );
            assert_eq!(
                list_hit_at(PanelId::Jobs, rect, 2, 5, &state),
                Some(ListHit::Step { job: 2, step: 0 })
            );
            assert_eq!(item_index_at(PanelId::Jobs, rect, 2, 5, &state), None);
        }

        state.jobs_view = JobsViewMode::Waterfall;
        let fallback = draw(33, 22, &state);
        assert!(text_in(&fallback, row(fallback.area, 2)).contains("lint"));
        assert!(!text_in(&fallback, workspace_area(fallback.area)).contains('▼'));
        assert_eq!(
            item_index_at(PanelId::Jobs, workspace_area(fallback.area), 2, 2, &state),
            Some(0)
        );

        let waterfall = draw(34, 14, &state);
        let rect = workspace_area(waterfall.area);
        let axis = row(waterfall.area, 2);
        let now = (axis.x..axis.right())
            .find(|&x| waterfall[(x, axis.y)].symbol() == "▼")
            .unwrap();
        assert_eq!(waterfall[(now, axis.y)].fg, palette.accent);
        assert!(text_in(&waterfall, axis).contains("0s"));
        assert!(text_in(&waterfall, axis).contains("2m"));
        assert_eq!(list_hit_at(PanelId::Jobs, rect, now, axis.y, &state), None);
        for (index, color, glyph) in [
            (0, palette.good, "█"),
            (1, palette.error, "█"),
            (2, palette.running, "█"),
            (3, palette.border, "┄"),
        ] {
            let y = 3 + index as u16 * 2;
            assert_eq!(
                list_hit_at(PanelId::Jobs, rect, now, y, &state),
                Some(ListHit::Job(index))
            );
            assert_eq!(
                item_index_at(PanelId::Jobs, rect, now, y + 1, &state),
                Some(index)
            );
            assert_eq!(waterfall[(now, y + 1)].symbol(), "┊");
            assert!((2..32).any(|x| {
                let cell = &waterfall[(x, y + 1)];
                cell.symbol() == glyph && cell.fg == color
            }));
        }
        assert!(text_in(&waterfall, row(waterfall.area, 9)).contains("waiting"));
        assert!((now + 1..32).any(|x| waterfall[(x, 8)].fg == palette.running_est));
        for (seconds, over_estimate) in [(60, false), (75, true)] {
            state.now = start + chrono::Duration::seconds(seconds);
            let waterfall = draw(60, 14, &state);
            assert_eq!(
                (2..58).any(|x| waterfall[(x, 8)].fg == palette.warning),
                over_estimate
            );
        }

        state.now = start;
        let mut zero_run = run.clone();
        zero_run.estimated_duration_secs = None;
        state.runs = std::slice::from_ref(&zero_run);
        state.jobs = &jobs[3..];
        let zero = draw(34, 9, &state);
        assert_eq!(zero[(2, 2)].symbol(), "▼");
        assert_eq!(zero[(2, 4)].symbol(), "┊");
    }

    #[test]
    fn jobs_footer_shows_the_toggle_hint_for_the_effective_mode() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let mut state = UiState {
            focused: PanelId::Jobs,
            jobs_view: JobsViewMode::Waterfall,
            ..empty_state(&layout, &log)
        };

        for (width, jobs_columns, hint) in [(97, 31, "v Waterfall"), (100, 32, "v Tree")] {
            let buffer = draw(width, 22, &state);
            let rect = panel_rect(&buffer, &layout, PanelId::Jobs);
            assert_eq!(Block::bordered().inner(rect).width, jobs_columns);
            assert!(text_in(&buffer, row(buffer.area, 21)).contains(hint));
        }

        state.zoomed = Some(PanelId::Jobs);
        let zoomed = draw(97, 22, &state);
        assert!(text_in(&zoomed, row(zoomed.area, 21)).contains("v Tree"));
    }

    #[test]
    fn expands_the_failure_card_with_four_inner_rows() {
        let layout = PanelLayout::default_layout();
        let demo = DemoCluster::new(fixed_time());
        let jobs = demo.jobs_for_run(demo.runs()[1].id);
        let log = LogIndex::from_text("error: diagnostic\n  context line".into());
        let state = UiState {
            jobs: &jobs,
            zoomed: Some(PanelId::Logs),
            failure_banner_visible: true,
            failure_card_expanded: true,
            ..empty_state(&layout, &log)
        };

        for inner_height in 3..=7 {
            let buffer = draw(100, inner_height + 4, &state);
            let rect = workspace_area(buffer.area);
            let (card_rows, hint) = if inner_height >= 4 {
                (3, "x collapse")
            } else {
                (1, "x card")
            };
            assert_eq!(
                log_stream_height(rect, &state),
                usize::from(inner_height - card_rows)
            );
            assert!(text_in(&buffer, row(rect, card_rows)).contains(hint));
            assert!(text_in(&buffer, row(rect, card_rows + 1)).contains("error: diagnostic"));
        }
    }

    #[test]
    fn failure_headers_groups_and_drawer_share_exact_stream_geometry() {
        let layout = PanelLayout::default_layout();
        let demo = DemoCluster::new(fixed_time());
        let jobs = demo.jobs_for_run(demo.runs()[1].id);
        let log = LogIndex::from_text(
            concat!(
                "##[group]Run test suite\n",
                "before the error\n",
                "##[error]error[E0308]: mismatched types\n",
                " --> src/build.rs:18:2\n",
                "18 | build(offset);\n",
                "   | ^^^^^ expected usize\n",
                "error: secondary error\n",
                "error: third\n",
                "error: fourth\n",
                "error: fifth\n",
                "error: sixth\n",
                "##[endgroup]\n",
                "after the group"
            )
            .into(),
        );
        let mut state = UiState {
            theme: ThemeMode::Dark,
            truecolor: true,
            runs: demo.runs(),
            selected_run: 1,
            jobs: &jobs,
            zoomed: Some(PanelId::Logs),
            failure_banner_visible: true,
            log_scroll: 1,
            ..empty_state(&layout, &log)
        };
        let palette = Palette::new(state.theme, state.truecolor);
        let collapsed = draw(120, 16, &state);
        let banner = text_in(&collapsed, row(collapsed.area, 2));
        for label in [
            "▌ ✗ ",
            "E0308",
            "mismatched types",
            "src/build.rs:18:2",
            "1/6 ‹N n›",
            "x card",
            "D list",
        ] {
            assert!(banner.contains(label), "{banner}");
        }
        assert_eq!(collapsed[(1, 2)].fg, palette.error);
        assert_eq!(collapsed[(20, 2)].bg, palette.error_background);
        let sticky = text_in(&collapsed, row(collapsed.area, 3));
        assert!(sticky.contains("▾ 1  Run test suite"));
        assert!(sticky.contains("[ / ] group · Enter fold"));
        assert_eq!(collapsed[(1, 3)].bg, palette.bar);
        assert!(text_in(&collapsed, row(collapsed.area, 4)).contains("before the error"));

        state.failure_card_expanded = true;
        for (height, pinned) in [(5, 0), (11, 3), (12, 3), (13, 3), (14, 4)] {
            let buffer = draw(120, height, &state);
            let rect = workspace_area(buffer.area);
            assert_eq!(
                log_stream_height(rect, &state),
                usize::from(height - 4 - pinned)
            );
            let logs = text_in(&buffer, rect);
            assert_eq!(logs.contains("x collapse"), height >= 8);
            assert_eq!(logs.contains("▾ 1"), height >= 14);
        }

        let card = draw(120, 16, &state);
        let heading = text_in(&card, row(card.area, 2));
        let location = heading.find("src/build.rs:18:2").unwrap();
        let x = heading[..location].width() as u16;
        assert!(card[(x, 2)].modifier.contains(Modifier::UNDERLINED));
        assert!(heading.contains("1 of 6 ‹N n›"));
        let context = text_in(&card, row(card.area, 3));
        assert!(context.contains("build(offset);") && context.contains("^^^^^ expected usize"));
        let caret = context.find("^^^^^").unwrap();
        assert_eq!(
            card[(context[..caret].width() as u16, 3)].fg,
            palette.warning
        );
        assert!(text_in(&card, row(card.area, 4)).contains("y copy  o open  x collapse"));

        state.error_drawer_open = true;
        state.error_drawer_selected = 4;
        for (width, side, stream_height) in [(86, false, 9), (87, true, 14)] {
            let buffer = draw(width, 22, &state);
            let rect = workspace_area(buffer.area);
            assert_eq!(log_stream_height(rect, &state), stream_height);
            let expected_width =
                width - 2 - 1 - log_gutter(log.line_count()) - if side { 28 } else { 0 };
            assert_eq!(
                log_stream_text_width(rect, &state),
                usize::from(expected_width)
            );
            let drawer_x = if side { width - 29 } else { 1 };
            let head = Rect::new(drawer_x, 6, width - drawer_x - 1, 1);
            assert!(text_in(&buffer, head).contains("Errors (5/6)"));
            assert_eq!(buffer[(drawer_x, 6)].bg, palette.bar);
            assert!(text_in(&buffer, rect).contains("› 10"));
            let first_log = if side { 6 } else { 11 };
            assert!(text_in(&buffer, row(buffer.area, first_log)).contains("before the error"));
        }

        let folds = std::collections::HashSet::from([0]);
        let indices = log.visible_lines_with_folds(&folds);
        state.error_drawer_open = false;
        state.failure_banner_visible = false;
        state.log_scroll = 0;
        state.folded_groups = &folds;
        state.visible_log_indices = Some(&indices);
        let folded = draw(80, 16, &state);
        let folded_text = text_in(&folded, workspace_area(folded.area));
        assert!(folded_text.contains("▸ Run test suite · 11 lines folded · 6 errors"));
        assert!(!folded_text.contains("▾ 1") && !folded_text.contains("lines hidden"));
        assert!(text_in(&folded, row(folded.area, 3)).contains("after the group"));
    }

    #[test]
    fn details_keeps_the_failure_locator_at_three_rows() {
        let layout = PanelLayout::default_layout();
        let demo = DemoCluster::new(fixed_time());
        let jobs = demo.jobs_for_run(demo.runs()[1].id);
        let log = LogIndex::from_text("ok\nerror: test failed".into());
        let state = UiState {
            runs: demo.runs(),
            selected_run: 1,
            jobs: &jobs,
            focused: PanelId::Details,
            zoomed: Some(PanelId::Details),
            theme: ThemeMode::Dark,
            truecolor: true,
            ..empty_state(&layout, &log)
        };
        let buffer = draw(110, 5, &state);
        let locator = text_in(&buffer, row(buffer.area, 2));
        assert!(locator.contains("▌ ✗ integration-tests › Run integration tests"));
        assert!(locator.contains("Ln 2") && locator.contains("e Jump"));
        assert_eq!(buffer[(1, 2)].bg, Color::Rgb(42, 21, 25));
        assert_eq!(buffer[(1, 2)].fg, Color::Rgb(255, 107, 112));
    }

    #[test]
    fn breadcrumb_footer_and_switcher_follow_active_context() {
        use crate::types::QuickSwitchItem;

        let layout = PanelLayout::default_layout();
        let demo = DemoCluster::new(fixed_time());
        let jobs = demo.jobs_for_run(demo.runs()[0].id);
        let log = LogIndex::empty();
        let mut state = UiState {
            runs: demo.runs(),
            jobs: &jobs,
            selected_job: 1,
            theme: ThemeMode::Dark,
            truecolor: true,
            rate_limit_remaining: Some(101),
            status_message: Some("Layout restored"),
            spinner_frame: 2,
            ..empty_state(&layout, &log)
        };
        let normal = draw(110, 27, &state);
        let header = text_in(&normal, row(normal.area, 0));
        assert!(header.contains("harbor-labs/actions-tui › #1281 › cargo test (linux)  [DEMO]"));
        assert!(header.ends_with("● LIVE \n"));
        assert!(!header.contains("API") && !header.contains("µs"));
        for (focus, hints) in [
            (
                PanelId::Logs,
                "/ Search  n/N Errors  x Card  D List  z Zoom  ^K Switch",
            ),
            (
                PanelId::Jobs,
                "j/k Select  v Waterfall  o Open  z Zoom  ^K Switch",
            ),
            (
                PanelId::Runs,
                "j/k Select  r Refresh  o Open  z Zoom  ^K Switch",
            ),
            (
                PanelId::Details,
                "e/Enter Jump  o Open  y Copy  z Zoom  ^K Switch",
            ),
        ] {
            state.focused = focus;
            let buffer = draw(110, 27, &state);
            let footer = text_in(&buffer, row(buffer.area, 26));
            assert!(footer.contains(hints), "{footer}");
            assert!(footer.contains("Layout restored") && footer.ends_with("? Help  q Quit \n"));
            assert_eq!(buffer[(1, 26)].fg, Color::Rgb(124, 199, 255));
            assert!(buffer[(1, 26)].modifier.contains(Modifier::BOLD));
        }

        state.rate_limit_remaining = Some(100);
        state.idle_mode = true;
        state.error_banner = Some("Network error");
        state.error_drawer_open = true;
        let warning = draw(110, 27, &state);
        let header = text_in(&warning, row(warning.area, 0));
        assert!(header.contains("! API 100 left") && header.contains("○ IDLE 0% CPU"));
        let network = header.find("Network error").unwrap();
        assert_eq!(
            warning[(header[..network].width() as u16, 0)].fg,
            Color::Rgb(255, 107, 112)
        );
        assert!(
            text_in(&warning, row(warning.area, 26))
                .contains("j/k Preview  Enter Jump  x Card  D/Esc Close")
        );

        let items = (0..7)
            .map(|i| QuickSwitchItem {
                job_index: i,
                step_index: (i == 5).then_some(0),
                label: format!("Entry {i}"),
                detail: format!("Context for entry {i}"),
                status: if i == 4 {
                    RunStatus::InProgress
                } else {
                    RunStatus::Completed
                },
                conclusion: if i == 5 {
                    Some(Conclusion::Failure)
                } else if i == 4 {
                    None
                } else {
                    Some(Conclusion::Success)
                },
                is_failed: i == 5,
            })
            .collect::<Vec<_>>();
        state.idle_mode = false;
        state.quick_switch_open = true;
        state.quick_switch_query = "Entry";
        state.quick_switch_selected = 5;
        state.quick_switch_items = &items;
        let modal = draw(110, 27, &state);
        let popup = Rect::new(26, 7, 58, 13);
        let text = text_in(&modal, popup);
        assert!(!text.contains("Entry 0"));
        for item in [
            "> Entry█",
            "7 matches · failures first",
            "› ✗ Entry 5",
            "STEP",
            "Context for entry 5",
            "⠹ Entry 4",
            "✓ Entry 6",
            "Job",
            "↑↓ select  Enter open  Esc restore",
        ] {
            assert!(text.contains(item), "missing {item:?} in\n{text}");
        }
        assert_eq!(modal[(popup.x, popup.y)].fg, Color::Rgb(124, 199, 255));
        assert_eq!(
            modal[(popup.x + 1, popup.y + 10)].bg,
            Color::Rgb(20, 25, 34)
        );
        assert!(modal[(0, 2)].modifier.contains(Modifier::DIM));
        let selected_y = (popup.top()..popup.bottom())
            .find(|&y| text_in(&modal, row(modal.area, y)).contains("› ✗ Entry 5"))
            .unwrap();
        assert_eq!(modal[(popup.x + 1, selected_y)].bg, Color::Rgb(38, 49, 69));
        assert_eq!(
            modal[(popup.x + 4, selected_y)].fg,
            Color::Rgb(255, 107, 112)
        );
    }
}
