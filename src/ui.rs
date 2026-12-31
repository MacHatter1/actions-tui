use std::{borrow::Cow, ops::Range};

use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, StyledGrapheme},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    layout::{DragState, DropZone},
    types::{
        Conclusion, Job, JobStep, ListHit, PanelId, RunStatus, ThemeMode, UiState, format_duration,
        workspace_area,
    },
};

struct Palette {
    background: Color,
    text: Color,
    bar: Color,
    bar_text: Color,
    bar_muted: Color,
    selected: Color,
    selected_text: Color,
    border: Color,
    muted: Color,
    accent: Color,
    good: Color,
    warning: Color,
    error: Color,
    warning_background: Color,
    error_background: Color,
}

impl Palette {
    fn new(theme: ThemeMode) -> Self {
        let dark = Self {
            background: Color::Indexed(234),
            text: Color::Indexed(255),
            bar: Color::Indexed(236),
            bar_text: Color::Indexed(255),
            bar_muted: Color::Indexed(249),
            selected: Color::Indexed(238),
            selected_text: Color::Indexed(255),
            border: Color::Indexed(240),
            muted: Color::Indexed(249),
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
            ThemeMode::Dark => dark,
            ThemeMode::Light => Self {
                background: Color::Indexed(255),
                text: Color::Indexed(233),
                bar: Color::Indexed(253),
                bar_text: Color::Indexed(233),
                bar_muted: Color::Indexed(239),
                selected: Color::Indexed(252),
                selected_text: Color::Indexed(233),
                border: Color::Indexed(244),
                muted: Color::Indexed(240),
                accent: Color::Indexed(24),
                good: Color::Indexed(22),
                warning: Color::Indexed(94),
                error: Color::Indexed(124),
                warning_background: Color::Indexed(230),
                error_background: Color::Indexed(224),
            },
        }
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

    let palette = Palette::new(state.theme);
    frame
        .buffer_mut()
        .set_style(area, Style::new().fg(palette.text).bg(palette.background));
    render_header(frame, row(area, 0), state, &palette);
    if area.height > 1 {
        render_footer(frame, row(area, area.height - 1), state, &palette);
    }

    let rects = state
        .layout
        .compute_rects_with_zoom(workspace_area(area), state.zoomed);
    for &(panel, rect) in &rects {
        if rect.is_empty() {
            continue;
        }
        let block = panel_block(panel, state, &palette);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        if inner.is_empty() {
            continue;
        }
        match panel {
            PanelId::Runs => render_runs(frame, inner, state, &palette),
            PanelId::Jobs => render_jobs(frame, inner, state, &palette),
            PanelId::Logs => render_logs(frame, inner, state, &palette),
            PanelId::Details => render_details(frame, inner, state, &palette),
        }
    }

    if let Some(drag) = state.drag {
        let preview_label = drag.hover_target.and_then(|(target, zone)| {
            let (_, rect) = rects.iter().find(|&&(panel, _)| panel == target)?;
            render_drop_preview(
                frame,
                state.layout.drop_preview_rect(*rect, zone),
                target,
                zone,
                &palette,
            )
        });
        render_drag_ghost(frame, area, drag, preview_label);
    }
    if state.show_help {
        render_help(frame, area, &palette);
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

    let mut identity = vec![Span::styled(" actions-tui ", bold(palette.accent))];
    if state.resize_active {
        identity.push(palette.bar_muted("[RESIZING]  "));
    }
    identity.push(Span::raw(state.repo_label));
    if state.is_demo {
        identity.push(Span::styled("  [DEMO]", bold(palette.warning)));
    }
    identity.push(if state.idle_mode {
        Span::styled(
            "  ○ IDLE 0% CPU",
            Style::new().fg(palette.accent).add_modifier(Modifier::DIM),
        )
    } else {
        Span::styled("  ● LIVE", bold(palette.good))
    });

    let mut telemetry = Vec::new();
    if state.rate_limit_remaining.is_some() || state.rate_limit_limit.is_some() {
        let display = |value: Option<u32>| value.map_or_else(|| "—".to_owned(), |n| n.to_string());
        let remaining = display(state.rate_limit_remaining);
        let limit = display(state.rate_limit_limit);
        telemetry.push(palette.bar_muted(format!("  API {remaining}/{limit}")));
    }
    let us = state.last_frame_us;
    let latency = if us < 1_000 {
        format!("{us}µs")
    } else {
        format!("{}.{:02}ms", us / 1_000, us % 1_000 / 10)
    };
    telemetry.push(palette.bar_muted(format!("  {latency} ")));

    let mut identity = Line::from(identity);
    let telemetry = Line::from(telemetry);
    if let Some(error) = state.error_banner {
        let error = Span::styled(error, palette.error);
        if identity.width() + telemetry.width() + 8 > usize::from(area.width) {
            // On narrow terminals give the alert the first available cells.
            frame.render_widget(
                Line::from(vec![Span::styled("! ", bold(palette.error)), error]),
                area,
            );
            return;
        }
        identity
            .spans
            .extend([Span::styled("  ! ", bold(palette.error)), error]);
    }
    render_columns(frame, area, identity, telemetry);
}

fn panel_block(panel: PanelId, state: &UiState<'_>, palette: &Palette) -> Block<'static> {
    let focused = panel == state.focused;
    let dragging = state.drag.is_some_and(|drag| drag.source == panel);
    let title_color = if focused {
        palette.accent
    } else {
        palette.text
    };
    let mut title = vec![
        Span::styled(format!(" [{}] ", panel.short_key()), bold(title_color)),
        Span::styled(panel.title(), bold(title_color)),
        palette.muted("  ⠿"),
    ];
    if dragging {
        title.push(Span::styled("  [DRAGGING]", bold(palette.warning)));
    }
    if state.zoomed == Some(panel) {
        title.push(Span::styled("  [ZOOM]", bold(palette.accent)));
    }
    if panel == PanelId::Logs {
        let count = state.log.line_count();
        let errors = state.log.error_lines().len();
        let current = filtered_log_indices(state).map_or_else(
            || state.log_scroll.saturating_add(1).min(count),
            |indices| {
                indices
                    .get(state.log_scroll)
                    .or_else(|| indices.last())
                    .map_or(0, |idx| idx + 1)
            },
        );
        for (enabled, badge) in [
            (state.errors_only, "  [ERRORS ONLY]"),
            (state.log_wrap, "  [WRAP]"),
            (state.show_timestamps, "  [TS]"),
            (state.follow_log, "  [FOLLOW]"),
        ] {
            if enabled {
                title.push(Span::styled(badge, palette.accent));
            }
        }
        title.push(palette.muted(format!("  {} lines", grouped_count(count))));
        if errors > 0 {
            title.push(Span::styled(
                format!(
                    "  {} {}",
                    grouped_count(errors),
                    count_label(errors, "error", "errors")
                ),
                bold(palette.error),
            ));
        }
        title.push(palette.muted(format!("  Ln {}", grouped_count(current))));
        if !state.search_active && !state.search_query.is_empty() {
            title.push(Span::styled(
                format!("  {}", match_summary(state)),
                palette.accent,
            ));
        }
    }
    title.push(Span::raw(" "));

    let border = if dragging {
        palette.warning
    } else if focused {
        palette.accent
    } else {
        palette.border
    };
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .title(Line::from(title))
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
            (glyph, palette.accent)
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

fn selection_marker(selected: bool, palette: &Palette) -> Span<'static> {
    if selected {
        Span::styled("▌", palette.accent)
    } else {
        Span::raw(" ")
    }
}

fn record_timing(elapsed: u64, remaining: Option<u64>, palette: &Palette) -> Line<'static> {
    let mut line = Line::from(palette.muted(format!(" {} ", format_duration(elapsed))));
    if let Some(left) = remaining {
        line.spans.push(Span::styled(
            format!(" ~{} left ", format_duration(left)),
            palette.accent,
        ));
    }
    line
}

fn render_runs(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    if state.runs.is_empty() {
        frame.render_widget(Line::from(palette.muted(" No workflow runs.")), area);
        return;
    }

    for item in run_rows(area, state) {
        let run = &state.runs[item.index];
        let selected = item.index == state.selected_run;
        let title = if run.display_title.is_empty() {
            &run.name
        } else {
            &run.display_title
        };
        let name = Line::from(vec![
            selection_marker(selected, palette),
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
                Style::new().fg(palette.selected_text).bg(palette.selected),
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
    wide: u16,
    expanded_rows: usize,
) -> impl Iterator<Item = ListRow> {
    let height = if area.width < wide && area.height >= 2 {
        2
    } else {
        1
    };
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
    list_rows(area, state.runs.len(), state.selected_run, 78, 0)
}

fn job_rows(area: Rect, state: &UiState<'_>) -> impl Iterator<Item = ListRow> {
    let expanded = state
        .jobs
        .get(state.selected_job)
        .map_or(0, |job| job.steps.len());
    list_rows(area, state.jobs.len(), state.selected_job, 64, expanded)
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

    for item in job_rows(area, state) {
        let job = &state.jobs[item.index];
        let selected = item.index == state.selected_job;
        let first = row(area, item.offset);
        let (glyph, color) = status_symbol(job.status, job.conclusion, state, palette);
        let name = Line::from(vec![
            selection_marker(selected, palette),
            Span::styled(glyph, bold(color)),
            Span::raw(" "),
            Span::styled(
                job.name.as_str(),
                if selected {
                    bold(palette.selected_text)
                } else {
                    Style::new()
                },
            ),
        ]);
        let progress = job_progress(job, state, color, palette);
        let mut timing = record_timing(
            job.elapsed_secs(state.now),
            job.remaining_secs(state.now),
            palette,
        );

        if selected {
            frame.buffer_mut().set_style(
                Rect {
                    height: item.height,
                    ..first
                },
                Style::new().fg(palette.selected_text).bg(palette.selected),
            );
        }
        if item.height == 2 {
            render_columns(frame, first, name, Line::from(Vec::from(progress)));
            let runner = job.runner_name.as_deref().unwrap_or("Awaiting runner");
            render_columns(
                frame,
                row(area, item.offset + 1),
                Line::from(vec![Span::raw("   "), palette.muted(runner)]),
                timing,
            );
        } else {
            timing.spans.splice(..0, progress);
            render_columns(frame, first, name, timing);
        }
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
    color: Color,
    palette: &Palette,
) -> [Span<'static>; 4] {
    const CELLS: usize = 10;
    const EIGHTHS: [char; 8] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
    let ratio = job.progress_ratio(state.now);
    let eighths = (ratio * (CELLS * EIGHTHS.len()) as f64).floor() as usize;
    let solid = eighths / EIGHTHS.len();
    let partial = eighths % EIGHTHS.len();
    let mut filled = "█".repeat(solid);
    if partial > 0 {
        filled.push(EIGHTHS[partial - 1]);
    }
    [
        Span::raw("  "),
        Span::styled(filled, color),
        Span::styled(
            "░".repeat(CELLS - solid - usize::from(partial > 0)),
            palette.border,
        ),
        palette.muted(format!(" {:>3.0}% ", ratio * 100.0)),
    ]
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
        let label = Line::from(vec![
            palette.muted("   │ "),
            status_glyph(step.status, step.conclusion, state, palette),
            Span::raw(" "),
            Span::raw(step.name.as_str()),
        ]);
        let duration = step.elapsed_secs(state.now).map_or_else(
            || palette.muted(" — "),
            |secs| palette.muted(format!(" {} ", format_duration(secs))),
        );
        render_columns(frame, row(area, offset as u16), label, Line::from(duration));
    }
    if visible < usize::from(area.height) && visible < steps.len() {
        let summary = palette.muted(format!("   └ +{} more steps", steps.len() - visible));
        frame.render_widget(Line::from(summary), row(area, visible as u16));
    }
}

fn filtered_log_indices<'a>(state: &UiState<'a>) -> Option<&'a [usize]> {
    state.visible_log_indices.filter(|_| state.errors_only)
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
    let area = log_body(Block::bordered().inner(rect));
    let count = state.log.line_count();
    let filtered = filtered_log_indices(state);
    let total = filtered.map_or(count, <[usize]>::len);
    let height = usize::from(area.height);
    if area.is_empty() {
        return total;
    }
    if !state.log_wrap && filtered.is_none() {
        return total.saturating_sub(height);
    }

    let width = usize::from(area.width.saturating_sub(log_gutter(count)));
    let mut remaining = height;
    let mut next = None;
    let mut start = total.saturating_sub(1);
    for position in (0..total).rev() {
        let index = filtered.map_or(position, |indices| indices[position]);
        let gap = usize::from(next.is_some_and(|next| next > index + 1));
        let Some(budget) = remaining.checked_sub(gap).filter(|&budget| budget > 0) else {
            break;
        };
        let rows = if state.log_wrap && width > 0 {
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
        start = position;
        next = Some(index);
        remaining = budget - rows;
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

    let count = state.log.line_count();
    let filtered = filtered_log_indices(state);
    let total = filtered.map_or(count, <[usize]>::len);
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
        let idx = filtered.map_or(position, |indices| indices[position]);
        if let Some(last) = previous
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
                palette.background,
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
            Style::new().fg(palette.muted)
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

fn push_field<'a>(
    line: &mut Line<'a>,
    label: &'static str,
    value: impl Into<Cow<'a, str>>,
    palette: &Palette,
) {
    if !line.spans.is_empty() {
        line.spans.push(palette.muted("  ·  "));
    } else {
        line.spans.push(Span::raw(" "));
    }
    line.spans.push(palette.muted(label));
    line.spans.push(Span::raw(value));
}

fn detail_timing(elapsed: u64, estimate: Option<u64>, left: Option<u64>) -> String {
    let elapsed = format_duration(elapsed);
    match (estimate, left) {
        (Some(estimate), Some(left)) => format!(
            "{elapsed} / {} est.  (~{} left)",
            format_duration(estimate),
            format_duration(left)
        ),
        (Some(estimate), None) => format!("{elapsed} / {} est.", format_duration(estimate)),
        (None, _) => elapsed,
    }
}

fn url_field<'a>(label: &'static str, url: &'a str, available: u16, palette: &Palette) -> Line<'a> {
    let url = if 1 + label.len() + url.width() > usize::from(available) {
        url.strip_prefix("https://").unwrap_or(url)
    } else {
        url
    };
    let mut line = Line::default();
    push_field(&mut line, label, url, palette);
    line
}

fn render_details(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
    let Some(run) = state.runs.get(state.selected_run) else {
        frame.render_widget(
            Line::from(palette.muted(" Select a run to view its details.")),
            area,
        );
        return;
    };

    let mut workflow = Line::default();
    push_field(&mut workflow, "Workflow ", run.name.as_str(), palette);
    push_field(&mut workflow, "Branch ", run.head_branch.as_str(), palette);
    let mut run_info = Line::default();
    let sha_end = run
        .head_sha
        .char_indices()
        .nth(7)
        .map_or(run.head_sha.len(), |(i, _)| i);
    push_field(&mut run_info, "Commit ", &run.head_sha[..sha_end], palette);
    push_field(&mut run_info, "Event ", run.event.as_str(), palette);
    push_field(
        &mut run_info,
        "Run ",
        detail_timing(
            run.elapsed_secs(state.now),
            run.estimated_duration_secs,
            run.remaining_secs(state.now),
        ),
        palette,
    );
    let mut lines = vec![workflow, run_info];

    let selected_job = state.jobs.get(state.selected_job);
    if let Some(job) = selected_job {
        let mut job_info = Line::default();
        push_field(&mut job_info, "Job ", job.name.as_str(), palette);
        push_field(
            &mut job_info,
            "Runner ",
            job.runner_name.as_deref().unwrap_or("Awaiting runner"),
            palette,
        );
        lines.push(job_info);

        let mut job_timing = Line::default();
        push_field(
            &mut job_timing,
            "Job time ",
            detail_timing(
                job.elapsed_secs(state.now),
                job.estimated_duration_secs,
                job.remaining_secs(state.now),
            ),
            palette,
        );
        let errors = state.log.error_lines().len();
        let warnings = state.log.warning_lines().len();
        job_timing.spans.extend([
            palette.muted("  ·  "),
            Span::styled(
                format!(
                    "{} {}",
                    grouped_count(errors),
                    count_label(errors, "error", "errors")
                ),
                if errors > 0 {
                    palette.error
                } else {
                    palette.muted
                },
            ),
            palette.muted("  /  "),
            Span::styled(
                format!(
                    "{} {}",
                    grouped_count(warnings),
                    count_label(warnings, "warning", "warnings")
                ),
                if warnings > 0 {
                    palette.warning
                } else {
                    palette.muted
                },
            ),
        ]);
        lines.push(job_timing);

        if let Some(error) = state.log.first_error()
            && let Some(preview) = state.log.clean_line(error)
        {
            lines.push(Line::from(vec![
                Span::styled(" First error  ", bold(palette.error)),
                Span::styled(preview, palette.error),
            ]));
        }

        lines.push(url_field("URL ", &job.html_url, area.width, palette));
    }

    lines.push(url_field("Run URL ", &run.html_url, area.width, palette));
    for (offset, line) in lines.into_iter().take(usize::from(area.height)).enumerate() {
        frame.render_widget(line, row(area, offset as u16));
    }
}

fn render_drop_preview(
    frame: &mut Frame<'_>,
    area: Rect,
    target: PanelId,
    zone: DropZone,
    palette: &Palette,
) -> Option<u16> {
    if area.is_empty() {
        return None;
    }

    let label = match zone {
        DropZone::Center => format!("SWAP WITH {}", target.title()),
        DropZone::Left => "DOCK LEFT".to_owned(),
        DropZone::Right => "DOCK RIGHT".to_owned(),
        DropZone::Top => "DOCK TOP".to_owned(),
        DropZone::Bottom => "DOCK BOTTOM".to_owned(),
    };
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(bold(palette.accent))
        .style(Style::new().fg(palette.bar_text).bg(palette.bar));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if !inner.is_empty() {
        let label_row = row(inner, inner.height / 2);
        frame.render_widget(
            Line::from(Span::styled(label, bold(palette.bar_text))).centered(),
            label_row,
        );
        return Some(label_row.y);
    }
    None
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
    format!(
        "{} {}",
        grouped_count(count),
        count_label(count, "match", "matches")
    )
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>, palette: &Palette) {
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

    let mut hints = Vec::new();
    let summary;
    let jumps = if state.search_query.is_empty() {
        ("e/n/N", "errors")
    } else {
        summary = match_summary(state);
        ("n/N", summary.as_str())
    };
    for (keys, action) in [
        ("q", "quit"),
        ("1-4/Tab", "focus"),
        ("j/k", "nav"),
        jumps,
        ("/", "search"),
        ("z", "zoom"),
        ("E", "errors only"),
        ("?", "help"),
        ("w", "wrap"),
        ("t", "timestamps"),
        ("f", "follow"),
    ] {
        hints.extend([
            Span::styled(format!(" {keys}"), bold(palette.accent)),
            palette.bar_muted(format!(":{action} ")),
        ]);
    }
    let hints = Line::from(hints);
    if let Some(message) = state.status_message {
        render_columns(
            frame,
            area,
            hints,
            Line::from(Span::styled(format!("  {message} "), palette.warning)),
        );
    } else {
        frame.render_widget(hints, area);
    }
}

fn render_help(frame: &mut Frame<'_>, area: Rect, palette: &Palette) {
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
    let width = area.width.min(78);
    let height = area.height.min(lines.len() as u16 + 2);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let content = lines.map(|(keys, action)| {
        Line::from(vec![
            Span::styled(format!(" {keys:<23}"), bold(palette.accent)),
            Span::raw(action),
        ])
    });
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(Vec::from(content)).block(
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

    fn fixed_time() -> chrono::DateTime<chrono::Utc> {
        "2026-12-31T11:00:00Z".parse().unwrap()
    }

    fn empty_state<'a>(layout: &'a PanelLayout, log: &'a LogIndex) -> UiState<'a> {
        UiState {
            now: fixed_time(),
            repo_label: "harbor-labs/actions-tui",
            is_demo: true,
            theme: ThemeMode::Auto,
            layout,
            zoomed: None,
            focused: PanelId::Logs,
            drag: None,
            resize_active: false,
            runs: &[],
            selected_run: 0,
            jobs: &[],
            selected_job: 0,
            log,
            log_scroll: 0,
            log_hscroll: 0,
            log_loading: false,
            errors_only: false,
            visible_log_indices: None,
            show_timestamps: false,
            log_wrap: false,
            follow_log: false,
            spinner_frame: 0,
            search_query: "",
            search_active: false,
            search_matches: &[],
            current_search_match: None,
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
            "API 4992/5000",
            "180µs",
            "██████████ 100%",
            "█▋░░░░░░░░  17%",
            "~5m 24s left",
            "~2m 38s left",
            "Compile workspace",
            "Workflow CI / Build & Test",
            "Branch main",
            "Commit 9d827fa",
            "Event push",
            "Runner GitHub Actions 4",
            jobs[1].html_url.trim_start_matches("https://"),
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }

        for panel in PanelId::ALL {
            let rect = panel_rect(&buffer, &layout, panel);
            let title = format!("[{}] {}", panel.short_key(), panel.title());
            assert!(text_in(&buffer, row(rect, 0)).contains(&title));
            assert_eq!(
                buffer[(rect.x, rect.y)].fg,
                if panel == state.focused {
                    Palette::new(state.theme).accent
                } else {
                    Palette::new(state.theme).border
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
            "4 errors",
            "Ln 64,210",
            "64210 ▶ ##[error]error[E0308]: mismatched types",
        ] {
            assert!(logs.contains(expected), "missing {expected:?} in\n{logs}");
        }
        assert_eq!(
            buffer[(log_rect.x + 8, log_rect.y + 1)].fg,
            Palette::new(state.theme).error
        );
        let details = panel_rect(&buffer, &layout, PanelId::Details);
        assert!(text_in(&buffer, details).contains("First error  ##[error]error[E0308]"));
    }

    #[test]
    fn previews_all_five_drop_zones() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let target = PanelId::Logs;
        for (zone, expected) in [
            (DropZone::Center, "SWAP WITH Log Viewer"),
            (DropZone::Left, "DOCK LEFT"),
            (DropZone::Right, "DOCK RIGHT"),
            (DropZone::Top, "DOCK TOP"),
            (DropZone::Bottom, "DOCK BOTTOM"),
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
            assert_eq!(buffer[(preview.x, preview.y)].symbol(), "╭");
            assert_eq!(
                buffer[(preview.x, preview.y)].fg,
                Palette::new(state.theme).accent
            );
            assert!(
                text_in(&buffer, panel_rect(&buffer, &layout, PanelId::Runs))
                    .contains("[DRAGGING]")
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
            (20, 5),
            (512, 160),
            (u16::MAX, 3),
        ] {
            for show_help in [false, true] {
                state.show_help = show_help;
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
            "Ln 0",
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
        assert!(!text_in(&buffer, row(logs, 0)).contains("0 matches"));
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
            assert!(footer.contains(&format!("n/N:{summary} ")), "{footer:?}");
            assert!(text_in(&buffer, row(logs, 0)).contains(summary));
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
            "q:quit",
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
            Palette::new(state.theme).warning
        );
        assert_eq!(
            buffer[(logs.x + 4, body_first + 2)].fg,
            Palette::new(state.theme).error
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
        assert!(text_in(&buffer, row(logs, 0)).contains("Ln 4"));
        assert!(!text_in(&buffer, row(logs, 1)).contains('◆'));
    }

    #[test]
    fn applies_adaptive_themes_to_canvas_bars_and_selection() {
        let layout = PanelLayout::default_layout();
        let log = LogIndex::empty();
        let demo = DemoCluster::new(fixed_time());
        for (theme, expected_background) in [
            (ThemeMode::Auto, Color::Reset),
            (ThemeMode::Dark, Color::Indexed(234)),
            (ThemeMode::Light, Color::Indexed(255)),
        ] {
            let state = UiState {
                theme,
                focused: PanelId::Runs,
                zoomed: Some(PanelId::Runs),
                runs: demo.runs(),
                ..empty_state(&layout, &log)
            };
            let palette = Palette::new(theme);
            let buffer = draw(100, 16, &state);
            assert_eq!(buffer[(0, 0)].bg, palette.bar);
            assert_eq!(buffer[(0, 1)].fg, palette.accent);
            assert_eq!(buffer[(1, 2)].symbol(), "▌");
            assert_eq!(buffer[(1, 2)].bg, palette.selected);
            assert_eq!(buffer[(99, 2)].bg, expected_background);
            assert!(text_in(&buffer, row(buffer.area, 1)).contains("[ZOOM]"));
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
        let palette = Palette::new(state.theme);
        let buffer = draw(80, 7, &state);
        assert!(text_in(&buffer, row(buffer.area, 2)).contains("ABCDEFGHIJK"));
        assert!(!text_in(&buffer, buffer.area).contains("OFFSCREEN"));
        for (x, foreground, background) in [
            (6, Color::Red, Color::Blue),
            (7, Color::LightRed, Color::White),
            (8, Color::Indexed(99), Color::Rgb(1, 2, 3)),
            (9, Color::Rgb(4, 5, 6), Color::Indexed(123)),
            (10, palette.text, palette.background),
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
        let palette = Palette::new(state.theme);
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
            assert_eq!(buffer[(2, 2)].fg, Palette::new(state.theme).accent);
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
            "[ZOOM]",
            "[ERRORS ONLY]",
            "[WRAP]",
            "[TS]",
            "[FOLLOW]",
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
        assert!(text.contains("Ln 1,242"));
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
        for (width, stride) in [(60, 2), (100, 1)] {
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
}
