use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

use memchr::{memchr, memchr_iter, memchr2, memchr3_iter, memmem::Finder};

use crate::types::{FailureSummary, LogGroup};

/// An immutable index into one contiguous UTF-8 log.
#[derive(Debug, Default, Clone)]
pub struct LogIndex {
    raw: String,
    line_starts: Vec<usize>,
    error_lines: Vec<usize>,
    warning_lines: Vec<usize>,
    groups: Vec<LogGroup>,
}

impl LogIndex {
    pub fn from_text(raw: String) -> Self {
        let mut index = Self {
            raw,
            ..Self::default()
        };
        if index.raw.is_empty() {
            return index;
        }

        let mut start = 0;
        let mut open_groups: Vec<usize> = Vec::new();
        for end in memchr_iter(b'\n', index.raw.as_bytes()).chain(std::iter::once(index.raw.len()))
        {
            if start == index.raw.len() {
                break;
            }

            let idx = index.line_starts.len();
            index.line_starts.push(start);
            let line = clean(line_content(&index.raw[start..end]), false);
            if let Some(title) = line.strip_prefix("##[group]") {
                open_groups.push(index.groups.len());
                index.groups.push(LogGroup {
                    start_line: idx,
                    end_line: idx,
                    title: title.trim().to_owned(),
                    error_count: 0,
                });
            }

            let (error, warning) = classify(line.as_bytes());
            if error {
                index.error_lines.push(idx);
                for &group in &open_groups {
                    index.groups[group].error_count += 1;
                }
            }
            if warning {
                index.warning_lines.push(idx);
            }
            if line.starts_with("##[endgroup]")
                && let Some(group) = open_groups.pop()
            {
                index.groups[group].end_line = idx;
            }
            start = end + 1;
        }
        let last_line = index.line_count() - 1;
        for group in open_groups {
            index.groups[group].end_line = last_line;
        }
        index
    }

    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.line_starts.is_empty()
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    pub fn raw_bytes_len(&self) -> usize {
        self.raw.len()
    }

    /// Estimates the heap bytes allocated for the log and its indexes.
    pub fn estimated_bytes(&self) -> usize {
        self.raw.capacity()
            + self.line_starts.capacity() * size_of::<usize>()
            + self.error_lines.capacity() * size_of::<usize>()
            + self.warning_lines.capacity() * size_of::<usize>()
            + self.groups.capacity() * size_of::<LogGroup>()
            + self
                .groups
                .iter()
                .map(|group| group.title.capacity())
                .sum::<usize>()
    }

    pub fn raw_line(&self, idx: usize) -> Option<&str> {
        let start = *self.line_starts.get(idx)?;
        let end = self
            .line_starts
            .get(idx + 1)
            .map_or(self.raw.len(), |next| next - 1);
        Some(line_content(&self.raw[start..end]))
    }

    /// Returns a borrowed line with its ANSI sequences intact.
    /// A timestamp is removable here when it starts at the first raw byte.
    pub fn raw_line_with_ansi(&self, idx: usize, include_timestamp: bool) -> Option<&str> {
        let line = self.raw_line(idx)?;
        Some(if include_timestamp {
            line
        } else {
            strip_timestamp(line)
        })
    }

    pub fn display_line(&self, idx: usize) -> Option<String> {
        self.clean_line(idx).map(Cow::into_owned)
    }

    /// Returns display text, borrowing from the log when no ANSI escapes need removal.
    pub fn clean_line(&self, idx: usize) -> Option<Cow<'_, str>> {
        self.clean_line_with_timestamp(idx, false)
    }

    /// Returns display text with ANSI escapes removed and the timestamp optionally retained.
    pub fn clean_line_with_timestamp(
        &self,
        idx: usize,
        include_timestamp: bool,
    ) -> Option<Cow<'_, str>> {
        self.raw_line(idx)
            .map(|line| clean(line, include_timestamp))
    }

    /// Returns up to `height` rows starting at `scroll`.
    pub fn visible_slice(&self, scroll: usize, height: usize) -> Range<usize> {
        let start = scroll.min(self.line_count());
        start..start.saturating_add(height).min(self.line_count())
    }

    pub fn groups(&self) -> &[LogGroup] {
        &self.groups
    }

    pub fn group_containing(&self, line: usize) -> Option<&LogGroup> {
        let next = self
            .groups
            .partition_point(|group| group.start_line <= line);
        self.groups[..next]
            .iter()
            .rev()
            .find(|group| line <= group.end_line)
    }

    pub fn group_at_start(&self, line: usize) -> Option<&LogGroup> {
        let position = self
            .groups
            .binary_search_by_key(&line, |group| group.start_line)
            .ok()?;
        self.groups.get(position)
    }

    /// Finds the first group start strictly after `current`, wrapping to the first group.
    pub fn next_group_after(&self, current: usize) -> Option<usize> {
        let next = self
            .groups
            .partition_point(|group| group.start_line <= current);
        self.groups
            .get(next)
            .or_else(|| self.groups.first())
            .map(|group| group.start_line)
    }

    /// Finds the last group start strictly before `current`, wrapping to the last group.
    pub fn prev_group_before(&self, current: usize) -> Option<usize> {
        let next = self
            .groups
            .partition_point(|group| group.start_line < current);
        next.checked_sub(1)
            .and_then(|prev| self.groups.get(prev))
            .or_else(|| self.groups.last())
            .map(|group| group.start_line)
    }

    /// Returns original line indices, keeping folded headers. An empty fold set skips allocation.
    pub fn visible_lines_with_folds(&self, folded_starts: &HashSet<usize>) -> Vec<usize> {
        let mut lines = Vec::new();
        if folded_starts.is_empty() {
            return lines;
        }

        let mut next = 0;
        for group in &self.groups {
            if group.start_line >= next && folded_starts.contains(&group.start_line) {
                lines.extend(next..=group.start_line);
                next = group.end_line + 1;
            }
        }
        lines.extend(next..self.line_count());
        lines
    }

    pub fn first_error(&self) -> Option<usize> {
        self.error_lines.first().copied()
    }

    pub fn error_lines(&self) -> &[usize] {
        &self.error_lines
    }

    /// Builds a summary from an indexed error and up to five following log lines.
    pub fn failure_summary(&self, error_line: usize) -> Option<FailureSummary> {
        const ERROR_MARKER: &str = "##[error]";
        let line = self.clean_line(error_line)?;
        if !self.is_error_line(error_line) {
            return None;
        }

        let mut headline = line.trim();
        if strip_prefix_ignore_ascii_case(headline.as_bytes(), ERROR_MARKER.as_bytes()).is_some() {
            headline = headline[ERROR_MARKER.len()..].trim_start();
        }
        let mut code = None;
        if let Some((kind, message)) = headline.split_once(':') {
            if kind.eq_ignore_ascii_case("error") {
                headline = message.trim();
            } else if let Some((kind, rust_code)) =
                kind.strip_suffix(']').and_then(|kind| kind.split_once('['))
                && kind.eq_ignore_ascii_case("error")
                && matches!(
                    rust_code.as_bytes(),
                    [b'E' | b'e', digits @ ..] if digits.len() == 4 && digits.iter().all(u8::is_ascii_digit)
                )
            {
                code = Some(rust_code.to_owned());
                headline = message.trim();
            }
        }
        if headline.is_empty() {
            return None;
        }

        let mut location = None;
        let mut source_line = None;
        let mut caret_line = None;
        let mut first_context = None;
        let end = error_line.saturating_add(6).min(self.line_count());
        for idx in error_line + 1..end {
            if self.is_error_line(idx) {
                break;
            }
            let line = self.clean_line(idx)?;
            if line.starts_with("##[group]") || line.starts_with("##[endgroup]") {
                break;
            }
            if location.is_none()
                && let Some((_, path)) = line.split_once("--> ")
                && !path.trim().is_empty()
            {
                location = Some(path.trim().to_owned());
            }
            if first_context.is_none() && !line.trim().is_empty() {
                first_context = Some(line.clone());
            }
            if line.split_once('|').is_some_and(|(number, _)| {
                let number = number.trim();
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            }) {
                source_line.get_or_insert(line);
            } else if line.contains("^^^") {
                caret_line.get_or_insert(line);
            }
        }
        let source_line = if location.is_some() {
            source_line
        } else {
            first_context
        };

        Some(FailureSummary {
            line: error_line,
            code,
            headline: headline.to_owned(),
            location,
            source_line: source_line.map(Cow::into_owned),
            caret_line: caret_line.map(Cow::into_owned),
        })
    }

    /// Returns sorted, unique line indices within `context` rows of any error.
    pub fn error_context_lines(&self, context: usize) -> Vec<usize> {
        let mut lines = Vec::new();
        let mut next = 0;
        let line_count = self.line_count();
        for &error in self.error_lines() {
            let start = error.saturating_sub(context).max(next);
            let end = error
                .saturating_add(1)
                .saturating_add(context)
                .min(line_count);
            lines.extend(start..end);
            next = end;
        }
        lines
    }

    pub fn warning_lines(&self) -> &[usize] {
        &self.warning_lines
    }

    pub fn is_error_line(&self, idx: usize) -> bool {
        self.error_lines.binary_search(&idx).is_ok()
    }

    pub fn is_warning_line(&self, idx: usize) -> bool {
        self.warning_lines.binary_search(&idx).is_ok()
    }

    /// Finds the first error strictly after `current`, wrapping to the first error.
    pub fn next_error_after(&self, current: usize) -> Option<usize> {
        let next = self.error_lines.partition_point(|&line| line <= current);
        self.error_lines
            .get(next)
            .copied()
            .or_else(|| self.first_error())
    }

    /// Finds the last error strictly before `current`, wrapping to the last error.
    pub fn prev_error_before(&self, current: usize) -> Option<usize> {
        let next = self.error_lines.partition_point(|&line| line < current);
        next.checked_sub(1)
            .and_then(|prev| self.error_lines.get(prev))
            .or_else(|| self.error_lines.last())
            .copied()
    }

    /// Searches display text using ASCII-insensitive matching and Unicode lowercase comparison.
    pub fn search(&self, query: &str) -> Vec<usize> {
        if query.is_empty() {
            return Vec::new();
        }

        let query = query.to_lowercase();
        let ascii_query = query.is_ascii();
        let finder = Finder::new(query.as_bytes());
        let mut scratch = Vec::new();
        let mut matches = Vec::new();

        for idx in 0..self.line_count() {
            let Some(line) = self.clean_line(idx) else {
                continue;
            };
            let found = if ascii_query && line.is_ascii() {
                if line.len() < query.len() {
                    continue;
                }
                scratch.clear();
                scratch.extend_from_slice(line.as_bytes());
                scratch.make_ascii_lowercase();
                finder.find(&scratch).is_some()
            } else {
                line.to_lowercase().contains(&query)
            };
            if found {
                matches.push(idx);
            }
        }
        matches
    }

    /// Finds a matching Actions group header, or the first standalone phrase as a fallback.
    pub fn find_step_line(&self, step_name: &str) -> Option<usize> {
        const GROUP: &str = "##[group]";
        let step_name = step_name.trim().to_lowercase();
        if step_name.is_empty() {
            return None;
        }

        let finder = Finder::new(step_name.as_bytes());
        let mut fallback = None;
        let mut scratch = String::new();
        for idx in 0..self.line_count() {
            let line = self.clean_line(idx)?;
            let group = strip_prefix_ignore_ascii_case(line.as_bytes(), GROUP.as_bytes()).is_some();
            if !group && fallback.is_some() {
                continue;
            }

            let folded;
            let text = if line.is_ascii() {
                scratch.clear();
                scratch.push_str(&line);
                scratch.make_ascii_lowercase();
                &scratch
            } else {
                folded = line.to_lowercase();
                &folded
            };

            if group && finder.find(&text.as_bytes()[GROUP.len()..]).is_some() {
                return Some(idx);
            }
            if fallback.is_none() && contains_step_phrase(text, &finder, step_name.len()) {
                fallback = Some(idx);
            }
        }
        fallback
    }

    /// Limits scrolling to the last full page. A zero-height viewport can reach EOF.
    pub fn clamp_scroll(&self, scroll: usize, viewport_height: usize) -> usize {
        scroll.min(self.line_count().saturating_sub(viewport_height))
    }
}

fn line_content(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn clean(line: &str, include_timestamp: bool) -> Cow<'_, str> {
    let Some(escape) = memchr(0x1b, line.as_bytes()) else {
        return Cow::Borrowed(if include_timestamp {
            line
        } else {
            strip_timestamp(line)
        });
    };

    let mut output = String::with_capacity(line.len());
    output.push_str(&line[..escape]);
    let mut rest = after_escape(&line[escape + 1..]);
    while let Some(escape) = memchr(0x1b, rest.as_bytes()) {
        output.push_str(&rest[..escape]);
        rest = after_escape(&rest[escape + 1..]);
    }
    output.push_str(rest);
    if !include_timestamp {
        let timestamp_len = output.len() - strip_timestamp(&output).len();
        output.drain(..timestamp_len);
    }
    Cow::Owned(output)
}

fn contains_step_phrase(line: &str, finder: &Finder<'_>, phrase_len: usize) -> bool {
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let mut search_start = 0;
    while let Some(offset) = finder.find(&line.as_bytes()[search_start..]) {
        let start = search_start + offset;
        let end = start + phrase_len;
        if !line[..start].ends_with(is_word) && !line[end..].starts_with(is_word) {
            return true;
        }
        // Keep overlapping matches eligible, even when the first match is embedded in a word.
        search_start = start + 1;
    }
    false
}

fn after_escape(rest: &str) -> &str {
    if let Some(csi) = rest.strip_prefix('[') {
        let bytes = csi.as_bytes();
        let end = bytes
            .iter()
            .take_while(|&&byte| (0x20..=0x3f).contains(&byte))
            .count();
        if bytes
            .get(end)
            .is_some_and(|byte| (0x40..=0x7e).contains(byte))
        {
            return &csi[end + 1..];
        }
    } else if let Some(mut osc) = rest.strip_prefix(']') {
        while let Some(end) = memchr2(0x07, 0x1b, osc.as_bytes()) {
            if osc.as_bytes()[end] == 0x07 {
                return &osc[end + 1..];
            }
            let next = &osc[end + 1..];
            if let Some(tail) = next.strip_prefix('\\') {
                return tail;
            }
            osc = next;
        }
        return "";
    }
    rest
}

/// Strips a GitHub Actions timestamp and its first separating space or tab.
fn strip_timestamp(line: &str) -> &str {
    let bytes = line.as_bytes();
    let Some(date_time) = bytes.get(..19) else {
        return line;
    };
    if !date_time
        .iter()
        .zip(b"0000-00-00T00:00:00")
        .all(|(&byte, &format)| {
            if format == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == format
            }
        })
    {
        return line;
    }

    let mut end = date_time.len();
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        let digits = bytes[end..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return line;
        }
        end += digits;
    }
    match bytes.get(end..) {
        Some([b'Z', ..]) => end += 1,
        Some([b'+' | b'-', h1, h2, b':', m1, m2, ..])
            if [h1, h2, m1, m2].into_iter().all(u8::is_ascii_digit) =>
        {
            end += 6;
        }
        _ => return line,
    }
    match bytes.get(end) {
        Some(b' ' | b'\t') => &line[end + 1..],
        None => &line[end..],
        _ => line,
    }
}

fn classify(line: &[u8]) -> (bool, bool) {
    let mut error = false;
    let mut warning = false;

    for offset in memchr3_iter(b'#', b':', b'[', line) {
        let before = &line[..offset];
        let after = &line[offset..];
        match line[offset] {
            b'#' => {
                error |= strip_prefix_ignore_ascii_case(after, b"##[error]").is_some();
                warning |= after.starts_with(b"##[warning]");
            }
            b':' => {
                error |= ends_with_word(before, b"error") || ends_with_word(before, b"panic");
                warning |= before
                    .strip_suffix(b"warning")
                    .is_some_and(|head| !ends_with_word_byte(head));
            }
            b'[' => {
                error |= strip_prefix_ignore_ascii_case(after, b"[error]").is_some()
                    || (strip_prefix_ignore_ascii_case(after, b"[e").is_some()
                        && ends_with_word(before, b"error"));
            }
            _ => unreachable!(),
        }
        if error && warning {
            return (true, true);
        }
    }

    if !error {
        error = line.iter().enumerate().any(|(offset, &byte)| {
            let before = &line[..offset];
            if ends_with_word_byte(before) {
                return false;
            }
            let tail = &line[offset..];
            match byte.to_ascii_lowercase() {
                b'f' => {
                    starts_with_word(tail, b"fatal")
                        || (starts_with_word(tail, b"failed") && !follows_zero_count(before))
                        || strip_prefix_ignore_ascii_case(tail, b"fail").is_some_and(|rest| {
                            matches!(rest.first(), None | Some(b':'))
                                || rest.first().is_some_and(u8::is_ascii_whitespace)
                        })
                }
                b'a' => starts_with_word(tail, b"assertionerror"),
                b't' => starts_with_word(tail, b"traceback (most recent call last)"),
                b'p' => {
                    starts_with_word(tail, b"panicked at")
                        || strip_prefix_ignore_ascii_case(
                            tail,
                            b"process completed with exit code ",
                        )
                        .is_some_and(nonzero_exit_code)
                }
                _ => false,
            }
        });
    }

    if !warning {
        warning = memchr_iter(b'W', line).any(|offset| {
            !ends_with_word_byte(&line[..offset])
                && line[offset..]
                    .strip_prefix(b"WARN")
                    .is_some_and(|tail| !tail.first().copied().is_some_and(is_word_byte))
        });
    }

    (error, warning)
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn ends_with_word_byte(bytes: &[u8]) -> bool {
    bytes.last().copied().is_some_and(is_word_byte)
}

fn ends_with_word(bytes: &[u8], word: &[u8]) -> bool {
    bytes.len().checked_sub(word.len()).is_some_and(|start| {
        !ends_with_word_byte(&bytes[..start]) && bytes[start..].eq_ignore_ascii_case(word)
    })
}

fn starts_with_word(bytes: &[u8], word: &[u8]) -> bool {
    strip_prefix_ignore_ascii_case(bytes, word)
        .is_some_and(|tail| !tail.first().copied().is_some_and(is_word_byte))
}

fn strip_prefix_ignore_ascii_case<'a>(bytes: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    let (head, tail) = bytes.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn follows_zero_count(before: &[u8]) -> bool {
    let before = before.trim_ascii_end();
    let zeros = before
        .iter()
        .rev()
        .take_while(|&&byte| byte == b'0')
        .count();
    zeros > 0 && !ends_with_word_byte(&before[..before.len() - zeros])
}

fn nonzero_exit_code(tail: &[u8]) -> bool {
    let tail = tail.trim_ascii_start();
    let digits = match tail.first() {
        Some(b'+' | b'-') => &tail[1..],
        _ => tail,
    };
    let end = digits
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    !digits.get(end).copied().is_some_and(is_word_byte)
        && digits[..end].iter().any(|&digit| digit != b'0')
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    #[test]
    fn indexes_empty_and_mixed_line_endings() {
        for index in [LogIndex::empty(), LogIndex::from_text(String::new())] {
            assert!(index.is_empty());
            assert_eq!(index.line_count(), 0);
            assert_eq!(index.raw_line(0), None);
            assert_eq!(index.clean_line(0), None);
            assert_eq!(index.display_line(0), None);
            assert_eq!(index.visible_slice(8, 10), 0..0);
            assert_eq!(index.clamp_scroll(8, 10), 0);
        }

        for (raw, expected) in [
            ("α", vec!["α"]),
            ("\r\n", vec![""]),
            ("\n\n", vec!["", ""]),
            ("α\r\n\nβ\nγ\r\n", vec!["α", "", "β", "γ"]),
            ("α\nβ", vec!["α", "β"]),
        ] {
            let index = LogIndex::from_text(raw.into());
            assert!(!index.is_empty());
            assert_eq!(index.line_count(), expected.len());
            for (idx, line) in expected.into_iter().enumerate() {
                assert_eq!(index.raw_line(idx), Some(line));
            }
            assert_eq!(index.raw_line(index.line_count()), None);
            assert_eq!(index.raw_line(usize::MAX), None);
        }
    }

    #[test]
    fn clamps_viewport_and_scroll_at_boundaries() {
        let index = LogIndex::from_text("a\nb\nc\nd".into());
        assert_eq!(index.visible_slice(2, 0), 2..2);
        assert_eq!(index.visible_slice(2, 2), 2..4);
        assert_eq!(index.visible_slice(2, usize::MAX), 2..4);
        assert_eq!(index.visible_slice(4, 3), 4..4);
        assert_eq!(index.visible_slice(usize::MAX, usize::MAX), 4..4);
        assert_eq!(index.clamp_scroll(1, 2), 1);
        assert_eq!(index.clamp_scroll(2, 2), 2);
        assert_eq!(index.clamp_scroll(3, 2), 2);
        assert_eq!(index.clamp_scroll(3, 4), 0);
        assert_eq!(index.clamp_scroll(3, 5), 0);
        assert_eq!(index.clamp_scroll(usize::MAX, 0), 4);
    }

    #[test]
    fn strips_timestamps_and_ansi_without_splitting_utf8() {
        let fixtures = [
            ("plain 🦀", "plain 🦀"),
            (
                "2026-12-31T10:11:12.1234567Z   keep indent",
                "  keep indent",
            ),
            ("2026-12-31T10:11:12+01:30\t雪", "雪"),
            ("2026-12-31T10:11:12Z", ""),
            (
                "2026-12-31T10:11:12. Z no timestamp",
                "2026-12-31T10:11:12. Z no timestamp",
            ),
            ("2026-12-31T10:11:12Z雪", "2026-12-31T10:11:12Z雪"),
            ("\x1b[2K\x1b[32m2026-12-31T10:11:12Z Ω\x1b[0m", "Ω"),
            (
                "\x1b]0;title\x07before\x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\ after",
                "beforelink after",
            ),
            ("Ω\x1b[3雪\x1b", "Ω[3雪"),
            ("prefix\x1b]unterminated雪", "prefix"),
        ];
        for (raw, expected) in fixtures {
            let index = LogIndex::from_text(raw.into());
            assert_eq!(index.raw_line(0), Some(raw));
            let clean = index.clean_line(0).unwrap();
            assert_eq!(clean, expected);
            assert_eq!(matches!(clean, Cow::Owned(_)), raw.contains('\x1b'));
            assert_eq!(index.display_line(0).as_deref(), Some(expected));
        }
    }

    #[test]
    fn reads_raw_lines_with_ansi_and_optional_timestamps() {
        let index = LogIndex::from_text(
            concat!(
                "2026-12-31T10:11:12.123Z \x1b[31merror: 雪\x1b[0m\r\n",
                "2026-12-31T10:11:12+01:30\t\x1b[32mok\x1b[0m\n",
                "\x1b[2K\x1b[31merror: bare\x1b[0m\n",
                "2026-12-31T10:11:12Z\n",
                "\n",
            )
            .into(),
        );

        assert_eq!(
            index.raw_line_with_ansi(0, true),
            Some("2026-12-31T10:11:12.123Z \x1b[31merror: 雪\x1b[0m")
        );
        assert_eq!(
            index.raw_line_with_ansi(0, false),
            Some("\x1b[31merror: 雪\x1b[0m")
        );
        assert_eq!(
            index.raw_line_with_ansi(1, false),
            Some("\x1b[32mok\x1b[0m")
        );
        for include_timestamp in [false, true] {
            assert_eq!(
                index.raw_line_with_ansi(2, include_timestamp),
                index.raw_line(2)
            );
            assert_eq!(index.raw_line_with_ansi(4, include_timestamp), Some(""));
            assert_eq!(index.raw_line_with_ansi(5, include_timestamp), None);
        }
        assert_eq!(index.raw_line_with_ansi(3, false), Some(""));
    }

    #[test]
    fn cleans_lines_with_optional_timestamps_and_borrows_plain_text() {
        let index = LogIndex::from_text(
            concat!(
                "2026-12-31T10:11:12Z plain\r\n",
                "\x1b[2K\x1b[32m2026-12-31T10:11:12Z Ω\x1b[0m\n",
                "\n",
            )
            .into(),
        );

        assert!(matches!(
            index.clean_line_with_timestamp(0, true),
            Some(Cow::Borrowed("2026-12-31T10:11:12Z plain"))
        ));
        assert!(matches!(
            index.clean_line_with_timestamp(0, false),
            Some(Cow::Borrowed("plain"))
        ));
        assert_eq!(
            index.clean_line_with_timestamp(1, true).as_deref(),
            Some("2026-12-31T10:11:12Z Ω")
        );
        assert_eq!(
            index.clean_line_with_timestamp(1, false).as_deref(),
            Some("Ω")
        );
        for idx in 0..=index.line_count() {
            assert_eq!(
                index.clean_line(idx),
                index.clean_line_with_timestamp(idx, false)
            );
        }
        assert_eq!(
            index.clean_line_with_timestamp(2, true).as_deref(),
            Some("")
        );
        assert_eq!(index.clean_line_with_timestamp(3, true), None);
    }

    #[test]
    fn detects_error_and_warning_signatures() {
        let errors = [
            "2026-12-31T10:11:12Z ##[error]step failed",
            "##[ERROR]build did not complete",
            "\x1b[31merr\x1b[0mor: compilation failed",
            "Error: boom",
            "[ERROR] timeout",
            "ERROR: bad",
            "error[E0123]: mismatched types",
            "ErRoR[e0123]: mismatched types",
            "test example ... FAILED",
            "test example ... failed",
            "FAIL module/package",
            "--- FAIL: TestFoo",
            "fail: TestFoo",
            "FAIL",
            "assertionerror expected true",
            "Traceback (most recent call last):",
            "traceback (most recent call last):",
            "PANIC: runtime error",
            "thread 'main' Panicked at src/main.rs:1",
            "[fatal] server stopped",
            "Process completed with exit code 1.",
            "process completed with exit code -9.",
            "Process completed with exit code +18446744073709551616.",
            "##[error] error: reason",
            "10 failed; 0 ignored",
            "0 passed; 1 failed",
            "FAILED; 0 failed in a different suite",
        ];
        let warnings = [
            "##[warning]step warning",
            "warning: deprecated",
            "[WARN] slow",
            "WARN ##[warning] warning: repeated",
        ];
        let ordinary = [
            "Process completed with exit code 0",
            "Process completed with exit code 0.",
            "Process completed with exit code -000.",
            "Process completed with exit code n/a",
            "Process completed with exit code 1xx",
            "terror: failures",
            "0 failed",
            "test result: ok. 1 passed; 0 FAILED; 0 ignored",
            "00\tfailed",
            "failover enabled",
            "unfailing retry",
            "failsafe enabled",
            "fail-safe enabled",
            "prefailed FAILED_BUT_CONTINUED WARNING WARNS FATALLY FAILING",
            "Traceback settings",
        ];
        let both = "warning: command returned an error: failed";
        let raw = [&errors[..], &warnings, &ordinary, &[both]]
            .concat()
            .join("\n");
        let index = LogIndex::from_text(raw);
        let last = index.line_count() - 1;
        let expected_errors: Vec<_> = (0..errors.len()).chain([last]).collect();
        let expected_warnings: Vec<_> = (errors.len()..errors.len() + warnings.len())
            .chain([last])
            .collect();
        assert_eq!(index.error_lines(), expected_errors);
        assert_eq!(index.warning_lines(), expected_warnings);
        for idx in 0..=index.line_count() {
            assert_eq!(index.is_error_line(idx), expected_errors.contains(&idx));
            assert_eq!(index.is_warning_line(idx), expected_warnings.contains(&idx));
        }
    }

    #[test]
    fn navigates_strictly_and_wraps() {
        let index = LogIndex::from_text("begin\nerror: first\nwork\nFAILED".into());
        assert_eq!(index.first_error(), Some(1));
        assert_eq!(index.next_error_after(0), Some(1));
        assert_eq!(index.next_error_after(1), Some(3));
        assert_eq!(index.next_error_after(3), Some(1));
        assert_eq!(index.next_error_after(usize::MAX), Some(1));
        assert_eq!(index.prev_error_before(3), Some(1));
        assert_eq!(index.prev_error_before(2), Some(1));
        assert_eq!(index.prev_error_before(1), Some(3));
        assert_eq!(index.prev_error_before(0), Some(3));

        let single = LogIndex::from_text("FAILED".into());
        assert_eq!(single.next_error_after(0), Some(0));
        assert_eq!(single.prev_error_before(0), Some(0));

        let no_errors = LogIndex::from_text("okay".into());
        assert_eq!(no_errors.first_error(), None);
        assert_eq!(no_errors.next_error_after(0), None);
        assert_eq!(no_errors.prev_error_before(0), None);
    }

    #[test]
    fn collects_error_context_with_clamped_and_overlapping_ranges() {
        for raw in ["", "\n", "okay\nwarning: slow"] {
            let index = LogIndex::from_text(raw.into());
            assert!(index.error_context_lines(2).is_empty());
        }

        let start = LogIndex::from_text("error: first\na\nb".into());
        let end = LogIndex::from_text("a\nb\nerror: last".into());
        assert_eq!(start.error_context_lines(1), [0, 1]);
        assert_eq!(end.error_context_lines(1), [1, 2]);
        assert_eq!(end.error_context_lines(usize::MAX), [0, 1, 2]);
        assert_eq!(
            LogIndex::from_text("FAILED".into()).error_context_lines(1),
            [0]
        );

        let index = LogIndex::from_text("a\nFAILED\nb\nFAILED\nc\nd\ne\nFAILED\nf\ng".into());
        assert_eq!(index.error_context_lines(0), [1, 3, 7]);
        assert_eq!(index.error_context_lines(1), [0, 1, 2, 3, 4, 6, 7, 8]);
        assert_eq!(index.error_context_lines(2), (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn indexes_cleaned_group_markers_and_counts_errors_by_group() {
        let index = LogIndex::from_text(
            concat!(
                "##[endgroup]\n",
                "2026-12-31T10:11:12Z \x1b[32m##[group]  Prepare 🦀 \x1b[0m\r\n",
                "warning: slow\n",
                "##[error]setup failed\n",
                "##[endgroup]\n",
                "error: outside groups\n",
                "##[group]\n",
                "##[group]Compile\n",
                "error[E0308]: mismatched types\n",
                "test cleanup ... FAILED\n",
            )
            .into(),
        );
        assert_eq!(
            index.groups(),
            [
                LogGroup {
                    start_line: 1,
                    end_line: 4,
                    title: "Prepare 🦀".into(),
                    error_count: 1,
                },
                LogGroup {
                    start_line: 6,
                    end_line: 9,
                    title: String::new(),
                    error_count: 2,
                },
                LogGroup {
                    start_line: 7,
                    end_line: 9,
                    title: "Compile".into(),
                    error_count: 2,
                },
            ]
        );
        assert_eq!(index.error_lines(), [3, 5, 8, 9]);
        for group in index.groups() {
            assert_eq!(index.group_containing(group.start_line), Some(group));
            assert_eq!(index.group_at_start(group.start_line), Some(group));
        }
        assert_eq!(index.group_containing(9), index.group_at_start(7));
        for line in [0, 5, 10, usize::MAX] {
            assert_eq!(index.group_containing(line), None);
            assert_eq!(index.group_at_start(line), None);
        }
        assert_eq!(index.group_at_start(4), None);
        assert_eq!(index.group_at_start(8), None);
    }

    #[test]
    fn nested_groups_keep_ancestor_counts_and_hide_descendants_when_folded() {
        let index = LogIndex::from_text(
            concat!(
                "intro\n",
                "##[group]Outer\n",
                "error: outer setup\n",
                "##[group]Inner\n",
                "error: inner\n",
                "##[endgroup]\n",
                "error: outer teardown\n",
                "##[endgroup]\n",
                "error: outside",
            )
            .into(),
        );
        let [outer, inner] = index.groups() else {
            panic!("expected two groups");
        };
        assert_eq!(
            (outer.start_line, outer.end_line, outer.error_count),
            (1, 7, 3)
        );
        assert_eq!(
            (inner.start_line, inner.end_line, inner.error_count),
            (3, 5, 1)
        );
        for line in [1, 2, 6, 7] {
            assert_eq!(index.group_containing(line), Some(outer));
        }
        for line in 3..=5 {
            assert_eq!(index.group_containing(line), Some(inner));
        }
        assert_eq!(index.group_containing(0), None);
        assert_eq!(index.group_containing(8), None);
        for folds in [HashSet::from([1]), HashSet::from([1, 3])] {
            assert_eq!(index.visible_lines_with_folds(&folds), [0, 1, 8]);
        }
        assert_eq!(
            index.visible_lines_with_folds(&HashSet::from([3])),
            [0, 1, 2, 3, 6, 7, 8]
        );
    }

    #[test]
    fn estimates_allocated_capacity_including_group_titles() {
        assert_eq!(LogIndex::empty().estimated_bytes(), 0);
        let mut raw = String::with_capacity(256);
        raw.push_str("##[group]Build 🦀\nerror: build\nwarning: slow\n##[endgroup]");
        let mut index = LogIndex::from_text(raw);
        let estimated = index.estimated_bytes();
        let group = &mut index.groups[0];
        let title_capacity = group.title.capacity();
        assert!(title_capacity > 0);
        group.title.reserve(256);
        let added_capacity = group.title.capacity() - title_capacity;
        assert!(added_capacity > 0);
        assert_eq!(index.estimated_bytes(), estimated + added_capacity);
    }

    #[test]
    fn navigates_group_starts_strictly_and_wraps() {
        let index = LogIndex::from_text("intro\n##[group]One\n##[endgroup]\n##[group]Two".into());
        assert_eq!(index.next_group_after(0), Some(1));
        assert_eq!(index.next_group_after(1), Some(3));
        assert_eq!(index.next_group_after(2), Some(3));
        assert_eq!(index.next_group_after(3), Some(1));
        assert_eq!(index.next_group_after(usize::MAX), Some(1));
        assert_eq!(index.prev_group_before(0), Some(3));
        assert_eq!(index.prev_group_before(1), Some(3));
        assert_eq!(index.prev_group_before(2), Some(1));
        assert_eq!(index.prev_group_before(3), Some(1));
        assert_eq!(index.prev_group_before(usize::MAX), Some(3));

        let single = LogIndex::from_text("##[group]One".into());
        assert_eq!(single.next_group_after(0), Some(0));
        assert_eq!(single.prev_group_before(0), Some(0));

        let empty = LogIndex::empty();
        assert!(empty.groups().is_empty());
        assert_eq!(empty.group_containing(0), None);
        assert_eq!(empty.group_at_start(0), None);
        assert_eq!(empty.next_group_after(0), None);
        assert_eq!(empty.prev_group_before(0), None);
    }

    #[test]
    fn keeps_headers_and_original_line_numbers_when_folding() {
        let index = LogIndex::from_text(
            "intro\n##[group]One\nbody\n##[endgroup]\n##[group]Empty\n##[endgroup]\n##[group]Two\nbody\n##[endgroup]\ncleanup"
                .into(),
        );
        assert!(index.visible_lines_with_folds(&HashSet::new()).is_empty());
        assert_eq!(
            index.visible_lines_with_folds(&HashSet::from([1, 4, 6])),
            [0, 1, 4, 6, 9]
        );
        assert_eq!(
            index.visible_lines_with_folds(&HashSet::from([6])),
            [0, 1, 2, 3, 4, 5, 6, 9]
        );
        assert_eq!(
            index.visible_lines_with_folds(&HashSet::from([2, usize::MAX])),
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
        );
        assert_eq!(
            LogIndex::from_text("##[group]EOF\nbody".into())
                .visible_lines_with_folds(&HashSet::from([0])),
            [0]
        );
        assert!(
            LogIndex::empty()
                .visible_lines_with_folds(&HashSet::from([0]))
                .is_empty()
        );
    }

    #[test]
    fn stops_failure_context_at_the_next_error_or_group_marker() {
        for boundary in [
            "##[error]error[E0308]: second diagnostic",
            "2026-12-31T10:11:12Z \x1b[32m##[endgroup]\x1b[0m",
            "##[group]Another step",
        ] {
            let index = LogIndex::from_text(format!(
                "##[group]Compile\nerror: first diagnostic\n{boundary}\n  --> src/other.rs:7:2\n7 | other();\n  | ^^^"
            ));
            let first = index.failure_summary(1).unwrap();
            assert_eq!(first.headline, "first diagnostic");
            assert_eq!(first.location, None);
            assert_eq!(first.source_line, None);
            assert_eq!(first.caret_line, None);
            if index.is_error_line(2) {
                let second = index.failure_summary(2).unwrap();
                assert_eq!(second.location.as_deref(), Some("src/other.rs:7:2"));
                assert_eq!(second.source_line.as_deref(), Some("7 | other();"));
                assert_eq!(second.caret_line.as_deref(), Some("  | ^^^"));
            }
        }
    }

    #[test]
    fn summarizes_rust_diagnostics_from_cleaned_log_lines() {
        let index = LogIndex::from_text(
            concat!(
                "2026-12-31T10:11:12Z ##[error] \x1b[31merror[E0308]\x1b[0m: mismatched types\r\n",
                "  --> tests/fixtures/compile_fail/wrong_offset.rs:28:23  \n",
                "   |\n",
                "28 |     viewer.jump_to(offset);\n",
                "29 |     let input = \"^^^\";\n",
                "   |                    ^^^^^^ expected `usize`\n",
            )
            .into(),
        );
        assert_eq!(
            index.failure_summary(0),
            Some(FailureSummary {
                line: 0,
                code: Some("E0308".into()),
                headline: "mismatched types".into(),
                location: Some("tests/fixtures/compile_fail/wrong_offset.rs:28:23".into()),
                source_line: Some("28 |     viewer.jump_to(offset);".into()),
                caret_line: Some("   |                    ^^^^^^ expected `usize`".into()),
            })
        );
    }

    #[test]
    fn summarizes_generic_failures_with_real_context_within_five_lines() {
        let index = LogIndex::from_text(
            "##[error]  Process completed with exit code 1.\n\n \t\n  see runner output\n30 | later log text\n\n  --> outside the context window"
                .into(),
        );
        assert_eq!(
            index.failure_summary(0),
            Some(FailureSummary {
                line: 0,
                code: None,
                headline: "Process completed with exit code 1.".into(),
                location: None,
                source_line: Some("  see runner output".into()),
                caret_line: None,
            })
        );
        assert_eq!(index.failure_summary(3), None);
        assert_eq!(index.failure_summary(index.line_count()), None);
        assert_eq!(index.failure_summary(usize::MAX), None);

        let index = LogIndex::from_text("##[error] \nerror: \nerror: aborting".into());
        assert_eq!(index.failure_summary(0), None);
        assert_eq!(index.failure_summary(1), None);
        assert_eq!(
            index.failure_summary(2),
            Some(FailureSummary {
                line: 2,
                code: None,
                headline: "aborting".into(),
                location: None,
                source_line: None,
                caret_line: None,
            })
        );
    }

    #[test]
    fn indexes_groups_and_compiler_failure_in_demo_log() {
        let index = LogIndex::from_text(crate::demo::generate_96k_log());
        let groups: Vec<_> = index
            .groups()
            .iter()
            .map(|group| {
                (
                    group.start_line,
                    group.end_line,
                    group.title.as_str(),
                    group.error_count,
                )
            })
            .collect();
        assert_eq!(
            groups,
            [
                (1, 3, "Runner Image", 0),
                (4, 119, "Run actions/checkout@v4", 0),
                (
                    120,
                    95_997,
                    "Run cargo test --workspace --all-features --no-fail-fast",
                    3,
                ),
            ]
        );
        assert_eq!(index.group_containing(64_209), index.group_at_start(120));
        assert_eq!(
            index.failure_summary(64_209),
            Some(FailureSummary {
                line: 64_209,
                code: Some("E0308".into()),
                headline: "mismatched types".into(),
                location: Some("tests/fixtures/compile_fail/wrong_offset.rs:28:23".into()),
                source_line: Some("28 |     viewer.jump_to(offset);".into()),
                caret_line: Some(
                    "   |            ------- ^^^^^^ expected `usize`, found `Option<usize>`".into()
                ),
            })
        );
    }

    #[test]
    fn searches_display_text_case_insensitively() {
        let index = LogIndex::from_text(
            "2026-12-31T10:11:12Z compiling CrAtE\ncr\x1b[32mATE\x1b[0m\nÉchec crate\ncrcrATE\ncrat".into(),
        );
        assert_eq!(index.search("cRaTe"), [0, 1, 2, 3]);
        assert_eq!(index.search("éCHEC"), [2]);
        assert!(index.search("DATE").is_empty());
        assert!(index.search("2026-12-31").is_empty());
        assert!(index.search("32m").is_empty());
        assert!(index.search("").is_empty());
        assert!(LogIndex::empty().search("crate").is_empty());
    }

    #[test]
    fn finds_the_first_matching_actions_group_before_fallbacks() {
        let index = LogIndex::from_text(
            concat!(
                "run unit tests\n",
                "##[group]Compile workspace\n",
                "2026-12-31T10:11:12Z \x1b[32m##[GROUP]Run Unit Tests\x1b[0m\n",
                "##[group]Run unit tests again\n",
            )
            .into(),
        );

        assert_eq!(index.find_step_line(" uNiT tEsTs "), Some(2));
        assert_eq!(index.find_step_line("compile WORK"), Some(1));
        assert_eq!(index.find_step_line(""), None);
        assert_eq!(index.find_step_line(" \t\n"), None);
        assert_eq!(index.find_step_line("publish"), None);
        assert_eq!(LogIndex::empty().find_step_line("publish"), None);
    }

    #[test]
    fn falls_back_to_a_standalone_phrase_in_cleaned_text() {
        let index = LogIndex::from_text(
            concat!(
                "preunit tests\n",
                "unit tests_extra\n",
                "compiledéchec\n",
                "2026-12-31T10:11:12Z Running \x1b[32munit tests\x1b[0m…\n",
                "##[group]Compile workspace\n",
                "[ÉCHEC]\n",
                "unit tests\n",
                "xfoo foo foo\n",
            )
            .into(),
        );

        assert_eq!(index.find_step_line("UNIT TESTS"), Some(3));
        assert_eq!(index.find_step_line("échec"), Some(5));
        assert_eq!(index.find_step_line("foo foo"), Some(7));
    }

    #[test]
    fn searches_repeated_prefixes_without_quadratic_work() {
        use std::process::Command;
        use std::thread;
        use std::time::{Duration, Instant};

        // Run the large fixture in a subprocess so a quadratic regression cannot stall CI.
        const WORKER: &str = "ACTIONS_TUI_REPEATED_PREFIX_TEST";
        if std::env::var_os(WORKER).is_none() {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "log_index::tests::searches_repeated_prefixes_without_quadratic_work",
                ])
                .env(WORKER, "1")
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "repeated-prefix search failed: {status}");
                    return;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    child.wait().unwrap();
                    panic!("repeated-prefix search exceeded five seconds");
                }
                thread::sleep(Duration::from_millis(10));
            }
        }

        let prefix = "A".repeat(32_768);
        let query = format!("{prefix}B");
        let index = LogIndex::from_text(format!("{}\n{prefix}b\n\n{prefix}", prefix.repeat(8)));
        assert_eq!(index.search(&query), [1]);
    }

    #[test]
    fn pages_through_96_000_lines() {
        const LINES: usize = 96_000;
        const FIRST_ERROR: usize = 47_830;
        const HEIGHT: usize = 80;
        let mut raw = String::new();
        for idx in 0..LINES {
            if idx == FIRST_ERROR {
                writeln!(raw, "2026-12-31T10:11:12Z \x1b[31merror: 🦀 fixture\x1b[0m").unwrap();
            } else {
                writeln!(raw, "2026-12-31T10:11:12Z running test {idx}").unwrap();
            }
        }

        let index = LogIndex::from_text(raw);
        assert_eq!(index.line_count(), LINES);
        assert_eq!(index.first_error(), Some(FIRST_ERROR));
        assert_eq!(
            index.clean_line(FIRST_ERROR).as_deref(),
            Some("error: 🦀 fixture")
        );

        let mut rows = 0;
        let mut longest_page = std::time::Duration::ZERO;
        for start in (0..LINES).step_by(HEIGHT).rev() {
            let started = std::time::Instant::now();
            for idx in index.visible_slice(start, HEIGHT) {
                let line = index.clean_line(idx).unwrap();
                if idx != FIRST_ERROR {
                    assert!(matches!(line, Cow::Borrowed(_)));
                    assert!(line.starts_with("running test "));
                }
                rows += 1;
            }
            longest_page = longest_page.max(started.elapsed());
        }
        assert_eq!(rows, LINES);
        eprintln!("Longest {HEIGHT}-line page in a {LINES}-line log: {longest_page:?}");
    }
}
