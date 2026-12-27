use std::collections::VecDeque;

use super::{LogLine, MemoryLogRetention};

/// Trim a string to its last `max_bytes`, respecting UTF-8 character boundaries.
#[must_use]
pub fn trim_to_last_bytes(line: String, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line;
    }
    if max_bytes == 0 {
        return String::new();
    }

    let min_start = line.len().saturating_sub(max_bytes);
    let start = line
        .char_indices()
        .map(|(idx, _)| idx)
        .find(|idx| *idx >= min_start)
        .unwrap_or(line.len());
    let mut line = line;
    line.split_off(start)
}

/// Trim a string to its first `max_bytes`, respecting UTF-8 character boundaries.
#[must_use]
pub(crate) fn truncate_to_first_bytes(mut line: String, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line;
    }
    let end = line
        .char_indices()
        .map(|(idx, _)| idx)
        .take_while(|idx| *idx <= max_bytes)
        .last()
        .unwrap_or(0);
    line.truncate(end);
    line
}
pub(super) struct MemoryLogBuffer {
    pub(super) entries: VecDeque<LogLine>,
    /// The newest sequence evicted or cleared from the front.
    dropped_to: u64,
    pub(super) current_bytes: usize,
    pub(super) retention: MemoryLogRetention,
}

impl MemoryLogBuffer {
    pub(super) fn new(retention: MemoryLogRetention) -> Self {
        Self {
            entries: VecDeque::new(),
            dropped_to: 0,
            current_bytes: 0,
            retention,
        }
    }

    /// Drops the oldest record, and returns whether there was one.
    fn drop_oldest(&mut self) -> bool {
        let Some(old) = self.entries.pop_front() else {
            return false;
        };
        self.current_bytes = self.current_bytes.saturating_sub(old.line.len());
        self.dropped_to = old.seq;
        true
    }

    pub(super) fn push(&mut self, mut line: LogLine) {
        if let Some(max_bytes) = self.retention.max_bytes.as_option() {
            line.line = trim_to_last_bytes(line.line, max_bytes);
        }
        let line_len = line.line.len();

        if let Some(max_bytes) = self.retention.max_bytes.as_option() {
            while self.current_bytes.saturating_add(line_len) > max_bytes && self.drop_oldest() {}
        }

        self.entries.push_back(line);
        self.current_bytes = self.current_bytes.saturating_add(line_len);

        if let Some(max_lines) = self.retention.max_lines.as_option() {
            while self.entries.len() > max_lines && self.drop_oldest() {}
        }
    }

    pub(super) fn append(&mut self, line: LogLine) {
        self.push(line);
    }

    /// Replaces the newest record with `line`, a later frame of the same live screen, which keeps
    /// the time of the first frame so it stays where it started among every service's logs.
    pub(super) fn replace_last(&mut self, mut line: LogLine) {
        if let Some(last) = self.entries.back().filter(|last| last.seq == line.seq) {
            line.timestamp_unix_ms = last.timestamp_unix_ms;
            self.replace_newest(line);
        }
    }

    /// Puts `line`, a later form of the newest record under a sequence of its own, in its place.
    pub(super) fn replace_newest(&mut self, line: LogLine) {
        if let Some(old) = self.entries.pop_back() {
            self.current_bytes = self.current_bytes.saturating_sub(old.line.len());
        }
        self.push(line);
    }

    pub(super) fn reconfigure(&mut self, retention: MemoryLogRetention) {
        let entries = std::mem::take(&mut self.entries);
        self.current_bytes = 0;
        self.retention = retention;
        for line in entries {
            self.push(line);
        }
    }

    pub(super) fn clear_before_next_seq(&mut self, next_seq: u64) {
        while self.entries.front().is_some_and(|line| line.seq < next_seq) {
            self.drop_oldest();
        }
    }

    pub(super) fn lines(&self, tail: Option<usize>) -> Vec<LogLine> {
        let len = self.entries.len();
        let skip = tail.map_or(0, |n| len.saturating_sub(n));
        self.entries.iter().skip(skip).cloned().collect()
    }

    pub(super) fn lines_since(
        &self,
        after: u64,
        limit: Option<usize>,
    ) -> (Option<u64>, Vec<LogLine>) {
        let first_retained_seq = self.first_retained_seq();
        let start = self.entries.partition_point(|line| line.seq <= after);
        let lines = self.entries.iter().skip(start);
        let lines = lines.take(limit.unwrap_or(usize::MAX)).cloned().collect();
        (first_retained_seq, lines)
    }

    /// The sequence from which on nothing was dropped, or `None` while no record is retained.
    ///
    /// The oldest record's own sequence is a later one when it is a finished line whose
    /// unfinished form came first.
    pub(super) fn first_retained_seq(&self) -> Option<u64> {
        (!self.entries.is_empty()).then_some(self.dropped_to.saturating_add(1))
    }
}

#[cfg(test)]
mod tests {
    use super::super::LogLimit;
    use super::*;
    use similar_asserts::assert_eq;

    fn log_line(seq: u64, line: &str) -> LogLine {
        LogLine {
            seq,
            run_generation: 1,
            timestamp_unix_ms: 0,
            line: line.to_string(),
        }
    }

    #[test]
    fn replace_last_keeps_the_first_frames_capture_time() {
        let mut buffer = MemoryLogBuffer::new(MemoryLogRetention {
            max_lines: LogLimit::Unbounded,
            max_bytes: LogLimit::Unbounded,
        });
        buffer.append(LogLine {
            timestamp_unix_ms: 10,
            ..log_line(1, "frame one")
        });

        buffer.replace_last(LogLine {
            timestamp_unix_ms: 20,
            ..log_line(1, "frame two")
        });

        let lines = buffer.lines(None);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines.first().map(|line| line.timestamp_unix_ms), Some(10));
        assert_eq!(
            lines.first().map(|line| line.line.as_str()),
            Some("frame two")
        );
    }

    #[test]
    fn replace_last_ignores_a_target_that_was_evicted() {
        let mut buffer = MemoryLogBuffer::new(MemoryLogRetention {
            max_lines: LogLimit::Unbounded,
            max_bytes: LogLimit::Unbounded,
        });
        buffer.append(log_line(1, "frame one"));
        buffer.entries.clear();
        buffer.current_bytes = 0;

        buffer.replace_last(log_line(1, "frame two"));

        assert_eq!(
            buffer
                .lines(None)
                .into_iter()
                .map(|line| line.line)
                .collect::<Vec<_>>(),
            Vec::<String>::new()
        );
    }
}
