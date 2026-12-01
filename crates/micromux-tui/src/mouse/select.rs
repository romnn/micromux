//! Selecting text inside one pane and copying it.
//!
//! A selection is anchored to the lines of the pane's text rather than to screen rows, so it stays
//! on the same text while a busy log scrolls on or drops its oldest lines.
//! What it copies is drawn again off screen exactly as the pane draws it, so it matches what
//! the pane shows, wrapped or not.
//! A character wider than a cell is selected whole once any of its cells is, and every width
//! is measured in cells as ratatui draws them.
//!
//! A service's name in the list and a URL in the Logs pane's title each select on their own,
//! as one row that never wraps, and a selection in one holds only while that place shows the
//! same name or URL.

use ratatui::buffer::{Buffer, Cell, CellWidth as _};
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::widgets::{Paragraph, Widget as _};

use super::{PopupContent, PopupHit};
use crate::log_text::RecordLine;
use crate::render::rows_u16;
use crate::{App, InfoView};

/// Fills the cells of an off-screen render that no text was drawn into, so copying tells
/// padding and the hidden half of a wide character apart from a real space.
const UNWRITTEN: &str = "\0";

/// A column past the end of every line, where a whole-line selection ends.
pub(crate) const END_OF_LINE: u16 = u16::MAX;

/// A pane whose text can be selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextPane {
    /// The name of the service on the services list's shown row of this index, counted from
    /// the first.
    ServiceName(usize),
    /// The URL of this index in the Logs pane's title.
    Url(usize),
    Logs,
    Healthcheck,
    Events,
    Help,
    Info(InfoView),
}

/// A place on screen in a pane's text: a rendered row counted from the top of everything the
/// pane can scroll through, and a cell column, or [`END_OF_LINE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TextPos {
    pub(crate) row: usize,
    pub(crate) col: u16,
}

/// A place in a pane's text that survives its lines shifting: the line, by a key that stays with
/// it, the rendered row within the line, and a cell column, or [`END_OF_LINE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextAnchor {
    line: LineKey,
    row_in_line: usize,
    col: u16,
}

/// A line of a pane's text by a key that stays with it: a log's line by the record it comes
/// from, an events pane line by the sequence number of its event, and a line of a pane that never
/// drops lines by its index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineKey {
    Record(RecordLine),
    Event(u64),
    Index(usize),
}

/// What a pane's rows belong to; a selection made under one context means nothing under another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextContext {
    pub(crate) pane: TextPane,
    /// The service whose text the pane shows, if any; none for every service's logs.
    service: Option<String>,
    /// How each service's logs the pane shows are formatted, by service ID, which decides what
    /// their lines say.
    formats: std::collections::BTreeMap<String, crate::json_log::LineFormat>,
    wrap: bool,
    width: u16,
    /// What a service name, a URL or an info popup shows: the service's ID and name, the URL, or
    /// the popup's rows; empty for every other pane.
    identity: Vec<String>,
}

impl TextContext {
    /// Whether a pane under `now` still shows the text this context's selection was made in, on
    /// the same rows.
    ///
    /// Only wrapping makes rows depend on the width, so an unwrapped log keeps its selection
    /// through a resize.
    /// Services that come or go leave every service's logs as they are for the others, so only
    /// a service in both must keep its format.
    fn shows_same_text(&self, now: &Self) -> bool {
        let width_matters = self.wrap || matches!(self.pane, TextPane::Info(_));
        let same_formats = self.formats.iter().all(|(service, format)| {
            now.formats
                .get(service)
                .is_none_or(|now_format| now_format == format)
        });
        self.pane == now.pane
            && self.service == now.service
            && same_formats
            && self.wrap == now.wrap
            && (!width_matters || self.width == now.width)
            && self.identity == now.identity
    }
}

/// Selected text: the cells from `anchor` to `head` in text order, both included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) context: TextContext,
    anchor: TextAnchor,
    head: TextAnchor,
    /// Whether it is only the caret a press placed, which selects nothing until a drag moves
    /// it, unlike a one-cell selection.
    caret: bool,
}

/// A selection placed on the rows its pane draws now.
#[derive(Debug, Clone, Copy)]
struct Placed {
    start: TextPos,
    end: TextPos,
    /// Whether it selects nothing: a caret, or text the pane dropped entirely.
    empty: bool,
}

impl Placed {
    /// The selected columns of `row`, both ends included, the last possibly [`END_OF_LINE`].
    fn columns_in_row(self, row: usize) -> Option<(u16, u16)> {
        let Self { start, end, empty } = self;
        if empty || row < start.row || row > end.row {
            return None;
        }
        let from = if row == start.row { start.col } else { 0 };
        let to = if row == end.row { end.col } else { END_OF_LINE };
        Some((from, to))
    }
}

/// The cells `symbol` takes as ratatui draws it, which for some characters differs from their
/// Unicode width.
fn cells_of(symbol: &str) -> usize {
    usize::from(symbol.cell_width())
}

/// The first and last column of the character drawn over column `x` of row `y` of `buf`, which
/// for a wide one start where it does and end where its last hidden cell does.
fn character_at(buf: &Buffer, y: u16, x: u16) -> (u16, u16) {
    (0..=x)
        .rev()
        .find_map(|start| {
            let symbol = buf.cell((start, y))?.symbol();
            (symbol != UNWRITTEN).then(|| {
                let end = start.saturating_add(rows_u16(cells_of(symbol).max(1) - 1));
                (start, end)
            })
        })
        .filter(|&(_, end)| end >= x)
        .unwrap_or((x, x))
}

/// The last column of row `y` of `buf` that shows text, counting the hidden half of a wide
/// character there, or `None` for a row without any.
///
/// Blanks after the text are padding, such as the spaces a service's terminal output fills its
/// rows with, so a selection neither highlights nor copies them.
fn text_end(buf: &Buffer, y: u16) -> Option<u16> {
    (0..buf.area.width).rev().find_map(|x| {
        let symbol = buf.cell((x, y))?.symbol();
        (symbol != UNWRITTEN && !symbol.trim().is_empty())
            .then(|| x.saturating_add(rows_u16(cells_of(symbol).saturating_sub(1))))
    })
}

/// The text one rendered row shows: each grapheme with the column it starts at.
type RowCells = Vec<(usize, String)>;

/// The cells of row `y` of `buf` that hold text.
fn row_cells(buf: &Buffer, y: u16) -> RowCells {
    (0..buf.area.width)
        .filter_map(|x| {
            let symbol = buf.cell((x, y))?.symbol();
            (symbol != UNWRITTEN).then(|| (usize::from(x), symbol.to_string()))
        })
        .collect()
}

/// The graphemes of `line` that a pane draws into cells, leaving out control and zero-width
/// ones.
fn drawn_graphemes(line: &ratatui::text::Line<'_>) -> Vec<String> {
    line.styled_graphemes(ratatui::style::Style::default())
        .map(|grapheme| grapheme.symbol)
        .filter(|symbol| !symbol.contains(char::is_control) && cells_of(symbol) > 0)
        .map(str::to_string)
        .collect()
}

/// The cells of `line` drawn on one row that never wraps, however far past the pane it runs.
fn unwrapped_cells(line: &ratatui::text::Line<'_>) -> RowCells {
    let mut col = 0;
    drawn_graphemes(line)
        .into_iter()
        .map(|symbol| {
            let at = col;
            col += cells_of(&symbol);
            (at, symbol)
        })
        .collect()
}

/// The last column of `cells` that shows text, counting the hidden half of a wide character,
/// or `None` for a row without any.
///
/// Blanks after the text are padding, such as the spaces a service's terminal output fills its
/// rows with, so a selection neither highlights nor copies them.
fn cells_text_end(cells: &RowCells) -> Option<usize> {
    cells
        .iter()
        .rev()
        .find(|(_, symbol)| !symbol.trim().is_empty())
        .map(|(col, symbol)| col + cells_of(symbol).max(1) - 1)
}

/// The text of `cells` from column `from` to `to`, both included, with every character that
/// has a cell there, so a wide one comes whole from either of its cells.
fn cells_between(cells: &RowCells, from: usize, to: usize) -> String {
    cells
        .iter()
        .filter(|(col, symbol)| *col <= to && col + cells_of(symbol).max(1) > from)
        .map(|(_, symbol)| symbol.as_str())
        .collect()
}

/// A selected column as a cell column, with [`END_OF_LINE`] past every line.
fn column(col: u16) -> usize {
    if col == END_OF_LINE {
        usize::MAX
    } else {
        usize::from(col)
    }
}

impl App {
    /// The text pane the side pane shows, if any.
    pub(crate) fn side_text_pane(&self) -> Option<TextPane> {
        self.side_pane.map(|pane| match pane {
            crate::SidePane::Health => TextPane::Healthcheck,
            crate::SidePane::Events => TextPane::Events,
        })
    }

    /// Where `pane`'s text was drawn in the last frame.
    pub(crate) fn text_area(&self, pane: TextPane) -> Option<Rect> {
        match pane {
            TextPane::ServiceName(index) => self.hits.service_names.get(index).map(|n| n.area),
            TextPane::Url(index) => self.hits.links.get(index).map(|link| link.area),
            TextPane::Logs => Some(crate::render::log_view::text_area(self.hits.logs)),
            // Both side panes draw in one place, so only the one showing has text there.
            TextPane::Healthcheck | TextPane::Events if self.side_text_pane() == Some(pane) => {
                Some(crate::render::log_view::text_area(self.hits.side))
            }
            TextPane::Healthcheck | TextPane::Events => None,
            TextPane::Help | TextPane::Info(_) => match &self.hits.popup {
                Some(PopupHit {
                    content:
                        PopupContent::Text {
                            pane: shown, area, ..
                        },
                    ..
                }) if *shown == pane => Some(*area),
                _ => None,
            },
        }
    }

    /// What `pane`'s rows belong to now, or `None` when the pane is not on screen.
    pub(crate) fn text_context(&self, pane: TextPane) -> Option<TextContext> {
        let area = self.text_area(pane).filter(|area| !area.is_empty())?;
        let current = self.state.current_service();
        let service = current.map(|service| service.snapshot.id.clone());
        let format_of = |service: &crate::state::Service| {
            (
                service.snapshot.id.clone(),
                service.line_format(self.pretty_json_logs),
            )
        };
        let no_formats = std::collections::BTreeMap::new;
        // The frame's own record of what these show, since a key may have changed the state
        // since it was drawn.
        let identity = match pane {
            TextPane::ServiceName(index) => self
                .hits
                .service_names
                .get(index)
                .map(|name| vec![name.service.clone(), name.line.to_string()])
                .unwrap_or_default(),
            TextPane::Url(index) => self
                .hits
                .links
                .get(index)
                .map(|link| vec![link.url.clone()])
                .unwrap_or_default(),
            // An info popup's rows change under the selection, as when a reservation's queue
            // moves, so a selection holds only while they read the same.
            TextPane::Info(_) => match &self.hits.popup {
                Some(PopupHit {
                    content: PopupContent::Text { lines, .. },
                    ..
                }) => lines.iter().map(ToString::to_string).collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        let (service, formats, wrap) = match pane {
            // Every service's logs stay in the pane whichever service is selected, and so does a
            // selection in them.
            TextPane::Logs if self.state.all_logs.is_some() => (
                None,
                self.state.services.iter().map(format_of).collect(),
                self.log_view.wrap,
            ),
            TextPane::Logs => (
                Some(service?),
                current.map(format_of).into_iter().collect(),
                self.log_view.wrap,
            ),
            TextPane::Healthcheck | TextPane::Events => {
                (Some(service?), no_formats(), self.side_view.wrap)
            }
            TextPane::Info(InfoView::Service) => (service, no_formats(), false),
            TextPane::ServiceName(_)
            | TextPane::Url(_)
            | TextPane::Help
            | TextPane::Info(InfoView::Session) => (None, no_formats(), false),
        };
        Some(TextContext {
            pane,
            service,
            formats,
            wrap,
            width: area.width,
            identity,
        })
    }

    /// The row drawn at the top of `pane`.
    pub(crate) fn first_row(&self, pane: TextPane) -> usize {
        match pane {
            TextPane::ServiceName(_) | TextPane::Url(_) => 0,
            TextPane::Logs => self.log_view.scroll_offset,
            TextPane::Healthcheck | TextPane::Events => self.side_view.scroll_offset,
            TextPane::Help | TextPane::Info(_) => self.popup_scroll,
        }
    }

    /// The lines of `pane`'s text and the rows they are drawn on, or `None` for a pane whose
    /// lines never wrap, which [`Self::plain_lines`] holds.
    fn pane_text(
        &self,
        pane: TextPane,
    ) -> Option<(
        &ratatui::text::Text<'static>,
        &crate::render::log_view::RenderedLineIndex,
    )> {
        match pane {
            TextPane::Logs => {
                let log = self.state.shown_log()?.log;
                Some((&log.text, &log.line_index))
            }
            TextPane::Healthcheck => {
                let pane = &self.state.current_service()?.health_pane;
                Some((&pane.text, &pane.line_index))
            }
            TextPane::Events => {
                let pane = &self.state.current_service()?.events_pane;
                Some((&pane.text, &pane.line_index))
            }
            TextPane::ServiceName(_) | TextPane::Url(_) | TextPane::Help | TextPane::Info(_) => {
                None
            }
        }
    }

    /// The lines of a pane whose lines never wrap, every one it can scroll through, one per row.
    fn plain_lines(&self, pane: TextPane) -> &[ratatui::text::Line<'static>] {
        match pane {
            TextPane::ServiceName(index) => self
                .hits
                .service_names
                .get(index)
                .map(|name| std::slice::from_ref(&name.line))
                .unwrap_or_default(),
            TextPane::Url(index) => self
                .hits
                .links
                .get(index)
                .map(|link| std::slice::from_ref(&link.line))
                .unwrap_or_default(),
            TextPane::Help | TextPane::Info(_) => match &self.hits.popup {
                Some(PopupHit {
                    content: PopupContent::Text { lines, .. },
                    ..
                }) => lines,
                _ => &[],
            },
            TextPane::Logs | TextPane::Healthcheck | TextPane::Events => &[],
        }
    }

    /// How many rows `pane` can scroll through.
    pub(crate) fn total_rows(&self, pane: TextPane) -> usize {
        match self.pane_text(pane) {
            Some((_, index)) => index.total_lines(),
            None => self.plain_lines(pane).len(),
        }
    }

    /// The key of line `index` of `pane`: for a log, the sequence number of the record it comes
    /// from, which stays with it when older records are dropped, and its line within the record;
    /// for the events pane, the sequence number of its event, for the same reason; for other
    /// panes, the index itself.
    fn line_key(&self, pane: TextPane, index: usize) -> LineKey {
        match pane {
            TextPane::Logs => self
                .state
                .shown_log()
                .and_then(|shown| shown.log.record_line(index))
                .map_or(LineKey::Index(index), LineKey::Record),
            TextPane::Events => self
                .state
                .current_service()
                .and_then(|service| service.event_seqs.get(index))
                .map_or(LineKey::Index(index), |seq| LineKey::Event(*seq)),
            TextPane::ServiceName(_)
            | TextPane::Url(_)
            | TextPane::Healthcheck
            | TextPane::Help
            | TextPane::Info(_) => LineKey::Index(index),
        }
    }

    /// The index of the line `key` names in `pane`, or, when its record was dropped, `Err` with
    /// the index of the line now in its place.
    fn line_index(&self, pane: TextPane, key: LineKey) -> Result<usize, usize> {
        let record_line = match key {
            LineKey::Index(index) => return Ok(index),
            // Events stay in sequence order, so a dropped event's place is where it would sort.
            LineKey::Event(seq) => {
                return self
                    .state
                    .current_service()
                    .filter(|_| pane == TextPane::Events)
                    .map_or(Err(0), |service| service.event_seqs.binary_search(&seq));
            }
            LineKey::Record(record_line) => record_line,
        };
        let Some(shown) = self.state.shown_log().filter(|_| pane == TextPane::Logs) else {
            return Ok(usize::try_from(record_line.record.id.seq).unwrap_or(usize::MAX));
        };
        shown.log.find_record_line(record_line)
    }

    /// The anchor for `pos` in `pane`'s text.
    pub(crate) fn anchor_at(&self, pane: TextPane, pos: TextPos) -> TextAnchor {
        let (line, first_row) = self
            .pane_text(pane)
            .and_then(|(_, index)| index.line_of_row(pos.row))
            .unwrap_or((pos.row, pos.row));
        TextAnchor {
            line: self.line_key(pane, line),
            row_in_line: pos.row - first_row,
            col: pos.col,
        }
    }

    /// Where `anchor` is drawn now in `pane`'s text, and whether its line is still there.
    fn place(&self, pane: TextPane, anchor: TextAnchor) -> (TextPos, bool) {
        let (line, kept) = match self.line_index(pane, anchor.line) {
            Ok(line) => (line, true),
            Err(line) => (line, false),
        };
        let index = self.pane_text(pane).map(|(_, index)| index);
        let first_row = index.map_or(Some(line), |index| index.line_start(line));
        match first_row {
            Some(first_row) if kept => {
                // A line redrawn in place may now wrap onto fewer rows than it did.
                let last_row = index.map_or(usize::MAX, |index| {
                    let next_row = index.line_start(line + 1).unwrap_or(index.total_lines());
                    next_row.saturating_sub(1).max(first_row)
                });
                (
                    TextPos {
                        row: (first_row + anchor.row_in_line).min(last_row),
                        col: anchor.col,
                    },
                    true,
                )
            }
            // The line was dropped, so the selection starts or ends where the next one does.
            Some(first_row) => (
                TextPos {
                    row: first_row,
                    col: 0,
                },
                false,
            ),
            // Every line after it is gone too, as when the log was cleared.
            None => (
                TextPos {
                    row: self.total_rows(pane),
                    col: 0,
                },
                false,
            ),
        }
    }

    /// Whether `anchor` names a log record whose stream was replaced.
    fn anchor_replaced(&self, pane: TextPane, anchor: TextAnchor) -> bool {
        let LineKey::Record(record_line) = anchor.line else {
            return false;
        };
        pane == TextPane::Logs
            && self
                .state
                .shown_log()
                .is_some_and(|shown| shown.log.is_replaced(record_line.record))
    }

    /// The selection placed on the rows its pane draws now, in text order, or `None` when its
    /// pane no longer shows the text it was made in or a replaced stream left nothing of it.
    fn placed(&self) -> Option<(&Selection, Placed)> {
        let selection = self.mouse.selection.as_ref()?;
        let pane = selection.context.pane;
        if !self
            .text_context(pane)
            .is_some_and(|now| selection.context.shows_same_text(&now))
        {
            return None;
        }
        let (anchor, anchor_kept) = self.place(pane, selection.anchor);
        let (head, head_kept) = self.place(pane, selection.head);
        let (start, (end, end_kept)) = if anchor <= head {
            (anchor, (head, head_kept))
        } else {
            (head, (anchor, anchor_kept))
        };
        // An end whose line is gone stops the selection before the line now in its place, which
        // it never took in; with nothing kept between the ends, the text is gone.
        let end = if end_kept {
            Some(end)
        } else {
            end.row.checked_sub(1).map(|row| TextPos {
                row,
                col: END_OF_LINE,
            })
        };
        let empty = selection.caret || end.is_none_or(|end| end < start);
        // Gone with its stream, a selection ends, and so does a drag making it, rather than
        // going on over the new records.
        if empty
            && [selection.anchor, selection.head]
                .into_iter()
                .any(|end| self.anchor_replaced(pane, end))
        {
            return None;
        }
        Some((
            selection,
            Placed {
                start,
                end: end.unwrap_or(start),
                empty,
            },
        ))
    }

    /// Starts a selection from `anchor` to `head` in `context`'s pane, or with `head` `None` just
    /// places a caret at `anchor`.
    pub(crate) fn select(&mut self, context: TextContext, anchor: TextPos, head: Option<TextPos>) {
        let pane = context.pane;
        self.mouse.selection = Some(Selection {
            anchor: self.anchor_at(pane, anchor),
            head: self.anchor_at(pane, head.unwrap_or(anchor)),
            caret: head.is_none(),
            context,
        });
    }

    /// Moves the end of the selection being made to `head`.
    pub(crate) fn extend_selection(&mut self, head: TextPos) {
        let Some(pane) = self.mouse.selection.as_ref().map(|s| s.context.pane) else {
            return;
        };
        let head = self.anchor_at(pane, head);
        if let Some(selection) = &mut self.mouse.selection {
            // Once the drag moves off the caret's cell, even coming back selects that cell.
            selection.caret &= head == selection.anchor;
            selection.head = head;
        }
    }

    /// Draws `rows` of the text `context` describes off screen, exactly as the pane draws them,
    /// `width` columns wide, into a buffer whose cells without text hold [`UNWRITTEN`].
    fn draw_rows(&self, context: &TextContext, rows: std::ops::Range<usize>, width: u16) -> Buffer {
        let area = Rect::new(0, 0, width, rows_u16(rows.len()));
        let mut buf = Buffer::filled(area, Cell::new(UNWRITTEN));
        if let Some((text, index)) = self.pane_text(context.pane) {
            crate::render::log_view::content_paragraph(
                text,
                index,
                rows.start,
                rows.len(),
                context.wrap,
                crate::render::log_view::Highlights::default(),
            )
            .render(area, &mut buf);
        } else {
            // A pane taller than its lines asks for rows past the last one, which show nothing.
            let lines = self.plain_lines(context.pane);
            let shown = lines
                .get(rows.start.min(lines.len())..rows.end.min(lines.len()))
                .unwrap_or_default()
                .to_vec();
            Paragraph::new(shown).render(area, &mut buf);
        }
        buf
    }

    /// The first row of the line that `row` is on, in `context`'s pane.
    fn line_start_row(&self, context: &TextContext, row: usize) -> usize {
        self.pane_text(context.pane)
            .and_then(|(_, index)| index.line_of_row(row))
            .map_or(row, |(_, first_row)| first_row)
    }

    /// The rows of the line that `row` is on, in `context`'s pane.
    fn line_rows(&self, context: &TextContext, row: usize) -> std::ops::RangeInclusive<usize> {
        let Some((_, index)) = self.pane_text(context.pane) else {
            return row..=row;
        };
        let Some((line, first)) = index.line_of_row(row) else {
            return row..=row;
        };
        let next = index
            .line_start(line + 1)
            .unwrap_or_else(|| index.total_lines());
        first..=next.saturating_sub(1).max(first)
    }

    /// The line that `row` starts in `context`'s pane, as the pane draws it.
    fn line_starting_at(
        &self,
        context: &TextContext,
        row: usize,
    ) -> Option<&ratatui::text::Line<'static>> {
        match self.pane_text(context.pane) {
            Some((text, index)) => text.lines.get(index.line_of_row(row)?.0),
            None => self.plain_lines(context.pane).get(row),
        }
    }

    /// The cells of every row of the line `rows` covers, and before each row the whitespace that
    /// wrapping dropped there.
    ///
    /// Only a wrapped line is drawn off screen, one line at a time; an unwrapped one is laid out
    /// from its graphemes, so a long line never needs a buffer as wide as itself.
    fn line_cells(
        &self,
        context: &TextContext,
        rows: &std::ops::RangeInclusive<usize>,
    ) -> Vec<(String, RowCells)> {
        let Some(line) = self.line_starting_at(context, *rows.start()) else {
            return Vec::new();
        };
        if !context.wrap {
            return vec![(String::new(), unwrapped_cells(line))];
        }
        let buf = self.draw_rows(context, *rows.start()..*rows.end() + 1, context.width);
        let mut cursor = LineCursor::new(drawn_graphemes(line).concat());
        (0..buf.area.height)
            .map(|y| {
                let cells = row_cells(&buf, y);
                let shown = cells
                    .iter()
                    .map(|(_, symbol)| symbol.as_str())
                    .collect::<String>();
                (cursor.advance(&shown), cells)
            })
            .collect()
    }

    /// Whether text is selected in a pane that still shows it.
    pub(crate) fn has_selection(&self) -> bool {
        self.placed().is_some_and(|(_, placed)| !placed.empty)
    }

    /// The selected text, or `None` when nothing is selected.
    ///
    /// Rows of one wrapped line join with the whitespace the wrap dropped between them, and a
    /// line that runs past an unwrapped pane's edge is copied whole.
    pub(crate) fn selected_text(&self) -> Option<String> {
        let (selection, placed) = self.placed()?;
        let context = &selection.context;
        let Placed { start, end, empty } = placed;
        if empty {
            return None;
        }
        let end_row = end.row.min(self.total_rows(context.pane).checked_sub(1)?);

        let mut text = String::new();
        let mut row = start.row;
        while row <= end_row {
            let rows = self.line_rows(context, row);
            for (offset, (gap, cells)) in self.line_cells(context, &rows).into_iter().enumerate() {
                let at = rows.start() + offset;
                if at < start.row || at > end_row {
                    continue;
                }
                if at > start.row {
                    if at == *rows.start() {
                        text.push('\n');
                    } else {
                        text.push_str(&gap);
                    }
                }
                if let (Some((from, to)), Some(text_end)) =
                    (placed.columns_in_row(at), cells_text_end(&cells))
                {
                    text.push_str(&cells_between(
                        &cells,
                        column(from),
                        column(to).min(text_end),
                    ));
                }
            }
            row = rows.end() + 1;
        }
        (!text.is_empty()).then_some(text)
    }

    /// The word around `pos` in `context`'s pane: the run of adjacent non-blank cells it is in,
    /// or `None` on a blank one.
    pub(crate) fn word_at(
        &self,
        context: &TextContext,
        pos: TextPos,
    ) -> Option<(TextPos, TextPos)> {
        let cells = if context.wrap {
            row_cells(
                &self.draw_rows(context, pos.row..pos.row + 1, context.width),
                0,
            )
        } else {
            self.line_starting_at(context, pos.row)
                .map(unwrapped_cells)
                .unwrap_or_default()
        };
        let width = |symbol: &str| cells_of(symbol).max(1);
        let col = usize::from(pos.col);
        // Cells are in column order, so the clicked one is the last that starts at or before it.
        let clicked = cells
            .partition_point(|(at, _)| *at <= col)
            .checked_sub(1)
            .filter(|&index| {
                cells.get(index).is_some_and(|(at, symbol)| {
                    col < at + width(symbol) && !symbol.trim().is_empty()
                })
            });
        let clicked = clicked?;
        // A word runs on while its cells touch and none is blank.
        let joined = |left: usize| match (cells.get(left), cells.get(left + 1)) {
            (Some((at, symbol)), Some((next_at, next))) => {
                at + width(symbol) == *next_at
                    && !symbol.trim().is_empty()
                    && !next.trim().is_empty()
            }
            _ => false,
        };
        let mut first = clicked;
        while first > 0 && joined(first - 1) {
            first -= 1;
        }
        let mut last = clicked;
        while joined(last) {
            last += 1;
        }
        let as_col = |col: usize| u16::try_from(col).unwrap_or(END_OF_LINE - 1);
        let from = cells.get(first).map_or(col, |(at, _)| *at);
        let to = cells
            .get(last)
            .map_or(col, |(at, symbol)| at + width(symbol) - 1);
        Some((
            TextPos {
                row: pos.row,
                col: as_col(from),
            },
            TextPos {
                row: pos.row,
                col: as_col(to),
            },
        ))
    }

    /// The whole line at `pos` in `context`'s pane, every row of it when it wraps.
    pub(crate) fn line_at(&self, context: &TextContext, pos: TextPos) -> (TextPos, TextPos) {
        let first = self.line_start_row(context, pos.row);
        let last_row = self.total_rows(context.pane).saturating_sub(1);
        let mut last = pos.row;
        while last < last_row && self.line_start_row(context, last + 1) != last + 1 {
            last += 1;
        }
        (
            TextPos { row: first, col: 0 },
            TextPos {
                row: last,
                col: END_OF_LINE,
            },
        )
    }

    /// Highlights the selected cells that the frame in `buf` shows, after dropping a selection
    /// whose text the panes no longer show, such as one in another service's logs.
    pub(crate) fn paint_selection(&mut self, buf: &mut Buffer) {
        if self.mouse.selection.is_none() {
            return;
        }
        let Some((selection, placed)) = self.placed() else {
            self.mouse.selection = None;
            self.mouse.dragging = false;
            return;
        };
        let context = selection.context.clone();
        let Some(area) = self.text_area(context.pane) else {
            return;
        };
        // A popup over the pane hides the pane's selection.
        let covered = self
            .hits
            .popup
            .as_ref()
            .filter(|_| !matches!(context.pane, TextPane::Help | TextPane::Info(_)))
            .map(|popup| popup.area);
        let first = self.first_row(context.pane);
        // Rows end where their text does, as terminals highlight a selection, rather than at the
        // pane's edge.
        let drawn = self.draw_rows(
            &context,
            first..first + usize::from(area.height),
            area.width,
        );
        for y in 0..area.height {
            let (Some((from, to)), Some(text_end)) = (
                placed.columns_in_row(first + usize::from(y)),
                text_end(&drawn, y),
            ) else {
                continue;
            };
            let to = to.min(text_end);
            if from > to {
                continue;
            }
            // A wide character lights up whole from either of its cells, as it copies.
            let (from, to) = (
                character_at(&drawn, y, from).0,
                character_at(&drawn, y, to).1,
            );
            for x in from..=to {
                let position = Position::new(area.x + x, area.y + y);
                if covered.is_some_and(|popup| popup.contains(position)) {
                    continue;
                }
                // Reverse video flips, so a selection over text already reversed, such as a
                // search match, still shows.
                if let Some(cell) = buf.cell_mut(position) {
                    cell.modifier.toggle(Modifier::REVERSED);
                }
            }
        }
    }
}

/// Walks the rows of one drawn line, finding the whitespace that wrapping dropped before each.
///
/// Word wrapping breaks a line at whitespace and draws none of it, so each row's text is found in
/// the line in order, and what lies between two rows is the gap.
#[derive(Debug, Default)]
struct LineCursor {
    line: String,
    at: usize,
}

impl LineCursor {
    fn new(line: String) -> Self {
        Self { line, at: 0 }
    }

    /// Moves past the next row, which shows `row`, and returns what was dropped before it.
    fn advance(&mut self, row: &str) -> String {
        let rest = self.line.get(self.at..).unwrap_or_default();
        let Some(found) = rest.find(row) else {
            return String::new();
        };
        let gap = rest.get(..found).unwrap_or_default().to_string();
        self.at += found + row.len();
        gap
    }
}
