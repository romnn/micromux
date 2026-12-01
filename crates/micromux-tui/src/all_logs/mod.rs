//! Every service's logs in one pane, interleaved in time order, each line tagged with its
//! service, so a request can be followed from one service to the next.
//!
//! Records are ordered by when micromux first captured them, which one clock stamps for every
//! service, including the plain lines that carry no timestamp of their own.
//! Records captured in the same millisecond go in the order of their services' IDs, as the MCP
//! tool `follow_all_logs` orders them, and each service's records keep their own order.
//! A service's live screen, which it redraws in place, is one record of several lines that stays
//! at the time of its first frame.
//!
//! The pane draws what each service's own pane would: every service's level threshold,
//! timestamps and hidden fields apply to its lines here too.
//!
//! The text is merged from each service's log as its own pane would render it, which the view
//! keeps while it shows, so memory stays within the services' own retention.
//! A busy service drops its oldest lines sooner than a quiet one, so far back its lines may be
//! missing among the others'.
//!
//! While services only log new lines and drop their oldest, the text is edited, dropped lines
//! cut out wherever they are and new ones appended, rather than built again.

use std::collections::{HashMap, VecDeque};

use micromux::LogStreamId;
use ratatui::style::{Color, Stylize as _};
use ratatui::text::Span;

use crate::cells::{Keep, str_cells, take_cells};
use crate::log_text::{LogText, RecordId, RecordKey, TaggedRecord};
use crate::state::{CachedLine, Service, ServiceLog};

/// Widest service name a tag shows in full; a longer one is cut short, so the tags leave the
/// log text room.
const MAX_TAG_NAME_WIDTH: usize = 16;

/// The theme colors that tell services' tags apart.
///
/// Red, the grays, black and white stay out: red reads as an error, and the others vanish on a
/// light or a dark background.
const TAG_COLORS: [Color; 8] = [
    Color::Cyan,
    Color::Magenta,
    Color::Green,
    Color::Blue,
    Color::Yellow,
    Color::LightMagenta,
    Color::LightGreen,
    Color::LightBlue,
];

/// The log pane's text of every service's logs, built from each service's rendered lines.
#[derive(Debug)]
pub(crate) struct AllLogs {
    pub log: LogText,
    /// Each service's rendered lines, by service ID.
    pub(crate) logs: HashMap<String, ServiceLog>,
    /// Whether the roster changed, or a service's lines changed other than by logging and
    /// dropping lines, since the text was built, which builds it again.
    pub dirty: bool,
    /// The number of each service ID, which stays with the service while the roster changes.
    numbers: HashMap<String, u32>,
    /// The service ID of each number.
    names: Vec<String>,
    /// The tag of each service, by its number.
    tags: HashMap<u32, Vec<Span<'static>>>,
    /// What the text holds of each service, by its number.
    merged: HashMap<u32, MergedService>,
    /// The last record appended to the text.
    last: Option<RecordKey>,
    /// Whether the text is in merge order, which editing it relies on.
    ordered: bool,
}

/// What the text holds of one service's lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MergedService {
    /// The oldest sequence the service still kept, or `None` while it kept none.
    oldest_seq: Option<u64>,
    /// The newest sequence merged.
    read_to_seq: u64,
    /// The capture time of the newest record merged.
    last_ms: u64,
}

impl AllLogs {
    pub(crate) fn new() -> Self {
        Self {
            log: LogText::default(),
            logs: HashMap::new(),
            dirty: true,
            numbers: HashMap::new(),
            names: Vec::new(),
            tags: HashMap::new(),
            merged: HashMap::new(),
            last: None,
            ordered: false,
        }
    }

    /// Reads the new log records of `services` from `source`, each rendered as its own pane
    /// would.
    pub(crate) fn read(
        &mut self,
        services: &[Service],
        source: &crate::SessionSource,
        pretty_json: bool,
    ) {
        for service in services {
            let id = &service.snapshot.id;
            self.logs.entry(id.clone()).or_default().read(
                source,
                id,
                &service.line_format(pretty_json),
            );
        }
    }

    /// Forgets the logs of services other than those `keep` names, as the roster changed.
    pub(crate) fn retain_services(&mut self, keep: impl Fn(&str) -> bool) {
        self.logs.retain(|id, _| keep(id));
        self.dirty = true;
    }

    /// Notes that service `id` may have logged.
    pub(crate) fn mark_dirty(&mut self, id: &str) {
        if let Some(log) = self.logs.get_mut(id) {
            log.dirty = true;
        }
    }

    /// Notes that every service may have logged.
    pub(crate) fn mark_all_dirty(&mut self) {
        for log in self.logs.values_mut() {
            log.dirty = true;
        }
    }

    /// Brings the pane's text up to date with the lines of `services`, in sidebar order, and
    /// lays it out for `wrap` at `wrap_width` columns.
    pub(crate) fn render_text(&mut self, services: &[Service], wrap: bool, wrap_width: u16) {
        // A line redrawn in place or a new format changes text already merged.
        for log in self.logs.values_mut() {
            self.dirty |= log.changed_from.take().is_some();
        }
        let numbers = self.number(services);
        if !self.dirty {
            self.log.relayout(wrap, wrap_width);
        }
        if self.dirty || !self.append(services, &numbers) {
            self.rebuild(services, &numbers, wrap, wrap_width);
        }
        self.dirty = false;
    }

    /// The number of each of `services`, giving a service seen for the first time the next one.
    fn number(&mut self, services: &[Service]) -> Vec<u32> {
        services
            .iter()
            .map(|service| {
                let id = &service.snapshot.id;
                if let Some(number) = self.numbers.get(id) {
                    return *number;
                }
                let number = u32::try_from(self.names.len()).unwrap_or(u32::MAX);
                self.numbers.insert(id.clone(), number);
                self.names.push(id.clone());
                number
            })
            .collect()
    }

    /// Builds the text from every line of `services`.
    fn rebuild(&mut self, services: &[Service], numbers: &[u32], wrap: bool, wrap_width: u16) {
        let names = &self.names;
        let name_width = services
            .iter()
            .map(|service| str_cells(&service.snapshot.name))
            .max()
            .unwrap_or_default()
            .min(MAX_TAG_NAME_WIDTH);
        self.tags = services
            .iter()
            .zip(numbers)
            .map(|(service, number)| (*number, tag(&service.snapshot.name, *number, name_width)))
            .collect();
        let records = merge(sources(&self.logs, services, numbers, |_| 0)).collect::<Vec<_>>();
        self.ordered = records.windows(2).all(|pair| match pair {
            [before, after] => order(names, before.key) < order(names, after.key),
            _ => true,
        });
        self.last = records.last().map(|record| record.key);
        let tags = &self.tags;
        let streams = self
            .logs
            .iter()
            .filter_map(|(id, log)| log.stream().map(|stream| (id.clone(), stream)))
            .collect();
        self.log.rebuild_tagged(
            records.iter().filter_map(|record| tagged(tags, record)),
            streams,
            wrap,
            wrap_width,
        );
        self.merged = services
            .iter()
            .zip(numbers)
            .map(|(service, number)| (*number, merged_service(lines(&self.logs, service))))
            .collect();
    }

    /// Edits the text for the lines `services` logged and dropped since it was built, and
    /// returns whether that could be done.
    ///
    /// It cannot when a service changed its lines otherwise, such as its last record, or when a
    /// new line would not go at the end.
    fn append(&mut self, services: &[Service], numbers: &[u32]) -> bool {
        if !self.ordered
            || self.merged.len() != services.len()
            || !numbers
                .iter()
                .all(|number| self.merged.contains_key(number))
        {
            return false;
        }
        let before = &self.merged;
        let names = &self.names;

        // The lines each service logged since, which must be later than what it logged before.
        let new = merge(sources(&self.logs, services, numbers, |number| {
            before.get(&number).map_or(0, |merged| merged.read_to_seq)
        }))
        .collect::<Vec<_>>();
        let mut last_ms = before
            .iter()
            .map(|(number, merged)| (*number, merged.last_ms))
            .collect::<HashMap<_, _>>();
        for record in &new {
            let service_last_ms = last_ms.entry(record.key.id.service).or_default();
            if record.key.timestamp_unix_ms < *service_last_ms {
                return false;
            }
            *service_last_ms = record.key.timestamp_unix_ms;
        }
        if let (Some(first), Some(last)) = (new.first(), self.last)
            && order(names, first.key) <= order(names, last)
        {
            return false;
        }

        // A service drops lines only from the front of its log, so the records it dropped are
        // the ones older than the oldest it kept; one that kept none dropped them all.
        let oldest = services
            .iter()
            .zip(numbers)
            .map(|(service, number)| {
                (
                    *number,
                    lines(&self.logs, service).front().map(|line| line.seq),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut dropped_any = false;
        for (number, merged) in before {
            let now = oldest.get(number).copied().flatten();
            match (merged.oldest_seq, now) {
                // An older line coming back is no drop.
                (Some(was), Some(now)) if now < was => return false,
                (was, now) => dropped_any |= was != now,
            }
        }
        let tags = &self.tags;
        let new_lines = new.iter().filter_map(|record| tagged(tags, record));
        if dropped_any {
            self.log.edit_tagged(
                |key| {
                    oldest
                        .get(&key.id.service)
                        .copied()
                        .flatten()
                        .is_some_and(|oldest| key.id.seq >= oldest)
                },
                new_lines,
            );
        } else if !new.is_empty() {
            self.log.extend_tagged(new_lines);
        }
        if let Some(record) = new.last() {
            self.last = Some(record.key);
        }
        self.merged = services
            .iter()
            .zip(numbers)
            .map(|(service, number)| (*number, merged_service(lines(&self.logs, service))))
            .collect();
        true
    }
}

/// The rendered lines of `service` in `logs`, empty before they were read.
fn lines<'a>(logs: &'a HashMap<String, ServiceLog>, service: &Service) -> &'a VecDeque<CachedLine> {
    static EMPTY: VecDeque<CachedLine> = VecDeque::new();
    logs.get(&service.snapshot.id)
        .map_or(&EMPTY, |log| &log.lines)
}

/// What the text holds of a service with `lines` once they are all merged.
fn merged_service(lines: &VecDeque<CachedLine>) -> MergedService {
    let newest = lines.back();
    MergedService {
        oldest_seq: lines.front().map(|line| line.seq),
        read_to_seq: newest.map_or(0, |line| line.seq),
        last_ms: newest.map_or(0, |line| line.timestamp_unix_ms),
    }
}

/// `record` with the tag of its service.
fn tagged<'a>(
    tags: &'a HashMap<u32, Vec<Span<'static>>>,
    record: &MergedRecord<'a>,
) -> Option<TaggedRecord<'a>> {
    Some(TaggedRecord {
        key: record.key,
        text: record.text,
        tag: tags.get(&record.key.id.service)?,
    })
}

/// Where a record goes among every service's records: by capture time, then by service ID,
/// then by sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Order<'a> {
    timestamp_unix_ms: u64,
    service: &'a str,
    seq: u64,
}

/// Where `key` goes, with `names` giving each service number's ID.
fn order(names: &[String], key: RecordKey) -> Order<'_> {
    Order {
        timestamp_unix_ms: key.timestamp_unix_ms,
        service: usize::try_from(key.id.service)
            .ok()
            .and_then(|number| names.get(number))
            .map_or("", String::as_str),
        seq: key.id.seq,
    }
}

/// The spans that lead each line of service `number`: its display name in its color,
/// padded or cut to `name_width` cells, and a separator.
fn tag(name: &str, number: u32, name_width: usize) -> Vec<Span<'static>> {
    let color = usize::try_from(number)
        .ok()
        .and_then(|number| TAG_COLORS.get(number % TAG_COLORS.len()))
        .copied()
        .unwrap_or(Color::Cyan);
    let name = fit_name(name, name_width);
    let padding = " ".repeat(name_width.saturating_sub(str_cells(&name)));
    vec![
        format!("{name}{padding}").fg(color).bold(),
        " │ ".fg(Color::DarkGray),
    ]
}

/// `id` cut to `width` cells in the middle, between whole graphemes, an ellipsis taking a cell, so names that share
/// a long prefix, such as `payments-service-api` and `payments-service-worker`, keep the end
/// that tells them apart.
fn fit_name(id: &str, width: usize) -> String {
    if str_cells(id) <= width {
        return id.to_string();
    }
    let Some(room) = width.checked_sub(1) else {
        return String::new();
    };
    let head = take_cells(id, room / 2, Keep::Start);
    let tail = take_cells(id, room - room / 2, Keep::End);
    format!("{head}…{tail}")
}

/// A record of one service in the merged order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MergedRecord<'a> {
    key: RecordKey,
    text: &'a str,
}

/// The lines one service gives a merge.
struct Source<'a> {
    number: u32,
    name: &'a str,
    stream: Option<LogStreamId>,
    lines: std::iter::Peekable<std::collections::vec_deque::Iter<'a, CachedLine>>,
}

impl Source<'_> {
    /// The key of the service's next line.
    fn next_key(&mut self) -> Option<RecordKey> {
        let line = self.lines.peek()?;
        Some(RecordKey {
            id: RecordId {
                service: self.number,
                stream: self.stream,
                seq: line.seq,
            },
            timestamp_unix_ms: line.timestamp_unix_ms,
        })
    }
}

/// The lines of `services`, numbered `numbers`, after the sequence `after` gives for each
/// number.
fn sources<'a>(
    logs: &'a HashMap<String, ServiceLog>,
    services: &'a [Service],
    numbers: &[u32],
    after: impl Fn(u32) -> u64,
) -> Vec<Source<'a>> {
    services
        .iter()
        .zip(numbers)
        .map(|(service, number)| {
            let after = after(*number);
            let lines = lines(logs, service);
            let first = lines.partition_point(|line| line.seq <= after);
            Source {
                number: *number,
                name: &service.snapshot.id,
                stream: logs.get(&service.snapshot.id).and_then(ServiceLog::stream),
                lines: lines.range(first..).peekable(),
            }
        })
        .collect()
}

/// The lines of `sources` merged by capture time, then by service ID, keeping each service's
/// own order.
///
/// The model stamps a service's records with capture times that never go back, so the merged
/// records come in [`Order`].
fn merge(mut sources: Vec<Source<'_>>) -> impl Iterator<Item = MergedRecord<'_>> {
    std::iter::from_fn(move || {
        // A sidebar holds few services, so the next record is the least of their next ones.
        let (index, key, _) = sources
            .iter_mut()
            .enumerate()
            .filter_map(|(index, source)| Some((index, source.next_key()?, source.name)))
            .min_by_key(|(_, key, name)| (key.timestamp_unix_ms, *name, key.id.seq))?;
        let line = sources.get_mut(index)?.lines.next()?;
        Some(MergedRecord {
            key,
            text: &line.text,
        })
    })
}

#[cfg(test)]
mod tests;
