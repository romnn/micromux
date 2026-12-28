use std::collections::{HashMap, VecDeque};

use micromux::{LogLine, LogStreamId};
use ratatui::style::Style;
use ratatui::text::Line;

use crate::json_log::LineFormat;
use crate::log_text::{LogText, RecordKey, TextService, parse_carried};

/// View state for one service. Domain state (execution, health, logs, healthchecks) lives in the
/// [`crate::SessionSource`]; this is what the TUI keeps of a service while it is in the roster.
///
/// Its logs as the log pane renders them are not part of it: only the logs on screen are kept,
/// in a [`ServicePane`] or in [`crate::all_logs::AllLogs`].
#[derive(Debug)]
pub struct Service {
    pub snapshot: micromux::ServiceSnapshot,
    /// The healthcheck pane's text for this service.
    pub(crate) health_pane: PaneText,
    pub healthcheck_dirty: bool,
    /// The events pane's text for this service.
    pub(crate) events_pane: PaneText,
    /// The sequence number of the event on each line of `events_pane`, ascending, so a selection
    /// stays on its event while older ones drop out.
    pub(crate) event_seqs: Vec<u64>,
    /// Whether the session recorded lifecycle events since `events_pane` was built.
    pub(crate) events_dirty: bool,
    /// Level threshold picked in the viewer, taking precedence over the configured one.
    pub level_override: Option<crate::level::LevelOverride>,
    /// Timestamp visibility toggled in the viewer, taking precedence over the configured one.
    pub timestamps_override: Option<bool>,
    /// Field filtering toggled in the viewer, taking precedence over the configured one.
    pub filter_fields_override: Option<bool>,
}

/// A side pane's text and the rows it is laid out on.
#[derive(Debug, Default)]
pub(crate) struct PaneText {
    pub text: ratatui::text::Text<'static>,
    pub line_index: crate::render::log_view::RenderedLineIndex,
    /// The wrapping and width `line_index` was built for, or `None` once `text` changed.
    pub wrap: Option<(bool, u16)>,
}

impl PaneText {
    /// Replaces the text, which the next [`Self::lay_out`] indexes anew.
    pub(crate) fn set_text(&mut self, text: ratatui::text::Text<'static>) {
        self.text = text;
        self.wrap = None;
    }

    /// Indexes the text's rows for `wrap` at `width` columns, unless that is done already.
    pub(crate) fn lay_out(&mut self, wrap: bool, width: u16) {
        if self.wrap != Some((wrap, width)) {
            self.line_index.rebuild(&self.text, wrap, width);
            self.wrap = Some((wrap, width));
        }
    }
}

/// A log record as the log pane renders it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedLine {
    /// The record's sequence number.
    pub seq: u64,
    /// When micromux first captured the record, in Unix milliseconds.
    ///
    /// A live screen snapshot the model replaces in place keeps the time of its first frame, so
    /// it stays where it started among every service's logs.
    pub timestamp_unix_ms: u64,
    /// The record formatted for the pane, possibly several lines of a live screen snapshot.
    pub text: String,
}

impl Service {
    pub(crate) fn new(snapshot: micromux::ServiceSnapshot) -> Self {
        Self {
            snapshot,
            health_pane: PaneText::default(),
            healthcheck_dirty: true,
            events_pane: PaneText::default(),
            event_seqs: Vec::new(),
            events_dirty: true,
            level_override: None,
            timestamps_override: None,
            filter_fields_override: None,
        }
    }

    /// The text `pane` shows for this service.
    pub(crate) fn side_text(&self, pane: crate::SidePane) -> &PaneText {
        match pane {
            crate::SidePane::Health => &self.health_pane,
            crate::SidePane::Events => &self.events_pane,
        }
    }

    /// Rebuilds the events pane's text from `source`'s lifecycle events, unless none were
    /// recorded since it was built.
    pub(crate) fn refresh_events(&mut self, source: &crate::SessionSource) {
        if !std::mem::take(&mut self.events_dirty) {
            return;
        }
        let events = source.events(&self.snapshot.id);
        self.event_seqs = events.iter().map(|event| event.seq).collect();
        self.events_pane.set_text(crate::timeline::text(&events));
    }

    /// Whether structured records lead with their timestamp: the viewer's toggle, else the config.
    pub(crate) fn shows_timestamps(&self) -> bool {
        self.timestamps_override
            .unwrap_or(self.snapshot.log_display.timestamps)
    }

    /// Whether the configured hidden fields are left out: the viewer's toggle, else the config.
    pub(crate) fn filters_fields(&self) -> bool {
        self.filter_fields_override
            .unwrap_or(self.snapshot.log_display.filter_fields)
    }

    /// The level threshold in effect: the viewer's pick, else the configured one.
    pub(crate) fn min_level(&self) -> Option<micromux::StructuredLogLevel> {
        self.level_override
            .map_or(self.snapshot.log_display.level, |level_override| {
                level_override.min_level
            })
    }

    /// The format the log pane renders this service with under the settings in effect.
    pub(crate) fn line_format(&self, pretty_json: bool) -> LineFormat {
        LineFormat {
            pretty_json,
            timestamps: self.shows_timestamps(),
            min_level: self.min_level(),
            hidden_fields: if self.filters_fields() {
                self.snapshot.log_display.hide_fields.clone()
            } else {
                Vec::new()
            },
        }
    }
}

/// One service's log records as a log pane renders them, read from the session source.
///
/// Only the logs on screen keep one: the selected service's, or every service's while All Logs
/// shows.
#[derive(Debug, Clone)]
pub struct ServiceLog {
    pub lines: VecDeque<CachedLine>,
    /// Whether the source may hold records not read yet.
    pub dirty: bool,
    /// The stream `lines` were read from, or `None` before the first read and while the source
    /// does not know the service.
    stream: Option<LogStreamId>,
    /// Highest log sequence of `stream` read into `lines`, including records the format filtered
    /// out.
    cursor: u64,
    /// The format `lines` were rendered with; a different format renders them anew.
    format: Option<LineFormat>,
    /// The oldest sequence whose line changed other than by being appended or dropped from the
    /// front, since the text built from `lines` last took it: the newest line redrawn in place or
    /// dropped by the level filter, or every line when the log was read anew.
    pub changed_from: Option<u64>,
    /// Whether a read since the pane last took this found none of the records read before still
    /// retained, such as after a restart cleared the log or the session was replaced, so what it
    /// read starts afresh.
    pub restarted: bool,
}

impl Default for ServiceLog {
    fn default() -> Self {
        Self {
            lines: VecDeque::new(),
            dirty: true,
            stream: None,
            cursor: 0,
            format: None,
            changed_from: None,
            restarted: false,
        }
    }
}

impl ServiceLog {
    /// Records that the lines from `seq` on changed other than by being appended.
    fn changed(&mut self, seq: u64) {
        self.changed_from = Some(self.changed_from.map_or(seq, |from| from.min(seq)));
    }

    /// Drops the rendered lines when `format` differs from the one they were rendered with.
    pub(crate) fn use_format(&mut self, format: &LineFormat) {
        if self.format.as_ref() == Some(format) {
            return;
        }
        // A new format changes which records show and how, so render the retained log again.
        self.lines.clear();
        self.changed(0);
        self.cursor = 0;
        self.format = Some(format.clone());
        self.dirty = true;
    }

    /// The stream the lines were read from, or `None` before the first read and while the source
    /// does not know the service.
    pub(crate) fn stream(&self) -> Option<LogStreamId> {
        self.stream
    }

    /// The sequence to read log records after.
    ///
    /// It re-reads the newest record seen, because the model replaces that record in place while
    /// a terminal frame or a line is still being written.
    pub(crate) fn read_cursor(&self) -> u64 {
        self.cursor.saturating_sub(1)
    }

    /// Brings `lines` up to date with service `id`'s logs in `source`, rendered in `format`.
    pub(crate) fn read(&mut self, source: &crate::SessionSource, id: &str, format: &LineFormat) {
        self.use_format(format);
        if !self.dirty {
            return;
        }
        let mut after = self.read_cursor();
        let mut logs = source.logs_since(id, after);
        let stream = logs.as_ref().map(|logs| logs.stream);
        if stream != self.stream {
            // The cursor counts in another stream, whose records share nothing with those read.
            self.start_afresh();
            if after > 0 {
                after = 0;
                logs = source.logs_since(id, after);
            }
        }
        self.stream = logs.as_ref().map(|logs| logs.stream);
        let first_retained = logs.as_ref().and_then(|logs| logs.first_retained_seq);
        let records = logs.map(|logs| logs.lines).unwrap_or_default();
        self.apply_records(first_retained, after, &records, format);
    }

    /// Drops every line read, for the next read to take the source's records from the start.
    fn start_afresh(&mut self) {
        self.lines.clear();
        self.cursor = 0;
        self.changed(0);
        self.restarted = true;
    }

    /// Merges the records after sequence `after` into the rendered lines.
    ///
    /// `first_retained` is the source's oldest retained sequence, or `None` once the log is empty;
    /// lines older than it are evicted.
    fn apply_records(
        &mut self,
        first_retained: Option<u64>,
        after: u64,
        records: &[LogLine],
        format: &LineFormat,
    ) {
        match first_retained {
            None => {
                if !self.lines.is_empty() {
                    self.lines.clear();
                    self.changed(0);
                }
            }
            Some(first) => {
                self.restarted |= self.cursor > 0 && first > self.cursor;
                while self.lines.front().is_some_and(|cached| cached.seq < first) {
                    self.lines.pop_front();
                }
            }
        }
        // A newest record that was asked for again and did not come back was an unfinished line,
        // whose next form comes instead.
        if let (Some(newest), Some(next)) = (self.lines.back(), records.first())
            && after < newest.seq
            && newest.seq < next.seq
        {
            let replaced_seq = newest.seq;
            self.lines.pop_back();
            self.changed(replaced_seq);
        }
        for record in records {
            self.cursor = self.cursor.max(record.seq);
            let formatted = crate::json_log::format_record(record, format);
            let replaces_last = self
                .lines
                .back()
                .is_some_and(|cached| cached.seq == record.seq);
            match (formatted, replaces_last) {
                // Each read takes the newest record again, which mostly comes back unchanged.
                (Some(text), true) => {
                    if let Some(cached) = self.lines.back_mut()
                        && cached.text != text
                    {
                        cached.text = text;
                        self.changed(record.seq);
                    }
                }
                (Some(text), false) => self.lines.push_back(CachedLine {
                    seq: record.seq,
                    timestamp_unix_ms: record.timestamp_unix_ms,
                    text,
                }),
                // The replacement now falls below the level threshold.
                (None, true) => {
                    self.lines.pop_back();
                    self.changed(record.seq);
                }
                (None, false) => {}
            }
        }
        self.dirty = false;
    }
}

/// The selected service's logs as the log pane shows them.
///
/// It lasts while the service stays selected, so a service no longer on screen keeps no rendered
/// lines.
/// New lines are parsed and appended, and dropped ones cut out, rather than the text being built
/// again.
#[derive(Debug)]
pub(crate) struct ServicePane {
    /// The ID of the service shown.
    pub id: String,
    pub log: ServiceLog,
    pub text: LogText,
    /// The style the text's last record leaves set, which the next record starts in.
    carry_end: Style,
    /// The style the text's last record starts in, for when it is redrawn in place.
    carry_before_last: Style,
}

impl ServicePane {
    pub(crate) fn new(id: String) -> Self {
        Self::with_log(id, ServiceLog::default())
    }

    /// The pane of service `id` over the lines `log` read already.
    pub(crate) fn with_log(id: String, log: ServiceLog) -> Self {
        Self {
            id,
            log,
            text: LogText::default(),
            carry_end: Style::default(),
            carry_before_last: Style::default(),
        }
    }

    /// Reads `service`'s new log records from `source` and brings the text up to date with them,
    /// laid out for `wrap` at `wrap_width` columns.
    pub(crate) fn update(
        &mut self,
        service: &Service,
        source: &crate::SessionSource,
        pretty_json: bool,
        wrap: bool,
        wrap_width: u16,
    ) {
        self.log
            .read(source, &self.id, &service.line_format(pretty_json));
        self.render(wrap, wrap_width);
    }

    /// Brings the text up to date with the lines the log read, laid out for `wrap` at
    /// `wrap_width` columns.
    fn render(&mut self, wrap: bool, wrap_width: u16) {
        let changed_from = self.log.changed_from.take();
        // A log that starts afresh keeps none of the text, so building it anew parses only the
        // new lines, from the default style.
        let restarted = std::mem::take(&mut self.log.restarted);
        if !self.text.is_laid_out() || changed_from == Some(0) || restarted {
            self.rebuild(wrap, wrap_width);
            return;
        }
        self.text.relayout(wrap, wrap_width);
        self.edit(changed_from);
    }

    /// Builds the text from every line, in the default style from the first one on.
    fn rebuild(&mut self, wrap: bool, wrap_width: u16) {
        let stream = self.log.stream();
        let mut carry = Style::default();
        let mut carry_before_last = carry;
        // A log read from no stream holds no lines.
        let records = self.log.lines.iter().filter_map(|cached| {
            let stream = stream?;
            carry_before_last = carry;
            let (lines, left_set) = parse_carried(&cached.text, carry);
            carry = left_set;
            Some((RecordKey::of_seq(stream, cached.seq), lines))
        });
        let service = TextService {
            id: self.id.clone(),
            stream,
        };
        let services = HashMap::from([(0, service)]);
        self.text.rebuild_lines(records, services, wrap, wrap_width);
        self.carry_end = carry;
        self.carry_before_last = carry_before_last;
    }

    /// Cuts out the lines dropped from the log and those from `changed_from` on, and appends the
    /// log's lines the text does not hold yet.
    fn edit(&mut self, changed_from: Option<u64>) {
        let stream = self.log.stream();
        let first_kept = self.log.lines.front().map_or(u64::MAX, |cached| cached.seq);
        let keep = |key: RecordKey| {
            key.id.seq >= first_kept && changed_from.is_none_or(|from| key.id.seq < from)
        };
        let last_kept = self.text.last_record_where(keep).map(|key| key.id.seq);
        // The newest record redrawn in place starts where the one it replaces did.
        let mut carry = if changed_from.is_some() {
            self.carry_before_last
        } else {
            self.carry_end
        };
        let mut carry_before_last = self.carry_before_last;
        let records: Vec<(RecordKey, Vec<Line<'static>>)> = self
            .log
            .lines
            .range(
                last_kept.map_or(0, |last| {
                    self.log.lines.partition_point(|cached| cached.seq <= last)
                })..,
            )
            .filter_map(|cached| {
                let stream = stream?;
                carry_before_last = carry;
                let (lines, left_set) = parse_carried(&cached.text, carry);
                carry = left_set;
                Some((RecordKey::of_seq(stream, cached.seq), lines))
            })
            .collect();
        // Records fail `keep` only at the front, dropped, or at the end, redrawn.
        let cuts = [self.text.first_record(), self.text.last_record()]
            .into_iter()
            .flatten()
            .any(|key| !keep(key));
        if cuts {
            self.text.edit_lines(keep, records);
        } else if !records.is_empty() {
            self.text.extend_lines(records);
        } else {
            return;
        }
        self.carry_end = carry;
        self.carry_before_last = carry_before_last;
    }
}

#[derive(Debug, Default)]
pub struct State {
    pub services: Vec<Service>,
    /// The sidebar's width as the config or the resize keys set it, or `None` to fit the services.
    pub chosen_sidebar_width: Option<u16>,
    pub selected_service: usize,
    /// The selected service's logs, while the log pane shows them.
    pub(crate) pane: Option<ServicePane>,
    /// Every service's logs interleaved, while the log pane shows them instead of the selected
    /// service's.
    pub(crate) all_logs: Option<crate::all_logs::AllLogs>,
}

/// Whose logs the log pane shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShownLogs {
    /// The service with this ID.
    Service(String),
    /// Every service, interleaved.
    All,
}

/// The logs the log pane shows and their text.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShownLog<'a> {
    pub service: Option<&'a Service>,
    pub log: &'a LogText,
}

impl ShownLog<'_> {
    /// Whose logs these are.
    pub(crate) fn shows(&self) -> ShownLogs {
        self.service.map_or(ShownLogs::All, |service| {
            ShownLogs::Service(service.snapshot.id.clone())
        })
    }
}

impl State {
    #[must_use]
    pub fn new(services: Vec<Service>) -> Self {
        Self {
            services,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn current_service(&self) -> Option<&Service> {
        self.services.get(self.selected_service)
    }

    #[must_use]
    pub fn current_service_mut(&mut self) -> Option<&mut Service> {
        self.services.get_mut(self.selected_service)
    }

    /// The logs the log pane shows: every service's while they are shown, else the selected
    /// service's, or `None` without a service to show.
    /// Logs whose text was not laid out yet, such as the selected service's right after the
    /// selection moved or All Logs right after they were turned on or off, are not shown until
    /// the next frame or [`crate::App::prepare_shown_log`] builds them.
    pub(crate) fn shown_log(&self) -> Option<ShownLog<'_>> {
        if let Some(all_logs) = &self.all_logs {
            return all_logs.log.is_laid_out().then_some(ShownLog {
                service: None,
                log: &all_logs.log,
            });
        }
        let service = self.current_service()?;
        let pane = self
            .pane
            .as_ref()
            .filter(|pane| pane.id == service.snapshot.id && pane.text.is_laid_out())?;
        Some(ShownLog {
            service: Some(service),
            log: &pane.text,
        })
    }

    /// Shows every service's logs when `all` holds, else the selected service's, handing over
    /// the lines the selected service's log already read either way.
    pub(crate) fn show_all_logs(&mut self, all: bool) {
        if all {
            let mut all_logs = crate::all_logs::AllLogs::new();
            if let Some(pane) = self.pane.take() {
                all_logs.logs.insert(pane.id, pane.log);
            }
            self.all_logs = Some(all_logs);
        } else if let Some(mut all_logs) = self.all_logs.take()
            && let Some(service) = self.services.get(self.selected_service)
        {
            let id = service.snapshot.id.clone();
            let log = all_logs.logs.remove(&id).unwrap_or_default();
            self.pane = Some(ServicePane::with_log(id, log));
        }
    }

    /// Notes that service `id` may have logged, for the logs on screen to read its new records.
    pub(crate) fn mark_logs_dirty(&mut self, id: &str) {
        if let Some(pane) = self.pane.as_mut().filter(|pane| pane.id == id) {
            pane.log.dirty = true;
        }
        if let Some(all_logs) = &mut self.all_logs {
            all_logs.mark_dirty(id);
        }
    }

    /// Notes that every service may have logged.
    pub(crate) fn mark_all_logs_dirty(&mut self) {
        if let Some(pane) = &mut self.pane {
            pane.log.dirty = true;
        }
        if let Some(all_logs) = &mut self.all_logs {
            all_logs.mark_all_dirty();
        }
    }

    /// Reads new log records and renders the text the log pane shows for `wrap` at `wrap_width`
    /// columns.
    pub(crate) fn update_shown_log(
        &mut self,
        source: &crate::SessionSource,
        pretty_json: bool,
        wrap: bool,
        wrap_width: u16,
    ) {
        if let Some(all_logs) = &mut self.all_logs {
            // The selected service's own pane is not on screen, so it keeps nothing.
            self.pane = None;
            all_logs.read(&self.services, source, pretty_json);
            all_logs.render_text(&self.services, wrap, wrap_width);
            return;
        }
        if self.selected_pane().is_none() {
            return;
        }
        if let (Some(service), Some(pane)) =
            (self.services.get(self.selected_service), &mut self.pane)
        {
            pane.update(service, source, pretty_json, wrap, wrap_width);
        }
    }

    /// The selected service's pane, made for it when the selection moved since, which drops the
    /// pane of the service shown before; `None` without a service to select.
    fn selected_pane(&mut self) -> Option<&mut ServicePane> {
        let Some(service) = self.services.get(self.selected_service) else {
            self.pane = None;
            return None;
        };
        if self
            .pane
            .as_ref()
            .is_none_or(|pane| pane.id != service.snapshot.id)
        {
            self.pane = Some(ServicePane::new(service.snapshot.id.clone()));
        }
        self.pane.as_mut()
    }

    /// Update the selection index.
    pub fn service_down(&mut self) {
        self.selected_service = self
            .selected_service
            .saturating_add(1)
            .min(self.services.len().saturating_sub(1));
    }

    pub fn service_up(&mut self) {
        self.selected_service = self.selected_service.saturating_sub(1);
    }

    /// Makes the sidebar narrower than it shows on a terminal `terminal_width` columns wide.
    pub fn resize_left(&mut self, terminal_width: u16) {
        self.chosen_sidebar_width = Some(self.sidebar_width(terminal_width).saturating_sub(2));
    }

    /// Makes the sidebar wider than it shows on a terminal `terminal_width` columns wide.
    pub fn resize_right(&mut self, terminal_width: u16) {
        self.chosen_sidebar_width = Some(self.sidebar_width(terminal_width).saturating_add(2));
    }

    /// The columns the sidebar takes on a terminal `terminal_width` columns wide.
    ///
    /// Without a chosen width it fits the services, in at most half of the terminal.
    #[must_use]
    pub fn sidebar_width(&self, terminal_width: u16) -> u16 {
        let width = self
            .chosen_sidebar_width
            .unwrap_or_else(|| self.fitting_sidebar_width().min(terminal_width / 2));
        // Keep enough room for a useful PTY after the sidebar and pane borders.
        width
            .max(crate::style::MIN_SIDEBAR_WIDTH)
            .min(terminal_width.saturating_sub(22))
    }

    /// The columns the sidebar needs to show every service in full.
    fn fitting_sidebar_width(&self) -> u16 {
        // The borders, the selection marker, the state and the origin mark.
        const BESIDE_NAME: usize = 17;
        // The blank columns that keep the longest name off the border.
        const PADDING: usize = 3;
        // A shared resource's note, such as `until 21:03 · 2 waiting`.
        // Its text changes as sessions take turns, so it gets fixed room to keep the width steady.
        const NOTE: usize = 23;

        let longest = self
            .services
            .iter()
            .map(|service| {
                let name = crate::cells::str_cells(&service.snapshot.name) + PADDING;
                if service.snapshot.resource.is_some() {
                    name.max(NOTE)
                } else {
                    name
                }
            })
            .max()
            .unwrap_or_default();
        u16::try_from(BESIDE_NAME + longest).unwrap_or(u16::MAX)
    }
}

#[cfg(test)]
impl ServiceLog {
    /// Takes `lines` as read from the source in `format`, from the stream read before or else a
    /// new one, so the text built from them next shows them.
    pub(crate) fn read_lines(&mut self, format: LineFormat, lines: VecDeque<CachedLine>) {
        self.stream.get_or_insert_with(LogStreamId::fresh);
        self.cursor = lines.back().map_or(0, |cached| cached.seq);
        self.lines = lines;
        self.format = Some(format);
        self.dirty = false;
        self.changed(0);
    }

    /// Merges `records` as [`Self::apply_records`] does, read after the newest one read, from the
    /// stream read before or else a new one.
    pub(crate) fn read_records(
        &mut self,
        first_retained: Option<u64>,
        records: &[LogLine],
        format: &LineFormat,
    ) {
        self.stream.get_or_insert_with(LogStreamId::fresh);
        self.apply_records(first_retained, self.cursor, records, format);
    }
}

#[cfg(test)]
impl State {
    /// The log on screen of the service at `index`, made for it when the screen has none yet:
    /// its entry in All Logs while they show, else the selected service's pane.
    pub(crate) fn shown_log_mut(&mut self, index: usize) -> Option<&mut ServiceLog> {
        let id = self.services.get(index)?.snapshot.id.clone();
        if self.all_logs.is_some() {
            return self
                .all_logs
                .as_mut()
                .map(|all_logs| all_logs.logs.entry(id).or_default());
        }
        if index != self.selected_service {
            return None;
        }
        self.selected_pane().map(|pane| &mut pane.log)
    }
}

#[cfg(test)]
mod tests {
    use super::{ServiceLog, ServicePane, State};
    use crate::json_log::LineFormat;
    use crate::{RemoteSource, SessionSource};
    use color_eyre::eyre;
    use micromux::{LogLine, StructuredLogLevel};
    use similar_asserts::assert_eq;

    fn record(seq: u64, line: &str) -> LogLine {
        LogLine {
            seq,
            run_generation: 1,
            timestamp_unix_ms: 0,
            line: line.to_string(),
        }
    }

    fn cached(log: &ServiceLog) -> Vec<(u64, &str)> {
        log.lines
            .iter()
            .map(|cached| (cached.seq, cached.text.as_str()))
            .collect()
    }

    /// The finished form of the newest line, an unfinished one, takes its place.
    #[test]
    fn a_finished_line_takes_the_place_of_its_unfinished_form() {
        let format = LineFormat {
            pretty_json: false,
            timestamps: false,
            min_level: None,
            hidden_fields: Vec::new(),
        };
        let mut log = ServiceLog::default();
        log.use_format(&format);
        log.changed_from = None;

        log.read_records(
            Some(1),
            &[record(1, "starting"), record(2, "name?")],
            &format,
        );
        assert_eq!(cached(&log), vec![(1, "starting"), (2, "name?")]);
        assert_eq!(log.changed_from, None);

        let after = log.read_cursor();
        let next = [record(3, "name? ada"), record(4, "hi")];
        log.apply_records(Some(1), after, &next, &format);
        assert_eq!(
            cached(&log),
            vec![(1, "starting"), (3, "name? ada"), (4, "hi")]
        );
        assert_eq!(log.changed_from, Some(2));
    }

    #[test]
    fn filtered_records_advance_the_cursor_and_in_place_replacements_follow_the_filter() {
        let format = LineFormat {
            pretty_json: false,
            timestamps: false,
            min_level: Some(StructuredLogLevel::Info),
            hidden_fields: Vec::new(),
        };
        let mut log = ServiceLog::default();
        log.use_format(&format);

        log.read_records(
            Some(1),
            &[
                record(1, r#"{"level":"info","msg":"kept"}"#),
                record(2, r#"{"level":"debug","msg":"hidden"}"#),
            ],
            &format,
        );

        // A hidden record still moves the cursor, so the next read does not start before it.
        assert_eq!(cached(&log), vec![(1, r#"{"level":"info","msg":"kept"}"#)]);
        assert_eq!(log.read_cursor(), 1);

        // The model replaced the newest record in place; the rewrite now passes the filter.
        log.read_records(
            Some(1),
            &[record(2, r#"{"level":"warn","msg":"now shown"}"#)],
            &format,
        );
        assert_eq!(
            cached(&log),
            vec![
                (1, r#"{"level":"info","msg":"kept"}"#),
                (2, r#"{"level":"warn","msg":"now shown"}"#),
            ]
        );

        // A later rewrite of that record that falls below the threshold removes it again.
        log.read_records(
            Some(1),
            &[record(2, r#"{"level":"trace","msg":"gone"}"#)],
            &format,
        );
        assert_eq!(cached(&log), vec![(1, r#"{"level":"info","msg":"kept"}"#)]);
    }

    #[test]
    fn a_new_format_discards_the_rendered_lines_and_rereads_from_the_start() {
        let all = LineFormat {
            pretty_json: false,
            timestamps: false,
            min_level: None,
            hidden_fields: Vec::new(),
        };
        let mut log = ServiceLog::default();
        log.use_format(&all);
        log.read_records(Some(1), &[record(1, "line")], &all);

        // Reusing the same format keeps the cache.
        log.use_format(&all);
        assert!(!log.dirty);
        assert_eq!(cached(&log), vec![(1, "line")]);

        // Any change requests a full re-read.
        log.use_format(&LineFormat {
            timestamps: true,
            ..all
        });
        assert!(log.dirty);
        assert!(log.lines.is_empty());
        assert_eq!(log.read_cursor(), 0);
    }

    /// The foreground color of the first span of `pane`'s line `line`.
    fn fg(pane: &ServicePane, line: usize) -> Option<ratatui::style::Color> {
        pane.text
            .text
            .lines
            .get(line)
            .and_then(|line| line.spans.first())
            .and_then(|span| span.style.fg)
    }

    /// `pane`'s lines as building its text anew from the lines its log holds draws them.
    fn cold(pane: &ServicePane) -> Vec<ratatui::text::Line<'static>> {
        let mut cold = ServicePane::with_log(pane.id.clone(), pane.log.clone());
        cold.render(false, 80);
        cold.text.text.lines
    }

    fn format() -> LineFormat {
        LineFormat {
            pretty_json: false,
            timestamps: false,
            min_level: None,
            hidden_fields: Vec::new(),
        }
    }

    #[test]
    fn a_pane_edited_line_by_line_draws_what_building_it_whole_draws() {
        let format = format();
        let mut pane = ServicePane::new("svc".to_string());
        pane.log.use_format(&format);
        // Red is set, carried, reset without printing, set again and redrawn in place.
        let steps: [&[LogLine]; 4] = [
            &[record(1, "\x1b[31mred"), record(2, "still red")],
            &[record(3, "red too\x1b[0m"), record(4, "plain")],
            &[record(5, "\x1b[32mgreen frame one")],
            &[record(5, "green frame two"), record(6, "after the frame")],
        ];
        for (step, records) in steps.into_iter().enumerate() {
            pane.log.read_records(Some(1), records, &format);
            pane.render(false, 80);
            assert_eq!(pane.text.last_edit.is_some(), step > 0, "step {step}");
            assert_eq!(pane.text.text.lines, cold(&pane), "step {step}");
        }
        assert_eq!(fg(&pane, 1), Some(ratatui::style::Color::Red));
        // After the reset, lines set no color and draw in the pane's.
        assert_eq!(fg(&pane, 3), None);
        assert_eq!(fg(&pane, 5), None);
        assert_eq!(pane.text.text.lines.len(), 6);
    }

    /// A live frame that grew until its predecessors were dropped still starts in the style they
    /// left set.
    #[test]
    fn a_redrawn_frame_that_outlived_its_predecessors_keeps_their_style() {
        let format = format();
        let mut pane = ServicePane::new("svc".to_string());
        pane.log.use_format(&format);
        pane.log.read_records(
            Some(1),
            &[record(1, "\x1b[31mred"), record(2, "frame one")],
            &format,
        );
        pane.render(false, 80);

        pane.log
            .read_records(Some(2), &[record(2, "frame two")], &format);
        pane.render(false, 80);

        assert_eq!(pane.text.text.lines.len(), 1);
        assert_eq!(fg(&pane, 0), Some(ratatui::style::Color::Red));
    }

    #[test]
    fn a_log_a_restart_cleared_starts_its_new_lines_in_the_default_style() {
        let format = format();
        let mut pane = ServicePane::new("svc".to_string());
        pane.log.use_format(&format);
        pane.log
            .read_records(Some(1), &[record(1, "\x1b[31mleft red")], &format);
        pane.render(false, 80);

        // The restart dropped every old line before the new process printed.
        pane.log
            .read_records(Some(2), &[record(2, "plain")], &format);
        pane.render(false, 80);

        assert_eq!(
            pane.text.text.lines,
            vec![ratatui::text::Line::from("plain")]
        );
    }

    /// A reconnect to a replaced session keeps the service's log, whose cursor the new session's
    /// sequences may pass before the next read; the log then holds the new session's lines alone,
    /// from its first.
    #[test]
    fn a_replaced_session_that_logged_past_the_cursor_is_read_afresh() -> eyre::Result<()> {
        let (remote, _forwarding) = RemoteSource::offline();
        let source = SessionSource::Remote(remote);
        let SessionSource::Remote(remote) = &source else {
            eyre::bail!("the source is not attached");
        };
        let snapshot = || {
            micromux::ServiceSnapshot::initial(
                "svc".to_string(),
                "svc".to_string(),
                Vec::new(),
                None,
                micromux::RestartPolicy::Never,
                vec!["true".to_string()],
                None,
            )
        };
        let format = format();
        let mut log = ServiceLog::default();

        // Read the old session's two lines, which leaves the cursor at 2.
        remote.mirror_service(snapshot(), Vec::new());
        remote.mirror_logs("svc", vec![record(1, "old one"), record(2, "old two")]);
        log.read(&source, "svc", &format);
        assert_eq!(cached(&log), vec![(1, "old one"), (2, "old two")]);
        // The pane takes both marks when it renders.
        log.changed_from = None;
        log.restarted = false;

        // The mirror makes the service's entry anew for the replacement, which logs three lines,
        // numbered from 1 again, before the next read.
        remote.mirror_service(snapshot(), Vec::new());
        remote.mirror_logs(
            "svc",
            vec![
                record(1, "new one"),
                record(2, "new two"),
                record(3, "new three"),
            ],
        );
        log.dirty = true;
        log.read(&source, "svc", &format);

        // No old line survives, the new first line is not skipped, and the text starts afresh.
        assert_eq!(
            cached(&log),
            vec![(1, "new one"), (2, "new two"), (3, "new three")]
        );
        assert_eq!(log.changed_from, Some(0));
        assert!(log.restarted);
        Ok(())
    }

    /// The sidebar leaves the logs 22 columns, whoever sets its width, and a key pressed at a
    /// limit does not count towards the way back.
    #[test]
    fn sidebar_never_exceeds_a_narrow_terminal() {
        let mut state = State::default();
        assert_eq!(state.sidebar_width(27), 5);
        state.resize_right(27);
        state.resize_right(27);
        assert_eq!(state.sidebar_width(27), 5);

        state.chosen_sidebar_width = Some(200);
        assert_eq!(state.sidebar_width(100), 78);
        state.resize_right(100);
        state.resize_left(100);
        assert_eq!(state.sidebar_width(100), 76);

        state.chosen_sidebar_width = Some(0);
        assert_eq!(state.sidebar_width(100), 20);
        state.resize_left(100);
        state.resize_right(100);
        assert_eq!(state.sidebar_width(100), 22);
    }
}
