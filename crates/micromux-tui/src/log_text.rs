//! The text a log pane draws from log records, and the keys that find a record's lines in it
//! again after it changes.
//!
//! A selected service's pane and the pane of every service's logs both draw a [`LogText`], so
//! scrolling, search and mouse selection work the same in either.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use ansi_to_tui::IntoText as _;
use micromux::LogStreamId;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};

use crate::cells::str_cells;
use crate::render::log_view::RenderedLineIndex;

/// Which record a line comes from, which stays the same however the records around it change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RecordId {
    /// The service the record comes from: zero in a single service's pane, and a number that
    /// stays with the service's ID while every service's logs show.
    pub service: u32,
    /// The stream the record was read from, which its sequence counts in, so a record of a
    /// replaced stream never names one of its replacement.
    pub stream: LogStreamId,
    /// The record's sequence number in its stream.
    pub seq: u64,
}

/// A record of a log pane: which one it is, and when micromux first captured it.
///
/// The capture time places a record that was dropped, so what pointed at it moves to the record
/// now in its place.
/// A single service's pane leaves it at zero, which orders its records by sequence alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordKey {
    pub id: RecordId,
    /// When micromux first captured the record, in Unix milliseconds.
    pub timestamp_unix_ms: u64,
}

impl RecordKey {
    /// The key of record `seq` of `stream` in a single service's pane.
    pub(crate) fn of_seq(stream: LogStreamId, seq: u64) -> Self {
        Self {
            id: RecordId {
                service: 0,
                stream,
                seq,
            },
            timestamp_unix_ms: 0,
        }
    }
}

/// A service whose records a text shows, or showed.
#[derive(Debug)]
pub(crate) struct TextService {
    /// The service's ID, which orders its records among those other services captured at the
    /// same time.
    pub id: String,
    /// The stream the service's records were read from, or `None` while it shows none, as after
    /// it left.
    pub stream: Option<LogStreamId>,
}

/// Where a record goes among the records of a text: by capture time, then by service ID, then by
/// sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Order<'a> {
    timestamp_unix_ms: u64,
    service: &'a str,
    seq: u64,
}

impl<'a> Order<'a> {
    /// Where `key` of the service with ID `service` goes.
    pub(crate) fn of(key: RecordKey, service: &'a str) -> Self {
        Self {
            timestamp_unix_ms: key.timestamp_unix_ms,
            service,
            seq: key.id.seq,
        }
    }
}

/// Where a record starts in the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordStart {
    key: RecordKey,
    /// Counts up through the records in the order of the text from its last full rebuild, so
    /// it finds the record while records before it are cut out.
    ordinal: u64,
    first_line: usize,
}

/// A line of the text by the record it comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordLine {
    pub record: RecordKey,
    /// The line within the record, which a live screen snapshot has several of.
    pub line: usize,
}

/// A rendered row of the text by the line it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowAnchor {
    pub record_line: RecordLine,
    /// The row within the line, which wrapping spreads over several.
    pub row_in_line: usize,
}

/// A record whose every line is led by a tag, such as the name of the service it comes from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TaggedRecord<'a> {
    pub key: RecordKey,
    pub text: &'a str,
    pub tag: &'a [Span<'static>],
}

/// How the text changed in its last change, when lines were only cut out and appended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    /// The generation the text had before.
    pub from_generation: u64,
    /// The lines cut out, numbered as they were before, in order and apart.
    pub removed_lines: Vec<std::ops::Range<usize>>,
    /// The first line appended after the lines that were kept, or the line count when none was.
    pub first_new_line: usize,
}

/// How the rows of the text are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowLayout {
    wrap: bool,
    width: u16,
}

/// The rendered text of a log pane, with the rows its lines are drawn on and the records they
/// come from.
#[derive(Debug, Default)]
pub(crate) struct LogText {
    pub text: Text<'static>,
    /// Where each record starts, in the order of the text, and so by ordinal.
    record_starts: Vec<RecordStart>,
    /// The ordinal of each record.
    ordinals: HashMap<RecordId, u64>,
    /// The services the records come from, by the number their keys name them by, including
    /// services that have no records and those that left, whose records still have a place.
    services: HashMap<u32, TextService>,
    next_ordinal: u64,
    pub line_index: RenderedLineIndex,
    /// The layout `line_index` describes, or `None` before the first build.
    layout: Option<RowLayout>,
    /// Names the text's current state, changing with every change to the text or its layout, so
    /// what was computed from it, such as search matches and scroll anchors, can tell when it is
    /// stale.
    /// No two texts share one, so neither does a pane built anew for the same logs.
    pub generation: u64,
    /// How the last change edited the text, or `None` when it rebuilt it whole.
    pub last_edit: Option<Edit>,
}

impl LogText {
    /// Replaces the text with `records` of `services`, each given as its parsed lines, laid out
    /// for `wrap` at `width` columns.
    ///
    /// Only a rebuild takes records of new streams, since their sequences start over.
    pub(crate) fn rebuild_lines(
        &mut self,
        records: impl IntoIterator<Item = (RecordKey, Vec<Line<'static>>)>,
        services: HashMap<u32, TextService>,
        wrap: bool,
        width: u16,
    ) {
        self.text = Text::default();
        self.clear_records();
        self.services = services;
        self.append_lines(records);
        self.lay_out(wrap, width);
    }

    /// Cuts out the records `keep` rejects and appends `records`, each given as its parsed lines,
    /// laying out only the new lines.
    ///
    /// The text must be laid out already; the change is recorded in [`Self::last_edit`].
    pub(crate) fn edit_lines(
        &mut self,
        keep: impl Fn(RecordKey) -> bool,
        records: impl IntoIterator<Item = (RecordKey, Vec<Line<'static>>)>,
    ) {
        if self.layout.is_none() {
            return;
        }
        let removed_lines = self.cut_out(keep);
        self.edit(removed_lines, records);
    }

    /// Appends `records`, each given as its parsed lines, laying out only the new lines.
    ///
    /// The text must be laid out already; the change is recorded in [`Self::last_edit`].
    pub(crate) fn extend_lines(
        &mut self,
        records: impl IntoIterator<Item = (RecordKey, Vec<Line<'static>>)>,
    ) {
        self.edit(Vec::new(), records);
    }

    /// Appends `records` to the text the lines `removed_lines` were just cut out of, laying out
    /// only the new lines, and records the change.
    fn edit(
        &mut self,
        removed_lines: Vec<std::ops::Range<usize>>,
        records: impl IntoIterator<Item = (RecordKey, Vec<Line<'static>>)>,
    ) {
        let Some(RowLayout { wrap, width }) = self.layout else {
            return;
        };
        let first_new_line = self.text.lines.len();
        self.append_lines(records);
        self.line_index.extend(
            self.text.lines.get(first_new_line..).unwrap_or_default(),
            wrap,
            width,
        );
        let from_generation = self.generation;
        self.generation = next_generation();
        self.last_edit = Some(Edit {
            from_generation,
            removed_lines,
            first_new_line,
        });
    }

    /// Where `key` goes among the text's records.
    pub(crate) fn order(&self, key: RecordKey) -> Order<'_> {
        let service = self.services.get(&key.id.service);
        Order::of(key, service.map_or("", |service| service.id.as_str()))
    }

    /// Whether the stream `key`'s record was read from was replaced, as when the attached session
    /// is, so the text shows another stream of its service.
    ///
    /// A service that left replaced nothing; its records were only dropped.
    pub(crate) fn is_replaced(&self, key: RecordKey) -> bool {
        self.services
            .get(&key.id.service)
            .and_then(|service| service.stream)
            .is_some_and(|stream| stream != key.id.stream)
    }

    /// Whether the text was laid out, as building it does.
    pub(crate) fn is_laid_out(&self) -> bool {
        self.layout.is_some()
    }

    /// The key of the text's first record, if any.
    pub(crate) fn first_record(&self) -> Option<RecordKey> {
        self.record_starts.first().map(|start| start.key)
    }

    /// The key of the text's last record, if any.
    pub(crate) fn last_record(&self) -> Option<RecordKey> {
        self.record_starts.last().map(|start| start.key)
    }

    /// The key of the text's last record that `matches`, if any.
    pub(crate) fn last_record_where(
        &self,
        matches: impl Fn(RecordKey) -> bool,
    ) -> Option<RecordKey> {
        self.record_starts
            .iter()
            .rev()
            .map(|start| start.key)
            .find(|key| matches(*key))
    }

    /// Replaces the text with `records` of `services`, each line led by its record's tag, laid
    /// out for `wrap` at `width` columns.
    ///
    /// Each record is parsed on its own, so a color one record leaves set never bleeds into the
    /// next, which may come from another service.
    pub(crate) fn rebuild_tagged<'a>(
        &mut self,
        records: impl IntoIterator<Item = TaggedRecord<'a>>,
        services: HashMap<u32, TextService>,
        wrap: bool,
        width: u16,
    ) {
        self.rebuild_lines(records.into_iter().map(tagged_lines), services, wrap, width);
    }

    /// Cuts out the records `keep` rejects and appends `records`, each line led by its record's
    /// tag, laying out only the new lines.
    ///
    /// The text must be laid out already; the change is recorded in [`Self::last_edit`].
    pub(crate) fn edit_tagged<'a>(
        &mut self,
        keep: impl Fn(RecordKey) -> bool,
        records: impl IntoIterator<Item = TaggedRecord<'a>>,
    ) {
        self.edit_lines(keep, records.into_iter().map(tagged_lines));
    }

    /// Appends `records`, each line led by its record's tag, laying out only the new lines.
    ///
    /// The text must be laid out already; the change is recorded in [`Self::last_edit`].
    pub(crate) fn extend_tagged<'a>(
        &mut self,
        records: impl IntoIterator<Item = TaggedRecord<'a>>,
    ) {
        self.extend_lines(records.into_iter().map(tagged_lines));
    }

    /// Cuts out the records `keep` rejects, with their lines and rows, and returns the lines cut
    /// out, numbered as they were.
    fn cut_out(&mut self, keep: impl Fn(RecordKey) -> bool) -> Vec<std::ops::Range<usize>> {
        let line_count = self.text.lines.len();
        let mut removed_lines: Vec<std::ops::Range<usize>> = Vec::new();
        for (index, start) in self.record_starts.iter().enumerate() {
            if keep(start.key) {
                continue;
            }
            let end = self
                .record_starts
                .get(index + 1)
                .map_or(line_count, |next| next.first_line);
            match removed_lines.last_mut() {
                Some(last) if last.end == start.first_line => last.end = end,
                _ => removed_lines.push(start.first_line..end),
            }
        }
        if removed_lines.is_empty() {
            return removed_lines;
        }

        // Records
        let ordinals = &mut self.ordinals;
        self.record_starts.retain(|start| {
            let kept = keep(start.key);
            if !kept {
                ordinals.remove(&start.key.id);
            }
            kept
        });
        let mut places = RemovedLines::new(&removed_lines);
        for start in &mut self.record_starts {
            start.first_line = places.place(start.first_line).unwrap_or(start.first_line);
        }

        // Lines and their rows
        let mut places = RemovedLines::new(&removed_lines);
        let mut line = 0;
        self.text.lines.retain(|_| {
            let kept = places.place(line).is_some();
            line += 1;
            kept
        });
        self.line_index.remove(&removed_lines);
        removed_lines
    }

    /// Lays the text out for `wrap` at `width` columns, unless it is laid out so already.
    pub(crate) fn relayout(&mut self, wrap: bool, width: u16) {
        if self.layout == Some(RowLayout { wrap, width }) {
            return;
        }
        let from_generation = self.generation;
        self.lay_out(wrap, width);
        // The lines themselves stay as they are.
        self.last_edit = Some(Edit {
            from_generation,
            removed_lines: Vec::new(),
            first_new_line: self.text.lines.len(),
        });
    }

    fn clear_records(&mut self) {
        self.record_starts.clear();
        self.ordinals.clear();
        self.next_ordinal = 0;
    }

    fn push_record(&mut self, key: RecordKey, first_line: usize) {
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        self.ordinals.insert(key.id, ordinal);
        self.record_starts.push(RecordStart {
            key,
            ordinal,
            first_line,
        });
    }

    fn append_lines(&mut self, records: impl IntoIterator<Item = (RecordKey, Vec<Line<'static>>)>) {
        for (key, mut lines) in records {
            self.push_record(key, self.text.lines.len());
            // A blank record still takes a line.
            if lines.is_empty() {
                lines.push(Line::default());
            }
            self.text.lines.extend(lines);
        }
    }

    fn lay_out(&mut self, wrap: bool, width: u16) {
        self.line_index.rebuild(&self.text, wrap, width);
        self.layout = Some(RowLayout { wrap, width });
        self.generation = next_generation();
        self.last_edit = None;
    }

    /// The width the text's lines wrap at, or `None` when they do not wrap.
    pub(crate) fn wrap_width(&self) -> Option<u16> {
        self.layout
            .filter(|layout| layout.wrap)
            .map(|layout| layout.width)
    }

    /// The record line `line` of the text comes from, which stays with the line while older
    /// records are dropped, or `None` before any record was rendered.
    pub(crate) fn record_line(&self, line: usize) -> Option<RecordLine> {
        let record = self
            .record_starts
            .partition_point(|start| start.first_line <= line)
            .checked_sub(1)?;
        let start = self.record_starts.get(record)?;
        Some(RecordLine {
            record: start.key,
            line: line - start.first_line,
        })
    }

    /// The line of the text that `key` names, or, when its record is gone, `Err` with the line
    /// now in its place: the first line of the first record that goes after it.
    pub(crate) fn find_record_line(&self, key: RecordLine) -> Result<usize, usize> {
        let found = self.ordinals.get(&key.record.id).and_then(|ordinal| {
            let index = self
                .record_starts
                .binary_search_by_key(ordinal, |start| start.ordinal)
                .ok()?;
            self.record_starts.get(index)
        });
        if let Some(start) = found {
            // A live screen redrawn in place may now have fewer lines than when the key was taken.
            let end = self
                .record_starts
                .get(
                    self.record_starts
                        .partition_point(|other| other.ordinal <= start.ordinal),
                )
                .map_or(self.text.lines.len(), |next| next.first_line);
            return Ok(
                (start.first_line + key.line).min(end.saturating_sub(1).max(start.first_line))
            );
        }
        // A record of a replaced stream goes before the records its service captured at the same
        // time, since its sequence counts in another stream.
        let place = Order {
            seq: if self.is_replaced(key.record) {
                0
            } else {
                key.record.id.seq
            },
            ..self.order(key.record)
        };
        let record = self
            .record_starts
            .partition_point(|start| self.order(start.key) < place);
        Err(self
            .record_starts
            .get(record)
            .map_or(self.text.lines.len(), |start| start.first_line))
    }

    /// What rendered `row` shows, by a key that stays with it while lines arrive and older ones
    /// are dropped, or `None` before any record was rendered.
    pub(crate) fn row_anchor(&self, row: usize) -> Option<RowAnchor> {
        let (line, first_row) = self.line_index.line_of_row(row)?;
        Some(RowAnchor {
            record_line: self.record_line(line)?,
            row_in_line: row - first_row,
        })
    }

    /// The rendered row `anchor` names in the current text: the same row of the same line,
    /// capped at the line's last row when it now wraps onto fewer, the first row of the line in
    /// its place when its record was dropped, or the first row when its stream was replaced.
    pub(crate) fn anchored_row(&self, anchor: RowAnchor) -> usize {
        if self.is_replaced(anchor.record_line.record) {
            return 0;
        }
        let index = &self.line_index;
        match self.find_record_line(anchor.record_line) {
            Ok(line) => {
                let Some(first_row) = index.line_start(line) else {
                    return index.total_lines();
                };
                let next_row = index.line_start(line + 1).unwrap_or(index.total_lines());
                let last_row = next_row.saturating_sub(1).max(first_row);
                (first_row + anchor.row_in_line).min(last_row)
            }
            Err(line) => index.line_start(line).unwrap_or(index.total_lines()),
        }
    }
}

/// Places lines, taken in order, in a text that lines were cut out of.
#[derive(Debug)]
pub(crate) struct RemovedLines<'a> {
    /// The lines cut out, in order and apart, that come at or after the last line placed.
    ranges: std::iter::Peekable<std::slice::Iter<'a, std::ops::Range<usize>>>,
    /// How many lines were cut out before the last line placed.
    before: usize,
}

impl<'a> RemovedLines<'a> {
    pub(crate) fn new(removed: &'a [std::ops::Range<usize>]) -> Self {
        Self {
            ranges: removed.iter().peekable(),
            before: 0,
        }
    }

    /// Where `line`, numbered as before the cut, is now, or `None` when it was cut out.
    ///
    /// Lines must be placed in order.
    pub(crate) fn place(&mut self, line: usize) -> Option<usize> {
        while let Some(range) = self.ranges.next_if(|range| range.end <= line) {
            self.before += range.end - range.start;
        }
        if self.ranges.peek().is_some_and(|range| range.start <= line) {
            return None;
        }
        Some(line - self.before)
    }
}

/// A text generation no other text had.
fn next_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// `record`'s lines, each led by its tag.
///
/// Each record is parsed on its own, so a color one record leaves set never bleeds into the
/// next, which may come from another service.
fn tagged_lines(record: TaggedRecord<'_>) -> (RecordKey, Vec<Line<'static>>) {
    let TaggedRecord { key, text, tag } = record;
    let mut lines = parse_ansi(text).lines;
    if lines.is_empty() {
        lines.push(Line::default());
    }
    for line in &mut lines {
        line.spans.splice(0..0, tag.iter().cloned());
    }
    (key, lines)
}

/// The lines of a record of one service, drawn in the style `carry` the record before it left
/// set, as a terminal would, and the style this record leaves set for the next one.
///
/// The parser leaves what a reset turns off unset rather than setting it to a default, so a
/// record parsed on its own cannot be patched onto `carry` afterwards: its resets would keep the
/// carried style.
/// The record is parsed after an escape sequence that sets `carry` instead, so it gets the styles
/// it would get parsed after its predecessors.
/// The style it leaves set is read from a probe character on a line of its own after it, which
/// also catches escape sequences that change the style without printing anything.
pub(crate) fn parse_carried(text: &str, carry: Style) -> (Vec<Line<'static>>, Style) {
    let mut input = String::with_capacity(text.len() + 32);
    if carry != Style::default() {
        write_escape_sequence(&mut input, carry);
    }
    input.push_str(text);
    input.push('\n');
    input.push_str(CARRY_PROBE);
    let mut lines = parse_ansi(&input).lines;
    // The probe's line is the last, drawn in the style the text left set.
    let left_set = lines
        .pop()
        .and_then(|line| line.spans.first().map(|span| span.style))
        .unwrap_or_default();
    (lines, left_set)
}

/// Writes the escape sequence that sets `style`, as the parser produces it, to `out`.
///
/// The parser never removes a modifier, so removed modifiers have no code here.
fn write_escape_sequence(out: &mut String, style: Style) {
    const MODIFIER_CODES: [(Modifier, u8); 9] = [
        (Modifier::BOLD, 1),
        (Modifier::DIM, 2),
        (Modifier::ITALIC, 3),
        (Modifier::UNDERLINED, 4),
        (Modifier::SLOW_BLINK, 5),
        (Modifier::RAPID_BLINK, 6),
        (Modifier::REVERSED, 7),
        (Modifier::HIDDEN, 8),
        (Modifier::CROSSED_OUT, 9),
    ];
    // The leading reset gives every code after it a separator to follow.
    out.push_str("\x1b[0");
    for (modifier, code) in MODIFIER_CODES {
        if style.add_modifier.contains(modifier) {
            let _ = write!(out, ";{code}");
        }
    }
    if let Some(color) = style.fg {
        write_color(out, color, 30);
    }
    if let Some(color) = style.bg {
        write_color(out, color, 40);
    }
    out.push('m');
}

/// Writes the code that sets `color` to `out`, in the foreground for `base` 30 or the background
/// for `base` 40.
fn write_color(out: &mut String, color: Color, base: u8) {
    let named = match color {
        Color::Black => 0,
        Color::Red => 1,
        Color::Green => 2,
        Color::Yellow => 3,
        Color::Blue => 4,
        Color::Magenta => 5,
        Color::Cyan => 6,
        Color::Gray => 7,
        Color::Reset => 9,
        Color::DarkGray => 60,
        Color::LightRed => 61,
        Color::LightGreen => 62,
        Color::LightYellow => 63,
        Color::LightBlue => 64,
        Color::LightMagenta => 65,
        Color::LightCyan => 66,
        Color::White => 67,
        Color::Indexed(index) => {
            let _ = write!(out, ";{};5;{index}", base + 8);
            return;
        }
        Color::Rgb(red, green, blue) => {
            let _ = write!(out, ";{};2;{red};{green};{blue}", base + 8);
            return;
        }
    };
    let _ = write!(out, ";{}", base + named);
}

/// The character [`parse_carried`] reads the style a record leaves set from.
const CARRY_PROBE: &str = "x";

/// `text` with its ANSI colors parsed, or stripped of them when it cannot be parsed, and its tabs
/// expanded.
pub(crate) fn parse_ansi(text: &str) -> Text<'static> {
    let mut parsed = text.into_text().unwrap_or_else(|err| {
        tracing::error!(
            ?err,
            input_bytes = text.len(),
            "failed to sanitize output of a service"
        );
        strip_ansi_escapes::strip_str(text).into()
    });
    if text.contains('\t') {
        parsed.lines.iter_mut().for_each(expand_tabs);
    }
    parsed
}

/// Turns each tab of `line` into the spaces up to the next multiple of eight columns, as a
/// terminal draws it; ratatui draws no control character.
fn expand_tabs(line: &mut Line<'static>) {
    const TAB_COLUMNS: usize = 8;

    let mut column = 0;
    for span in &mut line.spans {
        let mut expanded = String::with_capacity(span.content.len());
        for (index, text) in span.content.split('\t').enumerate() {
            if index > 0 {
                let spaces = TAB_COLUMNS - column % TAB_COLUMNS;
                expanded.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
            }
            expanded.push_str(text);
            column += str_cells(text);
        }
        span.content = expanded.into();
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::{Color, Style};
    use ratatui::text::Line;
    use similar_asserts::assert_eq;

    use super::{LogText, RecordKey, RecordLine, parse_carried};

    #[test]
    fn a_record_starts_in_the_style_the_one_before_left_set() {
        let (_, left_set) = parse_carried("\x1b[31mred", Style::default());
        assert_eq!(left_set.fg, Some(Color::Red));

        let (lines, left_set) = parse_carried("carried\x1b[0m", left_set);
        assert_eq!(
            lines
                .first()
                .and_then(|line| line.spans.first())
                .and_then(|span| span.style.fg),
            Some(Color::Red)
        );
        // A reset that prints nothing still ends the color for the next record.
        assert_eq!(left_set.fg, None);
        let (lines, _) = parse_carried("", Style::default());
        assert_eq!(lines, vec![Line::default()]);
    }

    /// Tabs reach the next multiple of eight columns, whatever the colors and the width of the
    /// characters before them, on every line of a record.
    #[test]
    fn tabs_reach_the_next_tab_stop() {
        let text = |line: &Line<'_>| {
            let spans = line.spans.iter().map(|span| span.content.as_ref());
            spans.collect::<String>()
        };
        for (record, drawn) in [
            ("ok  \tpkg/one\t0.012s", "ok      pkg/one 0.012s"),
            ("\tat main.go:7", "        at main.go:7"),
            ("12345678\tx", "12345678        x"),
            ("\x1b[32mok\x1b[0m\t界\tx", "ok      界      x"),
        ] {
            let (lines, _) = parse_carried(record, Style::default());
            assert_eq!(lines.iter().map(text).collect::<Vec<_>>(), [drawn]);
        }
        let (lines, _) = parse_carried("a\tb\nc\td", Style::default());
        assert_eq!(
            lines.iter().map(text).collect::<Vec<_>>(),
            ["a       b", "c       d"]
        );
    }

    /// Records parsed one after another draw what parsing them as one text draws, as a terminal
    /// would.
    #[test]
    fn records_parsed_in_turn_draw_what_parsing_them_joined_draws() {
        let records = [
            "\x1b[1;31mbold red",
            "still bold red",
            "\x1b[22mred\x1b[0m",
            "plain\x1b[44m",
            "",
            indoc::indoc! {"
                on blue
                second row\x1b[0m"},
            "",
            "end",
        ];
        let mut carry = Style::default();
        let mut lines = Vec::new();
        for record in records {
            let (record_lines, left_set) = parse_carried(record, carry);
            lines.extend(record_lines);
            carry = left_set;
        }
        assert_eq!(lines, super::parse_ansi(&records.join("\n")).lines);
    }

    /// The escape sequence a record is parsed after sets the style it was made from.
    #[test]
    fn the_carried_style_reads_back_as_it_was() {
        let styles = [
            Style::new().red().on_light_cyan().bold(),
            Style::new()
                .dark_gray()
                .on_white()
                .dim()
                .italic()
                .underlined(),
            Style::new()
                .fg(Color::Indexed(200))
                .bg(Color::Rgb(1, 2, 3))
                .slow_blink()
                .rapid_blink()
                .reversed()
                .hidden()
                .crossed_out(),
            Style::new(),
        ];
        for style in styles {
            let (_, left_set) = parse_carried("", style);
            assert_eq!(left_set, style);
        }
    }

    #[test]
    fn a_line_beyond_its_records_end_is_found_on_its_last_line() {
        let stream = micromux::LogStreamId::fresh();
        let mut text = LogText::default();
        text.rebuild_lines(
            [
                (RecordKey::of_seq(stream, 1), vec![Line::from("one line")]),
                (
                    RecordKey::of_seq(stream, 2),
                    vec![Line::from("next record")],
                ),
            ],
            std::collections::HashMap::new(),
            false,
            80,
        );

        // A key taken while record 1 drew three lines stays on record 1.
        let key = RecordLine {
            record: RecordKey::of_seq(stream, 1),
            line: 2,
        };
        assert_eq!(text.find_record_line(key), Ok(0));
    }
}
