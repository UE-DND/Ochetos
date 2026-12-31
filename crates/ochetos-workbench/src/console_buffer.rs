use crate::ansi::{AnsiStyle, AnsiStyleRun};
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

const CONSOLE_CAPACITY: usize = 512_000;
const MAX_ROWS: usize = 4000;
const EVICT_TO_ROWS: usize = 2500;
const MAX_LINE_BYTES: usize = 8192;
const TRANSCRIPT_TRIM_BYTES: usize = 160_000;
const GAP_MARKER: &str = "…";

fn utf8_tail(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    &text[text.ceil_char_boundary(text.len() - limit)..]
}

/// Coalesced output batch drained from a [`ConsoleInbox`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleBatch {
    pub text: String,
    pub byte_count: usize,
    pub newline_count: usize,
    pub has_gap: bool,
}

#[derive(Default)]
struct InboxPending {
    bytes: VecDeque<u8>,
    byte_count: usize,
    newline_count: usize,
    scheduled: bool,
}

/// Thread-safe producer coalescer bounding pending memory before flushing on the UI thread.
pub struct ConsoleInbox {
    pending: Mutex<InboxPending>,
}

impl Default for ConsoleInbox {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsoleInbox {
    /// Creates an empty inbox.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(InboxPending::default()),
        }
    }

    /// Appends text and returns `true` when the caller needs to schedule a UI drain.
    pub fn append(&self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let count = text.len();
        let newline_count = text.bytes().filter(|&b| b == b'\n').count();
        let tail = utf8_tail(text, CONSOLE_CAPACITY);
        let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        // Discard an old prefix without shifting the entire backlog on each short write.
        let excess = (guard.bytes.len() + count).saturating_sub(CONSOLE_CAPACITY);
        if excess >= guard.bytes.len() {
            guard.bytes.clear();
        } else if excess > 0 {
            guard.bytes.drain(..excess);
            while guard.bytes.front().is_some_and(|b| b & 0xc0 == 0x80) {
                guard.bytes.pop_front();
            }
        }
        guard.bytes.extend(tail.as_bytes());
        guard.byte_count = guard.byte_count.saturating_add(count);
        guard.newline_count = guard.newline_count.saturating_add(newline_count);
        !std::mem::replace(&mut guard.scheduled, true)
    }

    /// Drains all buffered text. A synchronous flush (`scheduled == false`) keeps any scheduled
    /// drain flag intact.
    pub fn drain(&self, scheduled: bool) -> ConsoleBatch {
        let pending = {
            let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            let pending = std::mem::take(&mut *guard);
            guard.scheduled = !scheduled && pending.scheduled;
            pending
        };
        ConsoleBatch {
            has_gap: pending.byte_count > pending.bytes.len(),
            // Only complete UTF-8 chunks enter the queue and eviction skips continuation bytes.
            text: String::from_utf8_lossy_owned(pending.bytes.into()),
            byte_count: pending.byte_count,
            newline_count: pending.newline_count,
        }
    }
}

/// Controls severity classification of normalized console rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleMode {
    Build,
    Serial,
}

/// Semantic kind of one rendered console row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Normal,
    Info,
    Success,
    Warning,
    Error,
    Command,
    Tx,
}

/// One logical row stored in a [`ConsoleBuffer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsoleLine {
    pub id: usize,
    pub timestamp: Option<String>,
    pub text: String,
    pub kind: LineKind,
    pub style_runs: Vec<AnsiStyleRun>,
}

/// Approximate monospace cells, shared by width selection and row layout.
#[must_use]
pub fn display_columns(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.chars()
            .map(|ch| if ch.is_ascii() { 1 } else { 2 })
            .sum()
    }
}

/// Bounded display/transcript ring buffer for build logs and serial streams.
#[derive(Clone, Debug)]
pub struct ConsoleBuffer {
    mode: ConsoleMode,
    next_id: usize,
    continues_line: bool,
    previous_carriage_return: bool,
    history_bytes: usize,
    longest_row: Option<(usize, usize)>,
    evicted_history: bool,
    rows: VecDeque<ConsoleLine>,
    transcript: String,
    // Export retains more than the visible rows. Keep both bounded variants so
    // changing the display option also applies to history and unclipped lines.
    timed_transcript: Option<String>,
}

impl ConsoleBuffer {
    /// Creates an empty console buffer in `mode`.
    #[must_use]
    pub const fn new(mode: ConsoleMode) -> Self {
        Self {
            mode,
            next_id: 1,
            continues_line: false,
            previous_carriage_return: false,
            history_bytes: 0,
            longest_row: None,
            evicted_history: false,
            rows: VecDeque::new(),
            transcript: String::new(),
            timed_transcript: None,
        }
    }

    /// Bounded export transcript without timestamps.
    #[must_use]
    pub fn transcript(&self) -> &str {
        &self.transcript
    }

    /// Bounded export transcript with timestamps on all recorded rows.
    #[must_use]
    pub fn timestamped_transcript(&self) -> &str {
        self.timed_transcript.as_deref().unwrap_or(&self.transcript)
    }

    /// Visible lines, prepending a synthetic ellipsis gap row if older lines were evicted.
    #[must_use]
    pub fn lines(&self) -> Vec<ConsoleLine> {
        if !self.evicted_history {
            return self.rows.iter().cloned().collect();
        }
        let mut result = Vec::with_capacity(self.rows.len() + 1);
        result.push(ConsoleLine {
            id: 0,
            timestamp: None,
            text: GAP_MARKER.to_string(),
            kind: LineKind::Normal,
            style_runs: Vec::new(),
        });
        result.extend(self.rows.iter().cloned());
        result
    }

    /// Number of visible lines (including synthetic gap marker if evicted).
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.rows.len() + usize::from(self.evicted_history)
    }

    /// Candidate row for measuring horizontal scroll bounds. Row IDs are
    /// contiguous, even when the last line is extended by multiple chunks.
    #[must_use]
    pub fn longest_row_index(&self) -> Option<usize> {
        let (id, _) = self.longest_row?;
        Some(id - self.rows.front()?.id + usize::from(self.evicted_history))
    }

    /// Borrows the stored rows (without synthetic gap row) and whether eviction occurred.
    #[must_use]
    pub const fn raw_rows(&self) -> (&VecDeque<ConsoleLine>, bool) {
        (&self.rows, self.evicted_history)
    }

    /// Clears all lines and transcript state.
    pub fn clear(&mut self) {
        self.rows.clear();
        self.transcript.clear();
        self.timed_transcript = None;
        self.history_bytes = 0;
        self.longest_row = None;
        self.evicted_history = false;
        self.continues_line = false;
        self.previous_carriage_return = false;
    }

    /// Seals a partial row before a new stream, without adding a blank row.
    pub fn finish_line(&mut self) {
        if self.continues_line {
            self.record(None, "", "", true);
            self.continues_line = false;
        }
        self.previous_carriage_return = false;
    }

    /// Appends streaming text, preserving partial lines across chunks.
    pub fn append(&mut self, text: &str, timestamp: Option<&str>, has_gap: bool, style: AnsiStyle) {
        if text.is_empty() && !has_gap {
            return;
        }
        if has_gap {
            self.finish_line();
            self.record(None, "", GAP_MARKER, true);
            self.append_part(GAP_MARKER, true, None, AnsiStyle::PLAIN);
        }

        // Both tools and serial devices can end lines with CR, LF or CRLF.
        // Remember CR even across read, timestamp and ANSI style boundaries.
        for fragment in text.split_inclusive(['\r', '\n']) {
            let paired_lf = self.previous_carriage_return && fragment == "\n";
            self.previous_carriage_return = fragment.ends_with('\r');
            if paired_lf {
                continue;
            }
            let part = fragment.trim_end_matches(['\r', '\n']);
            let ends_line = part.len() != fragment.len();
            let stamp = if self.continues_line { None } else { timestamp };
            self.record(stamp, "", part, ends_line);
            self.append_part(part, ends_line, timestamp, style);
        }
    }

    /// Appends a standalone complete entry (such as a local TX echo or connection notice) on its
    /// own line without merging into any preceding unterminated stream fragment.
    pub fn append_entry(&mut self, text: &str, kind: LineKind, timestamp: Option<&str>) {
        self.finish_line();
        let prefix = if kind == LineKind::Tx { "TX  " } else { "" };
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        for part in normalized.trim_suffix('\n').split('\n') {
            self.record(timestamp, prefix, part, true);
            self.commit_row(
                None,
                timestamp.map(str::to_string),
                Self::clamp_row_text(part),
                kind,
                Vec::new(),
                false,
            );
        }
    }

    fn record(&mut self, timestamp: Option<&str>, prefix: &str, text: &str, ends_line: bool) {
        if let Some(stamp) = timestamp {
            let timed = self
                .timed_transcript
                .get_or_insert_with(|| self.transcript.clone());
            timed.push_str(stamp);
            timed.push_str("  ");
        }
        for output in std::iter::once(&mut self.transcript).chain(&mut self.timed_transcript) {
            output.push_str(prefix);
            output.push_str(text);
            if ends_line {
                output.push('\n');
            }
        }
        if self.timestamped_transcript().len() > CONSOLE_CAPACITY {
            self.trim_transcripts(timestamp, prefix);
        }
    }

    fn trim_transcripts(&mut self, timestamp: Option<&str>, prefix: &str) {
        let limit = TRANSCRIPT_TRIM_BYTES - GAP_MARKER.len() - 1;
        let timed = self.timed_transcript.as_deref().unwrap_or(&self.transcript);

        // Both exports must start on the same record, even when timestamps
        // account for most of the bytes. Walk only the suffix we will keep.
        let mut plain_len = 0;
        let mut timed_len = 0;
        for (plain, stamped) in self
            .transcript
            .split_inclusive('\n')
            .rev()
            .zip(timed.split_inclusive('\n').rev())
        {
            if timed_len + stamped.len() > limit {
                break;
            }
            plain_len += plain.len();
            timed_len += stamped.len();
        }
        if timed_len > 0 {
            self.transcript = format!(
                "{GAP_MARKER}\n{}",
                &self.transcript[self.transcript.len() - plain_len..]
            );
            if let Some(timed) = &mut self.timed_transcript {
                *timed = format!("{GAP_MARKER}\n{}", &timed[timed.len() - timed_len..]);
            }
        } else {
            // A single oversized row still needs its original timestamp and TX label.
            let stamp = if self.continues_line {
                self.rows.back().and_then(|line| line.timestamp.as_deref())
            } else {
                timestamp
            };
            let stamp = stamp
                .filter(|s| s.len() + 2 + prefix.len() < limit)
                .map_or_default(|s| format!("{s}  "));
            let tail = utf8_tail(&self.transcript, limit - stamp.len() - prefix.len());
            if let Some(timed) = &mut self.timed_transcript {
                *timed = format!("{GAP_MARKER}\n{stamp}{prefix}{tail}");
            }
            self.transcript = format!("{GAP_MARKER}\n{prefix}{tail}");
        }
    }

    fn append_part(
        &mut self,
        part: &str,
        ends_line: bool,
        timestamp: Option<&str>,
        style: AnsiStyle,
    ) {
        let previous = if self.continues_line {
            self.rows.pop_back()
        } else {
            None
        };
        let (existing_id, row_timestamp, mut text, mut style_runs) = match previous {
            Some(prev) => {
                self.history_bytes -= prev.text.len();
                (Some(prev.id), prev.timestamp, prev.text, prev.style_runs)
            }
            None => (
                None,
                timestamp.map(str::to_string),
                String::new(),
                Vec::new(),
            ),
        };
        let prev_len = text.len();
        let part_len = part.len();
        if part_len > 0 && (!style_runs.is_empty() || !style.is_plain()) {
            if style_runs.is_empty() && prev_len > 0 {
                style_runs.push(AnsiStyleRun {
                    utf8_length: prev_len,
                    style: AnsiStyle::PLAIN,
                });
            }
            if let Some(last) = style_runs.last_mut()
                && last.style == style
            {
                last.utf8_length += part_len;
            } else {
                style_runs.push(AnsiStyleRun {
                    utf8_length: part_len,
                    style,
                });
            }
        }

        let full_len = prev_len + part_len;
        if part_len >= MAX_LINE_BYTES && full_len > MAX_LINE_BYTES {
            // A very large new fragment can replace the entire visible suffix.
            text = format!(
                "{GAP_MARKER}{}",
                utf8_tail(part, MAX_LINE_BYTES - GAP_MARKER.len())
            );
        } else {
            text.push_str(part);
            if full_len > MAX_LINE_BYTES {
                text = Self::clamp_row_text(&text);
            }
        }
        if full_len > MAX_LINE_BYTES && !style_runs.is_empty() {
            let mut removed = full_len - text.len() + GAP_MARKER.len();
            style_runs.retain_mut(|run| {
                let drop = removed.min(run.utf8_length);
                run.utf8_length -= drop;
                removed -= drop;
                run.utf8_length > 0
            });
            if let Some(first) = style_runs.first_mut()
                && first.style.is_plain()
            {
                first.utf8_length += GAP_MARKER.len();
            } else {
                style_runs.insert(
                    0,
                    AnsiStyleRun {
                        utf8_length: GAP_MARKER.len(),
                        style: AnsiStyle::PLAIN,
                    },
                );
            }
        }

        let kind = match self.mode {
            ConsoleMode::Build => Self::classify(&text),
            ConsoleMode::Serial => LineKind::Normal,
        };
        self.commit_row(
            existing_id,
            row_timestamp,
            text,
            kind,
            style_runs,
            !ends_line,
        );
    }

    fn clamp_row_text(text: &str) -> String {
        if text.len() > MAX_LINE_BYTES {
            let tail = utf8_tail(text, MAX_LINE_BYTES - GAP_MARKER.len());
            format!("{GAP_MARKER}{tail}")
        } else {
            text.to_string()
        }
    }

    fn commit_row(
        &mut self,
        existing_id: Option<usize>,
        timestamp: Option<String>,
        text: String,
        kind: LineKind,
        style_runs: Vec<AnsiStyleRun>,
        continues: bool,
    ) {
        let id = existing_id.unwrap_or_else(|| {
            let id = self.next_id;
            self.next_id += 1;
            id
        });
        let width = display_columns(&text);
        match self.longest_row {
            Some((current, old_width)) if current == id && width < old_width => {
                // A clipped UTF-8 continuation can get narrower even while bytes grow.
                self.longest_row = None;
            }
            Some((_, old_width)) if width <= old_width => {}
            _ => self.longest_row = Some((id, width)),
        }
        self.history_bytes += text.len();
        self.rows.push_back(ConsoleLine {
            id,
            timestamp,
            text,
            kind,
            style_runs,
        });
        self.continues_line = continues;
        self.evict_if_needed();
    }

    fn evict_if_needed(&mut self) {
        let byte_limit = CONSOLE_CAPACITY - GAP_MARKER.len();
        if self.rows.len() >= MAX_ROWS || self.history_bytes > byte_limit {
            while self.rows.len() > EVICT_TO_ROWS
                || self.history_bytes > byte_limit - MAX_LINE_BYTES
            {
                let Some(front) = self.rows.pop_front() else {
                    break;
                };
                self.history_bytes -= front.text.len();
            }
            self.evicted_history = true;
        }
        if self
            .longest_row
            .is_none_or(|(id, _)| self.rows.front().is_none_or(|r| r.id > id))
        {
            self.longest_row = self
                .rows
                .iter()
                .map(|r| (r.id, display_columns(&r.text)))
                .max_by_key(|&(_, width)| width);
        }
    }

    fn classify(line: &str) -> LineKind {
        let lower = line.to_ascii_lowercase();
        let msvc = lower
            .split_once("):")
            .or_else(|| lower.split_once(") :"))
            .and_then(|(_, message)| message.split_ascii_whitespace().next());
        if line.starts_with("[错误]")
            || line.starts_with("[Error]")
            || lower.contains("error:")
            || lower.contains("fatal error")
            || lower.contains("undefined reference")
            || lower.contains("multiple definition")
            || lower.contains("cmake error")
            || lower.contains("cmake deprecation error")
            || msvc == Some("error")
        {
            return LineKind::Error;
        }
        if lower.contains("warning:")
            || msvc == Some("warning")
            || lower.contains("cmake warning")
            || lower.contains("cmake deprecation warning")
        {
            return LineKind::Warning;
        }
        // A file like failed_tests.c and a successful "0 failed" summary are
        // ordinary output. Keep explicit diagnostic severity ahead of prose.
        if lower.contains("failed") {
            let mut previous = None;
            for word in lower.split_whitespace() {
                if word.trim_matches(['[', ']', '(', ')', '.', ',', ':', '!', ';']) == "failed"
                    && previous != Some("0")
                {
                    return LineKind::Error;
                }
                previous = Some(word);
            }
        }
        if line.contains("OCHETOS_UART_VERIFIED")
            || line.contains("OCHETOS_SWD_VERIFIED")
            || line.contains("OCHETOS_SWD_RESET")
            || line.starts_with("已安装 ")
            || line.starts_with("Installed ")
            || lower.contains("[100%]")
            || lower.contains("verified ok")
        {
            return LineKind::Success;
        }
        if line.starts_with("-- ")
            || line.starts_with("Scanning ")
            || line.starts_with("Building ")
            || line.starts_with("Linking ")
            || line.starts_with('[')
        {
            return LineKind::Info;
        }
        if line.starts_with("$ ") || line.starts_with("> ") {
            return LineKind::Command;
        }
        LineKind::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_cr_and_split_crlf_keep_row_timestamps_and_blank_lines() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Serial);
        buffer.append("one\rtwo\r", Some("t1"), false, AnsiStyle::PLAIN);
        buffer.append("\n\r\nthree\r", Some("t2"), false, AnsiStyle::PLAIN);
        buffer.append("\n", Some("t3"), false, AnsiStyle::PLAIN);
        assert_eq!(
            buffer.timestamped_transcript(),
            "t1  one\nt1  two\nt2  \nt2  three\n"
        );
        assert_eq!(buffer.transcript(), "one\ntwo\n\nthree\n");
        assert_eq!(buffer.line_count(), 4);
    }

    #[test]
    fn clipped_rows_keep_styles_on_multibyte_boundaries() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Serial);
        let red = AnsiStyle {
            foreground: Some(crate::AnsiColor::Red),
            ..AnsiStyle::PLAIN
        };
        buffer.append(&"测".repeat(MAX_LINE_BYTES), None, false, red);
        buffer.append("ok", None, false, AnsiStyle::PLAIN);
        let line = &buffer.raw_rows().0[0];
        assert_eq!(line.style_runs.len(), 3);
        let mut rest = line.text.as_str();
        for (run, (style, value)) in line.style_runs.iter().zip([
            (AnsiStyle::PLAIN, "…".into()),
            (red, "测".repeat((MAX_LINE_BYTES - 5) / 3)),
            (AnsiStyle::PLAIN, "ok".into()),
        ]) {
            let (text, next) = rest.split_at(run.utf8_length);
            assert_eq!((run.style, text), (style, value.as_str()));
            rest = next;
        }
        assert_eq!(rest, "");
    }

    #[test]
    fn inbox_evicts_whole_characters_when_small_writes_wrap_the_queue() {
        let inbox = ConsoleInbox::new();
        let initial = format!("中{}", "a".repeat(CONSOLE_CAPACITY - 3));
        assert!(inbox.append(&initial));
        assert!(!inbox.append("b"));
        assert!(!inbox.append("界\n"));
        let batch = inbox.drain(true);
        assert!(batch.has_gap);
        assert_eq!(
            batch.text,
            format!("{}b界\n", "a".repeat(CONSOLE_CAPACITY - 5))
        );
        assert_eq!(
            (batch.byte_count, batch.newline_count),
            (CONSOLE_CAPACITY + 5, 1)
        );
    }

    #[test]
    fn build_transcript_rollover_does_not_invent_a_partial_diagnostic() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Build);
        let line = "src/main.c:34: warning: test\n";
        buffer.append(
            &line.repeat(CONSOLE_CAPACITY / line.len() + 1),
            None,
            false,
            AnsiStyle::PLAIN,
        );
        let tail = buffer.transcript().strip_prefix("…\n").unwrap();
        assert!(tail.starts_with(line));
        assert!(tail.ends_with(line));
        assert!(tail.len().is_multiple_of(line.len()));
    }

    #[test]
    fn timed_export_preserves_long_rows_tx_and_gaps_independently_of_visible_history() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Serial);
        let line = "测".repeat(MAX_LINE_BYTES);
        buffer.append(&line, Some("t1"), false, AnsiStyle::PLAIN);
        buffer.append_entry("send\r\nnext", LineKind::Tx, Some("t2"));
        buffer.append("tail", Some("t3"), true, AnsiStyle::PLAIN);
        assert_eq!(
            buffer.transcript(),
            format!("{line}\nTX  send\nTX  next\n…\ntail")
        );
        assert_eq!(
            buffer.timestamped_transcript(),
            format!("t1  {line}\nt2  TX  send\nt2  TX  next\n…\nt3  tail")
        );
        buffer.append("\n", Some("t4"), false, AnsiStyle::PLAIN);
        buffer.append(&"a\n".repeat(MAX_ROWS), Some("t5"), false, AnsiStyle::PLAIN);
        assert!(buffer.raw_rows().1);
        assert!(
            buffer
                .timestamped_transcript()
                .starts_with(&format!("t1  {line}\n"))
        );
        for _ in 0..24 {
            buffer.append_entry(&line, LineKind::Normal, Some("t6"));
        }
        for text in [buffer.transcript(), buffer.timestamped_transcript()] {
            assert!(text.len() <= CONSOLE_CAPACITY);
            assert!(text.starts_with("…\n"));
            assert!(text.ends_with(&format!("{line}\n")));
        }
    }

    #[test]
    fn timestamp_toggle_keeps_the_same_records_after_export_rollover() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Serial);
        let stamp = "+00:01:02.003";
        for n in 0..22_000 {
            buffer.append_entry(&format!("记录 {n}"), LineKind::Tx, Some(stamp));
        }
        let timed = buffer.timestamped_transcript();
        assert!(timed.starts_with("…\n+00:01:02.003  TX  记录 "));
        assert_eq!(timed.replace("+00:01:02.003  ", ""), buffer.transcript());
        assert!(timed.ends_with("TX  记录 21999\n"));
        buffer.append("first", Some(stamp), false, AnsiStyle::PLAIN);
        buffer.append(
            &"测".repeat(CONSOLE_CAPACITY / 3),
            Some("later"),
            false,
            AnsiStyle::PLAIN,
        );
        buffer.finish_line();
        let timed = buffer.timestamped_transcript();
        assert!(timed.starts_with("…\n+00:01:02.003  测"));
        assert_eq!(timed.replace("+00:01:02.003  ", ""), buffer.transcript());
        assert!(timed.len() <= CONSOLE_CAPACITY);
    }

    #[test]
    fn widest_row_uses_display_width_and_entries_keep_intentional_blank_lines() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Build);
        buffer.append_entry("构建完毕\r\n1234567890\n\n", LineKind::Info, None);
        assert_eq!(buffer.longest_row_index(), Some(1));
        assert_eq!(buffer.line_count(), 3);
        assert_eq!(buffer.transcript(), "构建完毕\n1234567890\n\n");
        buffer.append(
            "x".repeat(MAX_LINE_BYTES - 1).as_str(),
            None,
            false,
            AnsiStyle::PLAIN,
        );
        buffer.append("\n", None, false, AnsiStyle::PLAIN);
        buffer.append(&"y".repeat(MAX_LINE_BYTES), None, false, AnsiStyle::PLAIN);
        assert_eq!(buffer.longest_row_index(), Some(4));
        buffer.append("中文", None, false, AnsiStyle::PLAIN);
        assert_eq!(buffer.longest_row_index(), Some(3));
    }

    #[test]
    fn longest_row_tracks_streamed_content_and_eviction() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Serial);
        buffer.append("longest\ntwo", None, false, AnsiStyle::PLAIN);
        assert_eq!(buffer.longest_row_index(), Some(0));
        buffer.append(" more words\n", None, false, AnsiStyle::PLAIN);
        assert_eq!(buffer.longest_row_index(), Some(1));
        for _ in 0..MAX_ROWS {
            buffer.append_entry("row", LineKind::Normal, None);
        }
        buffer.append_entry("new widest", LineKind::Normal, None);
        assert_eq!(buffer.longest_row_index(), Some(buffer.line_count() - 1));
        buffer.clear();
        assert_eq!(buffer.longest_row_index(), None);
    }

    #[test]
    fn evicts_at_row_cap_with_gap_marker_and_clamps_long_lines() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Build);
        for i in 0..4050 {
            buffer.append(&format!("line {i}\n"), None, false, AnsiStyle::PLAIN);
        }
        let lines = buffer.lines();
        assert_eq!(lines[0].id, 0);
        assert_eq!(lines[0].text, "…");
        assert!(lines.len() <= 2552);

        let long_line = "x".repeat(9000);
        buffer.append(&format!("{long_line}\n"), None, false, AnsiStyle::PLAIN);
        let last = buffer.lines().pop().unwrap();
        assert_eq!(last.text.len(), MAX_LINE_BYTES);
        assert!(last.text.starts_with('…'));
    }

    #[test]
    fn inbox_tracks_gaps_and_preserves_scheduled_flag_on_sync_drain() {
        let inbox = ConsoleInbox::new();
        assert!(inbox.append("hello\n"));
        assert!(!inbox.append("world\n"));
        let sync_batch = inbox.drain(false);
        assert_eq!(sync_batch.text, "hello\nworld\n");
        assert!(!sync_batch.has_gap);

        let big = "a".repeat(600_000);
        assert!(!inbox.append(&big));
        let overflow_batch = inbox.drain(true);
        assert!(overflow_batch.has_gap);
        assert_eq!(overflow_batch.byte_count, 600_000);
        assert_eq!(overflow_batch.text.len(), CONSOLE_CAPACITY);
    }

    #[test]
    fn distinguishes_zero_failures_from_double_digit_counts_and_linker_errors() {
        assert_eq!(ConsoleBuffer::classify("Tests: 0 failed"), LineKind::Normal);
        assert_eq!(
            ConsoleBuffer::classify("Building src/failed_tests.c"),
            LineKind::Info
        );
        assert_eq!(
            ConsoleBuffer::classify("FAILED: target.elf"),
            LineKind::Error
        );
        assert_eq!(
            ConsoleBuffer::classify("ninja: subcommand failed."),
            LineKind::Error
        );
        assert_eq!(
            ConsoleBuffer::classify("main.c(3,5): error C2065: i"),
            LineKind::Error
        );
        assert_eq!(
            ConsoleBuffer::classify("main.c(4) : warning C4714: inlining failed"),
            LineKind::Warning
        );
        assert_eq!(ConsoleBuffer::classify("Tests: 10 failed"), LineKind::Error);
        assert_eq!(
            ConsoleBuffer::classify("ld: multiple definition of main"),
            LineKind::Error
        );
        assert_eq!(
            ConsoleBuffer::classify("CMake Deprecation Warning at CMakeLists.txt:1:"),
            LineKind::Warning
        );
    }

    #[test]
    fn build_mode_normalizes_crlf_across_chunks_and_classifies() {
        let mut buffer = ConsoleBuffer::new(ConsoleMode::Build);
        buffer.append("main.c:10: error: oops\r", None, false, AnsiStyle::PLAIN);
        buffer.append("\n[100%] Built target app\n", None, false, AnsiStyle::PLAIN);
        let lines = buffer.lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].kind, LineKind::Error);
        assert_eq!(lines[1].kind, LineKind::Success);
    }
}
