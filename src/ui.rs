use std::borrow::Cow;

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    layout::DropZone,
    types::{
        Conclusion, Job, JobStep, PanelId, RunStatus, UiState, format_duration, workspace_area,
    },
};

const BACKGROUND: Color = Color::Indexed(234);
const BAR: Color = Color::Indexed(236);
const SELECTED: Color = Color::Indexed(238);
const BORDER: Color = Color::Indexed(240);
const MUTED: Color = Color::Indexed(249);
const TEXT: Color = Color::Indexed(255);
const ACCENT: Color = Color::LightCyan;
const GOOD: Color = Color::LightGreen;
const WARNING: Color = Color::LightYellow;
const ERROR: Color = Color::LightRed;

pub fn render(frame: &mut Frame<'_>, state: &UiState<'_>) {
    let area = frame.area();
    if area.is_empty() {
        return;
    }

    frame
        .buffer_mut()
        .set_style(area, Style::new().fg(TEXT).bg(BACKGROUND));
    render_header(frame, row(area, 0), state);
    if area.height > 1 {
        render_footer(frame, row(area, area.height - 1), state);
    }

    let rects = state.layout.compute_rects(workspace_area(area));
    for &(panel, rect) in &rects {
        if rect.is_empty() {
            continue;
        }
        let block = panel_block(panel, state);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        if inner.is_empty() {
            continue;
        }
        match panel {
            PanelId::Runs => render_runs(frame, inner, state),
            PanelId::Jobs => render_jobs(frame, inner, state),
            PanelId::Logs => render_logs(frame, inner, state),
            PanelId::Details => render_details(frame, inner, state),
        }
    }

    if let Some((target, zone)) = state.drag.and_then(|drag| drag.hover_target)
        && let Some((_, rect)) = rects.iter().find(|&&(panel, _)| panel == target)
    {
        render_drop_preview(
            frame,
            state.layout.drop_preview_rect(*rect, zone),
            target,
            zone,
        );
    }
    if state.show_help {
        render_help(frame, area);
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

fn muted<'a>(text: impl Into<Cow<'a, str>>) -> Span<'a> {
    Span::styled(text, MUTED)
}

fn render_header(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>) {
    frame.buffer_mut().set_style(area, Style::new().bg(BAR));

    let mut identity = vec![
        Span::styled(" actions-tui ", bold(ACCENT)),
        Span::raw(state.repo_label),
    ];
    if state.is_demo {
        identity.push(Span::styled("  [DEMO]", bold(WARNING)));
    }
    identity.push(if state.idle_mode {
        Span::styled(
            "  ○ IDLE 0% CPU",
            Style::new().fg(ACCENT).add_modifier(Modifier::DIM),
        )
    } else {
        Span::styled("  ● LIVE", bold(GOOD))
    });

    let mut telemetry = Vec::new();
    if state.rate_limit_remaining.is_some() || state.rate_limit_limit.is_some() {
        let display = |value: Option<u32>| value.map_or_else(|| "—".to_owned(), |n| n.to_string());
        let remaining = display(state.rate_limit_remaining);
        let limit = display(state.rate_limit_limit);
        telemetry.push(muted(format!("  API {remaining}/{limit}")));
    }
    let us = state.last_frame_us;
    let latency = if us < 1_000 {
        format!("{us}µs")
    } else {
        format!("{}.{:02}ms", us / 1_000, us % 1_000 / 10)
    };
    telemetry.push(muted(format!("  {latency} ")));

    let mut identity = Line::from(identity);
    let telemetry = Line::from(telemetry);
    if let Some(error) = state.error_banner {
        let error = Span::styled(error, ERROR);
        if identity.width() + telemetry.width() + 8 > usize::from(area.width) {
            // On narrow terminals give the alert the first available cells.
            frame.render_widget(
                Line::from(vec![Span::styled("! ", bold(ERROR)), error]),
                area,
            );
            return;
        }
        identity
            .spans
            .extend([Span::styled("  ! ", bold(ERROR)), error]);
    }
    render_columns(frame, area, identity, telemetry);
}

fn panel_block<'a>(panel: PanelId, state: &UiState<'a>) -> Block<'a> {
    let focused = panel == state.focused;
    let dragging = state.drag.is_some_and(|drag| drag.source == panel);
    let title_color = if focused { ACCENT } else { TEXT };
    let mut title = vec![
        Span::styled(format!(" [{}] ", panel.short_key()), bold(title_color)),
        Span::styled(panel.title(), bold(title_color)),
        muted("  ⠿"),
    ];
    if dragging {
        title.push(Span::styled("  [DRAGGING]", bold(WARNING)));
    }
    if panel == PanelId::Logs {
        let count = state.log.line_count();
        let errors = state.log.error_lines().len();
        let current = state.log_scroll.saturating_add(1).min(count);
        title.push(muted(format!("  {} lines", grouped_count(count))));
        if errors > 0 {
            title.push(Span::styled(
                format!(
                    "  {} {}",
                    grouped_count(errors),
                    count_label(errors, "error", "errors")
                ),
                bold(ERROR),
            ));
        }
        title.push(muted(format!("  Ln {}", grouped_count(current))));
        if !state.search_active && !state.search_query.is_empty() {
            title.push(Span::styled(format!("  {}", match_summary(state)), ACCENT));
        }
    }
    title.push(Span::raw(" "));

    let border = if dragging {
        WARNING
    } else if focused {
        ACCENT
    } else {
        BORDER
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

fn status_symbol(status: RunStatus, conclusion: Option<Conclusion>) -> (&'static str, Color) {
    match conclusion {
        Some(Conclusion::Success) => ("✓", GOOD),
        Some(conclusion) if conclusion.is_failure() => ("✗", ERROR),
        Some(Conclusion::Cancelled) => ("⊘", WARNING),
        Some(_) => ("○", MUTED),
        None if status == RunStatus::InProgress => ("●", ACCENT),
        None => ("○", MUTED),
    }
}

fn status_glyph(status: RunStatus, conclusion: Option<Conclusion>) -> Span<'static> {
    let (glyph, color) = status_symbol(status, conclusion);
    Span::styled(glyph, bold(color))
}

fn selection_marker(selected: bool) -> Span<'static> {
    if selected {
        Span::styled("▌", ACCENT)
    } else {
        Span::raw(" ")
    }
}

fn record_timing(elapsed: u64, remaining: Option<u64>) -> Line<'static> {
    let mut line = Line::from(muted(format!(" {} ", format_duration(elapsed))));
    if let Some(left) = remaining {
        line.spans.push(Span::styled(
            format!(" ~{} left ", format_duration(left)),
            ACCENT,
        ));
    }
    line
}

fn render_runs(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>) {
    if state.runs.is_empty() {
        frame.render_widget(Line::from(muted(" No workflow runs.")), area);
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
            selection_marker(selected),
            status_glyph(run.status, run.conclusion),
            Span::styled(format!(" #{} ", run.run_number), MUTED),
            Span::styled(
                title.as_str(),
                if selected { bold(TEXT) } else { Style::new() },
            ),
        ]);
        let branch = muted(format!("   {}", run.head_branch));
        let mut timing = record_timing(run.elapsed_secs(state.now), run.remaining_secs(state.now));

        let first = row(area, item.offset);
        if selected {
            frame.buffer_mut().set_style(
                Rect {
                    height: item.height,
                    ..first
                },
                Style::new().bg(SELECTED),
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

pub(crate) fn item_index_at(
    panel: PanelId,
    rect: Rect,
    col: u16,
    row: u16,
    state: &UiState<'_>,
) -> Option<usize> {
    let inner = Block::bordered().inner(rect);
    if !inner.contains(ratatui::layout::Position::new(col, row)) {
        return None;
    }
    let offset = row - inner.y;
    let contains = |item: &ListRow| (item.offset..item.offset + item.height).contains(&offset);
    match panel {
        PanelId::Runs => run_rows(inner, state).find(contains),
        PanelId::Jobs => job_rows(inner, state).find(contains),
        PanelId::Logs | PanelId::Details => None,
    }
    .map(|item| item.index)
}

fn render_jobs(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>) {
    if state.jobs.is_empty() {
        frame.render_widget(Line::from(muted(" No jobs available for this run.")), area);
        return;
    }

    for item in job_rows(area, state) {
        let job = &state.jobs[item.index];
        let selected = item.index == state.selected_job;
        let first = row(area, item.offset);
        let (_, color) = status_symbol(job.status, job.conclusion);
        let name = Line::from(vec![
            selection_marker(selected),
            status_glyph(job.status, job.conclusion),
            Span::raw(" "),
            Span::styled(
                job.name.as_str(),
                if selected { bold(TEXT) } else { Style::new() },
            ),
        ]);
        let progress = job_progress(job, state, color);
        let mut timing = record_timing(job.elapsed_secs(state.now), job.remaining_secs(state.now));

        if selected {
            frame.buffer_mut().set_style(
                Rect {
                    height: item.height,
                    ..first
                },
                Style::new().bg(SELECTED),
            );
        }
        if item.height == 2 {
            render_columns(frame, first, name, Line::from(Vec::from(progress)));
            let runner = job.runner_name.as_deref().unwrap_or("Awaiting runner");
            render_columns(
                frame,
                row(area, item.offset + 1),
                Line::from(vec![Span::raw("   "), muted(runner)]),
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
            render_steps(frame, steps_area, &job.steps, state);
        }
    }
}

fn job_progress(job: &Job, state: &UiState<'_>, color: Color) -> [Span<'static>; 4] {
    const CELLS: usize = 10;
    let ratio = job.progress_ratio(state.now);
    let filled = (ratio * CELLS as f64).floor() as usize;
    [
        Span::raw("  "),
        Span::styled("█".repeat(filled), color),
        Span::styled("░".repeat(CELLS - filled), BORDER),
        muted(format!(" {:>3.0}% ", ratio * 100.0)),
    ]
}

fn render_steps(frame: &mut Frame<'_>, area: Rect, steps: &[JobStep], state: &UiState<'_>) {
    let available = usize::from(area.height);
    let show_summary = steps.len() > available && available > 1;
    let visible = available - usize::from(show_summary);
    for (offset, step) in steps.iter().take(visible).enumerate() {
        let label = Line::from(vec![
            muted("   │ "),
            status_glyph(step.status, step.conclusion),
            Span::raw(" "),
            Span::raw(step.name.as_str()),
        ]);
        let duration = step.elapsed_secs(state.now).map_or_else(
            || muted(" — "),
            |secs| muted(format!(" {} ", format_duration(secs))),
        );
        render_columns(frame, row(area, offset as u16), label, Line::from(duration));
    }
    if show_summary {
        let summary = muted(format!("   └ +{} more steps", steps.len() - visible));
        frame.render_widget(Line::from(summary), row(area, visible as u16));
    }
}

fn render_logs(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>) {
    if state.log_loading {
        frame.render_widget(
            Line::from(Span::styled(" ◌ Loading job logs…", bold(ACCENT))),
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
        frame.render_widget(Line::from(muted(message)), area);
        return;
    }

    let gutter = state.log.line_count().ilog10() as usize + 1;
    let active_match = state
        .current_search_match
        .and_then(|index| state.search_matches.get(index));
    let buffer = frame.buffer_mut();
    for (offset, idx) in state
        .log
        .visible_slice(state.log_scroll, usize::from(area.height))
        .enumerate()
    {
        let Some(line) = state.log.clean_line(idx) else {
            continue;
        };
        let is_error = state.log.is_error_line(idx);
        let is_warning = state.log.is_warning_line(idx);
        let is_active_match = active_match == Some(&idx);
        let is_match = state.search_matches.binary_search(&idx).is_ok();
        let (marker, color) = if is_error {
            ("▶", ERROR)
        } else if is_warning {
            ("!", WARNING)
        } else if is_match {
            ("◆", ACCENT)
        } else {
            (" ", TEXT)
        };
        let background = if is_active_match {
            Color::Indexed(24)
        } else if is_match {
            Color::Indexed(237)
        } else if is_error {
            Color::Indexed(52)
        } else {
            BACKGROUND
        };
        let base = Style::new().bg(background);
        let gutter_style = if is_active_match {
            bold(ACCENT)
        } else {
            Style::new().fg(MUTED)
        };
        let row = row(area, offset as u16);
        buffer.set_style(row, base);
        let number = format!(" {:>gutter$} ", idx + 1);
        let width = usize::from(row.width);
        let (x, y) = buffer.set_stringn(row.x, row.y, number, width, base.patch(gutter_style));
        let (x, y) = buffer.set_stringn(x, y, marker, usize::from(row.right() - x), base.fg(color));
        if row.right().saturating_sub(x) > 1 {
            let (padding, visible) = clip_log_line(&line, state.log_hscroll);
            if padding < usize::from(row.right() - x - 1) {
                let x = x + 1 + padding as u16;
                buffer.set_stringn(x, y, visible, usize::from(row.right() - x), base.fg(color));
            }
        }
    }
}

fn clip_log_line(text: &str, mut cells: usize) -> (usize, &str) {
    if cells == 0 {
        return (0, text);
    }

    let mut start = 0;
    for grapheme in Span::raw(text).styled_graphemes(Style::new()) {
        let symbol = grapheme.symbol;
        let mut chars = symbol.chars();
        let width = match (chars.next(), chars.next()) {
            (Some(ch), None) => ch.width().unwrap_or(0),
            _ if symbol.chars().any(char::is_control) => 0,
            _ => symbol.width(),
        };
        start += symbol.len();
        if width >= cells {
            // A partially clipped wide glyph leaves its remaining cells blank.
            return (width - cells, &text[start..]);
        }
        cells -= width;
    }
    (0, "")
}

fn push_field<'a>(line: &mut Line<'a>, label: &'static str, value: impl Into<Cow<'a, str>>) {
    if !line.spans.is_empty() {
        line.spans.push(muted("  ·  "));
    } else {
        line.spans.push(Span::raw(" "));
    }
    line.spans.push(muted(label));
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

fn url_field<'a>(label: &'static str, url: &'a str, available: u16) -> Line<'a> {
    let url = if 1 + label.len() + url.width() > usize::from(available) {
        url.strip_prefix("https://").unwrap_or(url)
    } else {
        url
    };
    let mut line = Line::default();
    push_field(&mut line, label, url);
    line
}

fn render_details(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>) {
    let Some(run) = state.runs.get(state.selected_run) else {
        frame.render_widget(
            Line::from(muted(" Select a run to view its details.")),
            area,
        );
        return;
    };

    let mut workflow = Line::default();
    push_field(&mut workflow, "Workflow ", run.name.as_str());
    push_field(&mut workflow, "Branch ", run.head_branch.as_str());
    let mut run_info = Line::default();
    let sha_end = run
        .head_sha
        .char_indices()
        .nth(7)
        .map_or(run.head_sha.len(), |(i, _)| i);
    push_field(&mut run_info, "Commit ", &run.head_sha[..sha_end]);
    push_field(&mut run_info, "Event ", run.event.as_str());
    push_field(
        &mut run_info,
        "Run ",
        detail_timing(
            run.elapsed_secs(state.now),
            run.estimated_duration_secs,
            run.remaining_secs(state.now),
        ),
    );
    let mut lines = vec![workflow, run_info];

    let selected_job = state.jobs.get(state.selected_job);
    if let Some(job) = selected_job {
        let mut job_info = Line::default();
        push_field(&mut job_info, "Job ", job.name.as_str());
        push_field(
            &mut job_info,
            "Runner ",
            job.runner_name.as_deref().unwrap_or("Awaiting runner"),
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
        );
        let errors = state.log.error_lines().len();
        let warnings = state.log.warning_lines().len();
        job_timing.spans.extend([
            muted("  ·  "),
            Span::styled(
                format!(
                    "{} {}",
                    grouped_count(errors),
                    count_label(errors, "error", "errors")
                ),
                if errors > 0 { ERROR } else { MUTED },
            ),
            muted("  /  "),
            Span::styled(
                format!(
                    "{} {}",
                    grouped_count(warnings),
                    count_label(warnings, "warning", "warnings")
                ),
                if warnings > 0 { WARNING } else { MUTED },
            ),
        ]);
        lines.push(job_timing);

        if let Some(error) = state.log.first_error()
            && let Some(preview) = state.log.clean_line(error)
        {
            lines.push(Line::from(vec![
                Span::styled(" First error  ", bold(ERROR)),
                Span::styled(preview, ERROR),
            ]));
        }

        lines.push(url_field("URL ", &job.html_url, area.width));
    }

    lines.push(url_field("Run URL ", &run.html_url, area.width));
    for (offset, line) in lines.into_iter().take(usize::from(area.height)).enumerate() {
        frame.render_widget(line, row(area, offset as u16));
    }
}

fn render_drop_preview(frame: &mut Frame<'_>, area: Rect, target: PanelId, zone: DropZone) {
    if area.is_empty() {
        return;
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
        .border_style(bold(ACCENT))
        .style(Style::new().bg(Color::Indexed(24)));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if !inner.is_empty() {
        frame.render_widget(
            Line::from(Span::styled(label, bold(Color::White))).centered(),
            row(inner, inner.height / 2),
        );
    }
}

fn match_summary(state: &UiState<'_>) -> String {
    let count = state.search_matches.len();
    format!(
        "{} {}",
        grouped_count(count),
        count_label(count, "match", "matches")
    )
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &UiState<'_>) {
    frame.buffer_mut().set_style(area, Style::new().bg(BAR));

    if state.search_active {
        let instructions = Line::from(vec![
            muted("  "),
            Span::styled("[Enter]", bold(ACCENT)),
            muted(" search  "),
            Span::styled("[Esc]", bold(ACCENT)),
            muted(" cancel"),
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
        let input_style = bold(ACCENT).bg(BAR);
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
        ("p", "preset"),
        ("R", "reset"),
        ("drag title", "move"),
        ("?", "help"),
    ] {
        hints.extend([
            Span::styled(format!(" {keys}"), bold(ACCENT)),
            muted(format!(":{action} ")),
        ]);
    }
    let hints = Line::from(hints);
    if let Some(message) = state.status_message {
        render_columns(
            frame,
            area,
            hints,
            Line::from(Span::styled(format!("  {message} "), WARNING)),
        );
    } else {
        frame.render_widget(hints, area);
    }
}

fn render_help(frame: &mut Frame<'_>, area: Rect) {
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
    let width = area.width.min(68);
    let height = area.height.min(lines.len() as u16 + 2);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let content = lines.map(|(keys, action)| {
        Line::from(vec![
            Span::styled(format!(" {keys:<17}"), bold(ACCENT)),
            Span::raw(action),
        ])
    });
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(Vec::from(content)).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(bold(ACCENT))
                .style(Style::new().fg(TEXT).bg(BAR))
                .title(Span::styled(" Keyboard & Mouse ", bold(TEXT))),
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
            layout,
            focused: PanelId::Logs,
            drag: None,
            runs: &[],
            selected_run: 0,
            jobs: &[],
            selected_job: 0,
            log,
            log_scroll: 0,
            log_hscroll: 0,
            log_loading: false,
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
            "█░░░░░░░░░  17%",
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
                    ACCENT
                } else {
                    BORDER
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
        assert_eq!(buffer[(log_rect.x + 8, log_rect.y + 1)].fg, ERROR);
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
            assert_eq!(buffer[(preview.x, preview.y)].fg, ACCENT);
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
            let body = Rect::new(logs.x + 6, logs.y + 1, logs.width - 7, 1);
            let visible = text_in(&buffer, body);
            assert_eq!(visible.trim_end(), expected, "scroll {scroll}");
        }

        assert_eq!(clip_log_line("", 1), (0, ""));
        assert_eq!(clip_log_line("\te\u{301}z", 1), (0, "z"));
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
        assert_eq!(buffer[(logs.x + 4, body_first + 1)].fg, WARNING);
        assert_eq!(buffer[(logs.x + 4, body_first + 2)].fg, ERROR);
        assert_ne!(
            buffer[(logs.x + 4, body_first)].bg,
            buffer[(logs.x + 4, body_first + 3)].bg
        );

        for scroll in [log.raw_line(0).unwrap().width(), usize::MAX] {
            state.log_hscroll = scroll;
            let buffer = draw(120, 40, &state);
            let visible = text_in(&buffer, row(logs, 1));
            assert_eq!(visible.trim().trim_matches('│').trim(), "1 ◆");
        }
        state.log_scroll = usize::MAX;
        let buffer = draw(120, 40, &state);
        assert!(text_in(&buffer, row(logs, 0)).contains("Ln 4"));
        assert!(!text_in(&buffer, row(logs, 1)).contains('◆'));
    }
}
