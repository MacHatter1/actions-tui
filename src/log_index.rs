use std::borrow::Cow;
use std::ops::Range;

use memchr::{memchr, memchr_iter, memchr2, memchr2_iter, memchr3_iter};

/// An immutable index into one contiguous UTF-8 log.
#[derive(Debug, Default, Clone)]
pub struct LogIndex {
    raw: String,
    line_starts: Vec<usize>,
    error_lines: Vec<usize>,
    warning_lines: Vec<usize>,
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
        for end in memchr_iter(b'\n', index.raw.as_bytes()).chain(std::iter::once(index.raw.len()))
        {
            if start == index.raw.len() {
                break;
            }

            let idx = index.line_starts.len();
            index.line_starts.push(start);
            let line = clean(line_content(&index.raw[start..end]));
            let (error, warning) = classify(line.as_bytes());
            if error {
                index.error_lines.push(idx);
            }
            if warning {
                index.warning_lines.push(idx);
            }
            start = end + 1;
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

    pub fn raw_line(&self, idx: usize) -> Option<&str> {
        let start = *self.line_starts.get(idx)?;
        let end = self
            .line_starts
            .get(idx + 1)
            .map_or(self.raw.len(), |next| next - 1);
        Some(line_content(&self.raw[start..end]))
    }

    pub fn display_line(&self, idx: usize) -> Option<String> {
        self.clean_line(idx).map(Cow::into_owned)
    }

    /// Returns display text, borrowing from the log when no ANSI escapes need removal.
    pub fn clean_line(&self, idx: usize) -> Option<Cow<'_, str>> {
        self.raw_line(idx).map(clean)
    }

    /// Returns up to `height` rows starting at `scroll`.
    pub fn visible_slice(&self, scroll: usize, height: usize) -> Range<usize> {
        let start = scroll.min(self.line_count());
        start..start.saturating_add(height).min(self.line_count())
    }

    pub fn first_error(&self) -> Option<usize> {
        self.error_lines.first().copied()
    }

    pub fn error_lines(&self) -> &[usize] {
        &self.error_lines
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
        let needle = query.as_bytes();
        let first = needle[0];
        let upper = first.to_ascii_uppercase();
        let mut matches = Vec::new();

        for idx in 0..self.line_count() {
            let Some(line) = self.clean_line(idx) else {
                continue;
            };
            let found = if ascii_query && line.is_ascii() {
                let mut bytes = line.as_bytes();
                let mut found = false;
                while let Some(last_start) = bytes.len().checked_sub(needle.len()) {
                    let Some(offset) = memchr2(first, upper, &bytes[..=last_start]) else {
                        break;
                    };
                    if bytes[offset..offset + needle.len()].eq_ignore_ascii_case(needle) {
                        found = true;
                        break;
                    }
                    bytes = &bytes[offset + 1..];
                }
                found
            } else {
                line.to_lowercase().contains(&query)
            };
            if found {
                matches.push(idx);
            }
        }
        matches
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

fn clean(line: &str) -> Cow<'_, str> {
    let Some(escape) = memchr(0x1b, line.as_bytes()) else {
        return Cow::Borrowed(strip_timestamp(line));
    };

    let mut output = String::with_capacity(line.len());
    output.push_str(&line[..escape]);
    let mut rest = after_escape(&line[escape + 1..]);
    while let Some(escape) = memchr(0x1b, rest.as_bytes()) {
        output.push_str(&rest[..escape]);
        rest = after_escape(&rest[escape + 1..]);
    }
    output.push_str(rest);
    let timestamp_len = output.len() - strip_timestamp(&output).len();
    output.drain(..timestamp_len);
    Cow::Owned(output)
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
                error |= after.starts_with(b"##[error]");
                warning |= after.starts_with(b"##[warning]");
            }
            b':' => {
                error |= ends_with_word(before, b"error") || ends_with_word(before, b"panic");
                warning |= ends_with_word(before, b"warning");
            }
            b'[' => {
                error |= after.starts_with(b"[E") && ends_with_word(before, b"error");
            }
            _ => unreachable!(),
        }
        if error && warning {
            return (true, true);
        }
    }

    if !error {
        error = memchr3_iter(b'F', b'A', b'T', line).any(|offset| {
            let tail = &line[offset..];
            !ends_with_word_byte(&line[..offset])
                && (starts_with_word(tail, b"FAILED")
                    || starts_with_word(tail, b"FAIL")
                    || starts_with_word(tail, b"FATAL")
                    || starts_with_word(tail, b"AssertionError")
                    || tail.starts_with(b"Traceback (most recent call last)"))
        }) || memchr2_iter(b'p', b'P', line).any(|offset| {
            let tail = &line[offset..];
            !ends_with_word_byte(&line[..offset])
                && (starts_with_word(tail, b"panicked at")
                    || tail
                        .strip_prefix(b"Process completed with exit code ")
                        .is_some_and(nonzero_exit_code))
        });
    }

    if !warning {
        warning = memchr_iter(b'W', line).any(|offset| {
            !ends_with_word_byte(&line[..offset]) && starts_with_word(&line[offset..], b"WARN")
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
    bytes
        .strip_suffix(word)
        .is_some_and(|head| !ends_with_word_byte(head))
}

fn starts_with_word(bytes: &[u8], word: &[u8]) -> bool {
    bytes
        .strip_prefix(word)
        .is_some_and(|tail| !tail.first().copied().is_some_and(is_word_byte))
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
    fn detects_error_and_warning_signatures() {
        let errors = [
            "2026-12-31T10:11:12Z ##[error]step failed",
            "\x1b[31merr\x1b[0mor: compilation failed",
            "error[E0123]: mismatched types",
            "test example ... FAILED",
            "FAIL module/package",
            "FAIL",
            "AssertionError: expected true",
            "Traceback (most recent call last):",
            "panic: runtime error",
            "thread 'main' panicked at src/main.rs:1",
            "[FATAL] server stopped",
            "Process completed with exit code 1.",
            "Process completed with exit code -9.",
            "Process completed with exit code +18446744073709551616.",
            "##[error] error: reason",
        ];
        let warnings = [
            "##[warning]step warning",
            "warning: deprecated",
            "[WARN] slow",
            "WARN ##[warning] warning: repeated",
        ];
        let ordinary = [
            "Process completed with exit code 0.",
            "Process completed with exit code -000.",
            "Process completed with exit code n/a",
            "Process completed with exit code 1xx",
            "terror: failures",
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
