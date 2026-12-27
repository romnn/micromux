use super::input::{PreparedPtyInput, PtyInputKind};
use super::{LogUpdateKind, OutputStream, ProcessEvent, RunId, ServiceID};
use crate::{model::RunSink, service::Service};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

mod owner;
mod run;

#[cfg(all(test, unix))]
pub(super) use run::stalls;
pub(super) use run::{FenceSource, LAUNCH_TIMEOUT, RunParams, spawn_run};

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("service command is empty")]
    EmptyCommand,
    #[error("the service did not start within {0:?}")]
    LaunchTimedOut(Duration),
    #[error("{operation}: {message}")]
    Operation {
        operation: &'static str,
        message: String,
    },
}

impl Error {
    pub(super) fn operation(operation: &'static str, error: impl std::fmt::Display) -> Self {
        Self::Operation {
            operation,
            message: error.to_string(),
        }
    }
}

use alacritty_terminal::{
    event::{Event as AlacrittyEvent, EventListener, WindowSize},
    grid::Dimensions as _,
    term::{Config as AlacrittyConfig, Term, TermMode},
    vte::ansi,
};

cfg_select! {
    unix => {
        mod unix;
        use unix as platform;
    }
    windows => {
        mod windows;
        use windows as platform;
    }
}

use platform::{
    MasterCloser, Owner, PtyCancellation, PtyOutputReader, Registrations, RunChild, WriterEndpoint,
    open_pty_writer,
};

/// How often a live screen is captured at most, and how long the text of an unfinished line, such as
/// an unanswered prompt, waits for the line's end before it is shown.
const LIVE_UPDATE_INTERVAL: Duration = Duration::from_millis(250);
/// The most output one read of the terminal returns.
const PTY_READ_BYTES: usize = 4096;
const PTY_LOG_LINE_MAX_BYTES: usize = 16 * 1024;

/// What a read of a service's terminal returned.
#[derive(Debug, PartialEq, Eq)]
enum PtyRead {
    /// This many bytes of output.
    Output(NonZeroUsize),
    /// No output within the time given.
    Quiet,
    /// The terminal hung up or the reader was cancelled.
    Ended,
}

/// Whether the captured `line` shows anything beside spaces and the colors the filter keeps.
fn shows_text(line: &[u8]) -> bool {
    let mut in_sequence = false;
    line.iter().any(|&byte| {
        if in_sequence || byte == 0x1b {
            in_sequence = byte != b'm';
            return false;
        }
        !byte.is_ascii_whitespace()
    })
}

fn bounded_line_split(line: &[u8]) -> usize {
    let limit = PTY_LOG_LINE_MAX_BYTES.min(line.len());
    let mut split = limit;
    while split > 0
        && line
            .get(split)
            .is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
    {
        split = split.saturating_sub(1);
    }
    if split == 0 { limit } else { split }
}

/// The line a service is writing, until it ends.
#[derive(Default)]
struct OpenLine {
    /// The text and colors so far, without a line break.
    bytes: Vec<u8>,
    /// How many of the bytes the log shows already, as an unfinished line.
    shown: usize,
    /// Since when it has text that the log does not show yet.
    news_since: Option<Instant>,
}

impl OpenLine {
    /// Whether it has text that the log does not show yet.
    fn has_news(&self) -> bool {
        self.bytes.get(self.shown..).is_some_and(shows_text)
    }

    /// Notes that the service wrote up to here for now.
    fn note_news(&mut self) {
        if self.has_news() {
            self.news_since.get_or_insert_with(Instant::now);
        }
    }

    /// Shows the line as far as the service wrote it.
    fn show(&mut self, sink: &RunSink) {
        self.log(LogUpdateKind::UnfinishedLine, sink);
        self.shown = self.bytes.len();
        self.news_since = None;
    }

    /// Ends the line where the service ended it, which logs a blank one too.
    fn finish(&mut self, sink: &RunSink) {
        let shown = self.is_shown();
        self.log(LogUpdateKind::FinishedLine { shown }, sink);
        *self = Self::default();
    }

    /// Ends the line where the service did not, without the spaces at its end, and logs nothing
    /// when only spaces were left.
    fn break_off(&mut self, sink: &RunSink) {
        let shown = self.is_shown();
        while self.bytes.last() == Some(&b' ') {
            self.bytes.pop();
        }
        if !self.bytes.is_empty() {
            self.log(LogUpdateKind::FinishedLine { shown }, sink);
        }
        *self = Self::default();
    }

    /// Breaks the line off at the most bytes a log line has, and goes on with the rest.
    fn break_at_limit(&mut self, sink: &RunSink) {
        let rest = self.bytes.split_off(bounded_line_split(&self.bytes));
        self.break_off(sink);
        self.bytes = rest;
    }

    fn is_shown(&self) -> bool {
        self.shown > 0 && !self.has_news()
    }

    fn log(&self, update: LogUpdateKind, sink: &RunSink) {
        let text = String::from_utf8_lossy(&self.bytes).into_owned();
        sink.append_log(OutputStream::Stdout, update, text);
    }
}

/// Bounds queued write batches when a service stops consuming input.
const PTY_WRITE_QUEUE_CAPACITY: usize = 64;

/// How long output may drain after escalation before the PTY is closed.
///
/// The delay preserves normal tail output while bounding how long an escaped session can retain the
/// slave side and prevent the original child from being reaped.
pub(super) const PTY_HANGUP_AFTER_ESCALATION: Duration = Duration::from_secs(2);
/// How long shutdown's drain allows a run's probe to end after its service exited, on top of the
/// service's own stop; the run itself waits for its probe without a deadline.
pub(super) const HEALTH_TASK_STOP_TIMEOUT: Duration = Duration::from_secs(2);
type SharedPtyWriteQueue = Arc<Mutex<Option<std_mpsc::SyncSender<PtyWrite>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(super) enum PtyInputDrop {
    #[error("the input queue is full")]
    QueueFull,
    #[error("the PTY writer has stopped")]
    WriterStopped,
}

struct PtyWriter {
    service_id: ServiceID,
    run_id: RunId,
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
    cancellation: PtyCancellation,
    endpoint: WriterEndpoint,
    mode: SharedTermMode,
}

/// The bits of the [`TermMode`] the service put its terminal into, as the reader's emulator last
/// saw them.
type SharedTermMode = Arc<AtomicU32>;

/// Turns the cursor keys in `keys` from their normal form into that of application cursor keys.
fn use_application_cursor_keys(keys: &mut [u8]) {
    for start in 0..keys.len() {
        if let Some([0x1b, form @ b'[', b'A'..=b'D' | b'F' | b'H']) =
            keys.get_mut(start..start.saturating_add(3))
        {
            *form = b'O';
        }
    }
}

#[derive(Debug)]
enum PtyWrite {
    Input(PreparedPtyInput),
    TerminalResponse(Vec<u8>),
}

/// The scheduler's handle on a run's terminal, which takes the input typed into it.
#[derive(Debug)]
pub(crate) struct PtyHandles {
    write_queue: SharedPtyWriteQueue,
}

/// A run's terminal, which its task resizes and closes.
struct Terminal {
    /// The master, until it is closed.
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    closer: MasterCloser,
    write_queue: SharedPtyWriteQueue,
    /// The terminal's size, which the reader's emulator follows too.
    size: Arc<AtomicU32>,
    reader_cancellation: PtyCancellation,
    writer_cancellation: PtyCancellation,
}

/// The size of a terminal, packed as the reader's emulator reads it.
fn packed_size(size: portable_pty::PtySize) -> u32 {
    (u32::from(size.rows) << 16) | u32::from(size.cols)
}

impl PtyHandles {
    /// Starts the writer worker of `master`, which writes through `writer`, and returns the
    /// scheduler's handles together with the run's terminal.
    fn new(
        input: InputDrops,
        master: Box<dyn portable_pty::MasterPty + Send>,
        writer: Box<dyn Write + Send>,
        size: Arc<AtomicU32>,
        mode: SharedTermMode,
        log_reader: &LogReaderHandle,
    ) -> Result<(Self, Terminal), Error> {
        let InputDrops {
            service_id,
            run_id,
            events_tx,
        } = input;
        let closer = MasterCloser::start()?;
        let (endpoint, writer_cancellation) = WriterEndpoint::new(master.as_ref(), writer)?;

        let (writer_tx, writer_rx) = std_mpsc::sync_channel(PTY_WRITE_QUEUE_CAPACITY);
        let write_queue = Arc::new(Mutex::new(Some(writer_tx)));
        spawn_pty_writer_thread(
            PtyWriter {
                service_id,
                run_id,
                events_tx,
                cancellation: writer_cancellation.clone(),
                endpoint,
                mode,
            },
            writer_rx,
        );
        let terminal = Terminal {
            master: Some(master),
            closer,
            write_queue: Arc::clone(&write_queue),
            size,
            reader_cancellation: log_reader.cancellation.clone(),
            writer_cancellation,
        };
        Ok((Self { write_queue }, terminal))
    }

    pub(super) fn write_input(&self, input: PreparedPtyInput) -> Result<(), PtyInputDrop> {
        let write_queue = self.write_queue.lock();
        let Some(write_queue) = write_queue.as_ref() else {
            return Err(PtyInputDrop::WriterStopped);
        };
        match write_queue.try_send(PtyWrite::Input(input)) {
            Ok(()) => Ok(()),
            Err(std_mpsc::TrySendError::Disconnected(_)) => Err(PtyInputDrop::WriterStopped),
            Err(std_mpsc::TrySendError::Full(_)) => Err(PtyInputDrop::QueueFull),
        }
    }
}

/// Where a run's writer reports input it dropped.
struct InputDrops {
    service_id: ServiceID,
    run_id: RunId,
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
}

impl Terminal {
    fn resize(&self, size: portable_pty::PtySize) {
        self.size.store(packed_size(size), Ordering::Relaxed);
        let Some(master) = &self.master else {
            return;
        };
        if let Err(err) = master.resize(size) {
            tracing::warn!(?err, "failed to resize pty");
        }
    }

    /// Stops the input and closes the master, while the reader drains what the terminal still
    /// holds.
    ///
    /// On Unix, the writer's cancellation also wakes a terminal response that waits for room
    /// without a deadline, which would keep its master descriptor.
    fn release(&mut self) {
        self.writer_cancellation.cancel();
        self.write_queue.lock().take();
        if let Some(master) = self.master.take() {
            self.closer.close(master);
        }
    }

    /// Closes every endpoint of the terminal, the reader's too, which hangs it up.
    ///
    /// The Unix reader and writer workers own duplicated master descriptors, so the slave
    /// remains connected until both workers release them.
    /// Other platforms cannot interrupt an in-flight portable-pty read or write, so there a
    /// cancellation only prevents later queued writes.
    fn hang_up(&mut self) {
        self.reader_cancellation.cancel();
        self.release();
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.release();
    }
}

/// The terminal a launch connected, with its workers running.
struct Connected {
    terminal: Terminal,
    handles: PtyHandles,
    log_reader: LogReaderHandle,
}

/// What [`connect`] connects.
struct Connect {
    master: Box<dyn portable_pty::MasterPty + Send>,
    service_id: ServiceID,
    run_id: RunId,
    sink: RunSink,
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
    size: portable_pty::PtySize,
}

/// Starts the reader and the writer of a run's terminal.
fn connect(connect: Connect) -> Result<Connected, Error> {
    let Connect {
        master,
        service_id,
        run_id,
        sink,
        events_tx,
        size: pty_size,
    } = connect;
    let (reader, log_reader) = PtyOutputReader::new(master.as_ref())?;
    let writer = open_pty_writer(master.as_ref())?;
    let size = Arc::new(AtomicU32::new(packed_size(pty_size)));
    let mode = SharedTermMode::default();
    let (handles, terminal) = PtyHandles::new(
        InputDrops {
            service_id: service_id.clone(),
            run_id,
            events_tx: events_tx.clone(),
        },
        master,
        writer,
        Arc::clone(&size),
        Arc::clone(&mode),
        &log_reader,
    )?;
    spawn_log_reader_thread(LogReaderArgs {
        service_id,
        run_id,
        sink,
        reader,
        write_queue: Arc::clone(&handles.write_queue),
        events_tx,
        pty_rows: pty_size.rows,
        pty_cols: pty_size.cols,
        pty_size: size,
        mode,
    });
    Ok(Connected {
        terminal,
        handles,
        log_reader,
    })
}

impl PtyWriter {
    fn run(mut self, receiver: &std_mpsc::Receiver<PtyWrite>) {
        while !self.cancellation.is_cancelled() {
            let Ok(message) = receiver.recv() else {
                break;
            };
            if self.cancellation.is_cancelled() {
                break;
            }
            match message {
                PtyWrite::Input(input) => {
                    let (mut data, kind, permit) = input.into_parts();
                    let mode = TermMode::from_bits_truncate(self.mode.load(Ordering::Relaxed));
                    // A paste goes between the markers that tell it from typing.
                    let mut in_paste = false;
                    let result = match kind {
                        PtyInputKind::Input if mode.contains(TermMode::APP_CURSOR) => {
                            use_application_cursor_keys(&mut data);
                            self.write_input(&data)
                        }
                        PtyInputKind::Paste if mode.contains(TermMode::BRACKETED_PASTE) => {
                            // Left out as terminals do: an Escape could begin the end marker, and
                            // some shells take Ctrl+C as the end of the paste.
                            data.retain(|byte| !matches!(byte, 0x1b | 0x03));
                            self.write_input(b"\x1b[200~").and_then(|()| {
                                in_paste = true;
                                self.write_input(&data)
                            })
                        }
                        PtyInputKind::Input | PtyInputKind::Paste => self.write_input(&data),
                    };
                    if let Err(err) = result
                        && !self.cancellation.is_cancelled()
                    {
                        tracing::warn!(
                            ?err,
                            service_id = self.service_id,
                            input_kind = kind.as_str(),
                            input_len = data.len(),
                            "failed to write complete pty input; dropping its suffix"
                        );
                        // A scheduler that is gone needs no report; the warning above remains.
                        let _ = self.events_tx.send(ProcessEvent::InputDropped {
                            service_id: self.service_id.clone(),
                            run_id: self.run_id,
                            input_kind: kind.as_str(),
                            reason: format!("PTY write stopped before the complete payload: {err}"),
                        });
                    }
                    // Keep the reservation until the payload allocation is gone, so neither
                    // retained-input budget undercounts live bytes.
                    // ast-grep-ignore: no-explicit-drop
                    drop(data);
                    // ast-grep-ignore: no-explicit-drop
                    drop(permit);
                    if in_paste {
                        // The service would take every later key for pasted text without the end,
                        // so this waits until it reads again, with any loss reported by now.
                        let _ = self.write_sequence(b"\x1b[201~");
                    }
                }
                PtyWrite::TerminalResponse(data) => {
                    let _ = self.write_sequence(&data);
                }
            }
        }
    }
}

fn spawn_pty_writer_thread(writer: PtyWriter, receiver: std_mpsc::Receiver<PtyWrite>) {
    thread::spawn(move || writer.run(&receiver));
}

#[derive(Clone, Copy, Debug)]
struct TermSize {
    columns: usize,
    screen_lines: usize,
}

impl alacritty_terminal::grid::Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

fn env_vars_for_service(service: &Service) -> HashMap<String, String> {
    let mut env_vars: HashMap<String, String> = service
        .spec
        .environment
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    if service.enable_color {
        env_vars.insert("TERM".to_string(), "xterm-256color".to_string());
        env_vars.insert("CLICOLOR".to_string(), "1".to_string());
        env_vars.insert("CLICOLOR_FORCE".to_string(), "1".to_string());
        env_vars.insert("FORCE_COLOR".to_string(), "1".to_string());
    }

    env_vars
}

/// Streaming ANSI escape sequence filter.
///
/// Consumes escape sequences byte-by-byte, preserving only SGR color
/// sequences (`ESC[...m`) and dropping all other control sequences
/// (cursor movement, screen clears, charset switches, OSC, DCS, etc.).
/// Printable bytes and tabs are passed through to the output buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnsiState {
    Ground,
    Esc,
    Csi,
    Osc,
    Dcs,
    Pm,
    Apc,
    Charset,
}

/// Maximum control-sequence payload before capture resumes in visible-text mode.
pub(super) const ANSI_SEQUENCE_PAYLOAD_MAX_BYTES: usize = 1024;

struct AnsiFilter {
    state: AnsiState,
    esc_seen: bool,
    csi_buf: Vec<u8>,
    string_len: usize,
}

impl AnsiFilter {
    fn new() -> Self {
        Self {
            state: AnsiState::Ground,
            esc_seen: false,
            csi_buf: Vec::new(),
            string_len: 0,
        }
    }

    const fn captures_line_break(&self) -> bool {
        matches!(self.state, AnsiState::Ground)
    }

    fn finish_string(&mut self) {
        self.state = AnsiState::Ground;
        self.esc_seen = false;
        self.string_len = 0;
    }

    fn advance_string_len(&mut self) -> bool {
        self.string_len = self.string_len.saturating_add(1);
        if self.string_len > ANSI_SEQUENCE_PAYLOAD_MAX_BYTES {
            self.finish_string();
            return false;
        }
        true
    }

    fn push_string(&mut self, b: u8) {
        if self.esc_seen {
            self.esc_seen = false;
            if b == b'\\' {
                self.finish_string();
                return;
            }
            // The preceding ESC was payload rather than the first half of the ST terminator.
            if !self.advance_string_len() {
                return;
            }
        }
        // The 8-bit terminator 0x9c is no end here, as in any UTF-8 terminal: it is also part of
        // characters such as `✅`.
        if self.state == AnsiState::Osc && b == 0x07 {
            self.finish_string();
            return;
        }
        if b == 0x1b {
            self.esc_seen = true;
        } else {
            let _ = self.advance_string_len();
        }
    }

    /// Feeds one byte into the filter.
    ///
    /// Printable text and SGR color sequences are appended to `out`. Returns `true` when a
    /// screen-clearing CSI sequence finishes, signalling the caller to flush accumulated text.
    ///
    /// Other cursor and progress controls are filtered without changing the log record mode;
    /// wrapping belongs to the TUI renderer, not to captured service logs.
    fn push(&mut self, b: u8, out: &mut Vec<u8>) -> bool {
        match self.state {
            AnsiState::Ground => {
                if b == 0x1b {
                    self.state = AnsiState::Esc;
                } else if b.is_ascii_control() {
                    if b == b'\t' {
                        out.push(b);
                    }
                } else {
                    out.push(b);
                }
                false
            }
            AnsiState::Esc => {
                self.state = AnsiState::Ground;
                match b {
                    b'[' => {
                        self.state = AnsiState::Csi;
                        self.csi_buf.clear();
                        self.csi_buf.push(0x1b);
                        self.csi_buf.push(b'[');
                    }
                    b']' => {
                        self.state = AnsiState::Osc;
                        self.esc_seen = false;
                        self.string_len = 0;
                    }
                    b'P' => {
                        self.state = AnsiState::Dcs;
                        self.esc_seen = false;
                        self.string_len = 0;
                    }
                    b'^' => {
                        self.state = AnsiState::Pm;
                        self.esc_seen = false;
                        self.string_len = 0;
                    }
                    b'_' => {
                        self.state = AnsiState::Apc;
                        self.esc_seen = false;
                        self.string_len = 0;
                    }
                    b'(' | b')' | b'*' | b'+' | b'-' | b'.' | b'/' | b'%' | b'#' => {
                        self.state = AnsiState::Charset;
                    }
                    _ => {}
                }
                false
            }
            AnsiState::Charset => {
                self.state = AnsiState::Ground;
                false
            }
            AnsiState::Csi => {
                self.csi_buf.push(b);
                if self.csi_buf.len() > ANSI_SEQUENCE_PAYLOAD_MAX_BYTES + 2 {
                    self.csi_buf.clear();
                    self.state = AnsiState::Ground;
                    return false;
                }
                if (0x40..=0x7e).contains(&b) {
                    self.state = AnsiState::Ground;
                    if b == b'm' {
                        out.extend_from_slice(&self.csi_buf);
                        self.csi_buf.clear();
                        false
                    } else {
                        self.csi_buf.clear();
                        matches!(b, b'J')
                    }
                } else {
                    false
                }
            }
            AnsiState::Osc | AnsiState::Dcs | AnsiState::Pm | AnsiState::Apc => {
                self.push_string(b);
                false
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SgrColor {
    Default,
    Idx(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellAttrs(u8);

impl CellAttrs {
    const BOLD: u8 = 1 << 0;
    const DIM: u8 = 1 << 1;
    const ITALIC: u8 = 1 << 2;
    const UNDERLINE: u8 = 1 << 3;
    const INVERSE: u8 = 1 << 4;

    const fn empty() -> Self {
        Self(0)
    }

    const fn contains(self, flag: u8) -> bool {
        (self.0 & flag) != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellStyle {
    fg: SgrColor,
    bg: SgrColor,
    attrs: CellAttrs,
}

const DEFAULT_CELL_STYLE: CellStyle = CellStyle {
    fg: SgrColor::Default,
    bg: SgrColor::Default,
    attrs: CellAttrs::empty(),
};

fn named_to_sgr_color(
    color: alacritty_terminal::vte::ansi::NamedColor,
    colors: &alacritty_terminal::term::color::Colors,
    is_fg: bool,
) -> SgrColor {
    let idx = color as usize;
    if (is_fg && idx == 256) || (!is_fg && idx == 257) {
        return SgrColor::Default;
    }

    if let Ok(idx) = u8::try_from(idx) {
        return SgrColor::Idx(idx);
    }

    let Some(rgb) = colors[idx] else {
        return SgrColor::Default;
    };

    SgrColor::Rgb(rgb.r, rgb.g, rgb.b)
}

fn color_to_sgr_color(
    color: alacritty_terminal::vte::ansi::Color,
    colors: &alacritty_terminal::term::color::Colors,
    is_fg: bool,
) -> SgrColor {
    match color {
        alacritty_terminal::vte::ansi::Color::Named(named) => {
            named_to_sgr_color(named, colors, is_fg)
        }
        alacritty_terminal::vte::ansi::Color::Indexed(idx) => SgrColor::Idx(idx),
        alacritty_terminal::vte::ansi::Color::Spec(rgb) => SgrColor::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn cell_style(
    cell: &alacritty_terminal::term::cell::Cell,
    colors: &alacritty_terminal::term::color::Colors,
) -> CellStyle {
    let flags = cell.flags;
    let mut attrs = CellAttrs::empty();
    if flags.contains(alacritty_terminal::term::cell::Flags::BOLD) {
        attrs.0 |= CellAttrs::BOLD;
    }
    if flags.contains(alacritty_terminal::term::cell::Flags::DIM) {
        attrs.0 |= CellAttrs::DIM;
    }
    if flags.contains(alacritty_terminal::term::cell::Flags::ITALIC) {
        attrs.0 |= CellAttrs::ITALIC;
    }
    if flags.intersects(alacritty_terminal::term::cell::Flags::ALL_UNDERLINES) {
        attrs.0 |= CellAttrs::UNDERLINE;
    }
    if flags.contains(alacritty_terminal::term::cell::Flags::INVERSE) {
        attrs.0 |= CellAttrs::INVERSE;
    }

    CellStyle {
        fg: color_to_sgr_color(cell.fg, colors, true),
        bg: color_to_sgr_color(cell.bg, colors, false),
        attrs,
    }
}

fn push_sgr(snapshot: &mut String, style: CellStyle) {
    use std::fmt::Write as _;

    snapshot.push_str("\x1b[");
    snapshot.push('0');
    if style.attrs.contains(CellAttrs::BOLD) {
        snapshot.push_str(";1");
    }
    if style.attrs.contains(CellAttrs::DIM) {
        snapshot.push_str(";2");
    }
    if style.attrs.contains(CellAttrs::ITALIC) {
        snapshot.push_str(";3");
    }
    if style.attrs.contains(CellAttrs::UNDERLINE) {
        snapshot.push_str(";4");
    }
    if style.attrs.contains(CellAttrs::INVERSE) {
        snapshot.push_str(";7");
    }

    match style.fg {
        SgrColor::Default => {}
        SgrColor::Idx(idx) => {
            let _ = write!(snapshot, ";38;5;{idx}");
        }
        SgrColor::Rgb(r, g, b) => {
            let _ = write!(snapshot, ";38;2;{r};{g};{b}");
        }
    }

    match style.bg {
        SgrColor::Default => {}
        SgrColor::Idx(idx) => {
            let _ = write!(snapshot, ";48;5;{idx}");
        }
        SgrColor::Rgb(r, g, b) => {
            let _ = write!(snapshot, ";48;2;{r};{g};{b}");
        }
    }

    snapshot.push('m');
}

pub(crate) struct LogReaderHandle {
    cancellation: PtyCancellation,
}

impl std::fmt::Debug for LogReaderHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LogReaderHandle")
            .finish_non_exhaustive()
    }
}

impl LogReaderHandle {
    pub(super) fn cancel(&self) {
        self.cancellation.cancel();
    }
}

impl Drop for LogReaderHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
fn active_log_readers() -> &'static Mutex<std::collections::HashSet<(ServiceID, RunId)>> {
    static ACTIVE: std::sync::OnceLock<Mutex<std::collections::HashSet<(ServiceID, RunId)>>> =
        std::sync::OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

// Only the Unix-gated scheduler tests query this, so gate it to `unix` as well; otherwise the
// Windows test build compiles it with no callers and flags it as dead code.
#[cfg(all(test, unix))]
pub(super) fn log_reader_active(service_id: &ServiceID, run_id: RunId) -> bool {
    active_log_readers()
        .lock()
        .contains(&(service_id.clone(), run_id))
}

#[cfg(test)]
struct ActiveLogReaderGuard {
    service_id: ServiceID,
    run_id: RunId,
}

#[cfg(test)]
impl ActiveLogReaderGuard {
    fn new(service_id: ServiceID, run_id: RunId) -> Self {
        active_log_readers()
            .lock()
            .insert((service_id.clone(), run_id));
        Self { service_id, run_id }
    }
}

#[cfg(test)]
impl Drop for ActiveLogReaderGuard {
    fn drop(&mut self) {
        active_log_readers()
            .lock()
            .remove(&(self.service_id.clone(), self.run_id));
    }
}

struct LogReaderArgs {
    service_id: ServiceID,
    run_id: RunId,
    sink: RunSink,
    reader: PtyOutputReader,
    write_queue: SharedPtyWriteQueue,
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
    pty_rows: u16,
    pty_cols: u16,
    pty_size: Arc<AtomicU32>,
    mode: SharedTermMode,
}

struct LogReaderFinishedGuard<'a> {
    events_tx: &'a mpsc::UnboundedSender<ProcessEvent>,
    service_id: &'a ServiceID,
    run_id: RunId,
}

impl Drop for LogReaderFinishedGuard<'_> {
    fn drop(&mut self) {
        // A scheduler that is gone keeps no reservation.
        let _ = self.events_tx.send(ProcessEvent::LogReaderFinished {
            service_id: self.service_id.clone(),
            run_id: self.run_id,
        });
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the PTY reader thread owns the terminal emulator and what it captured in one loop"
)]
fn spawn_log_reader_thread(args: LogReaderArgs) {
    thread::spawn(move || {
        #[derive(Clone)]
        struct PtyEventProxy {
            write_queue: SharedPtyWriteQueue,
            pty_size: Arc<AtomicU32>,
        }

        impl EventListener for PtyEventProxy {
            fn send_event(&self, event: AlacrittyEvent) {
                let text = match event {
                    AlacrittyEvent::PtyWrite(text) => Some(text),
                    AlacrittyEvent::TextAreaSizeRequest(formatter) => {
                        let size = self.pty_size.load(Ordering::Relaxed);
                        if size == 0 {
                            return;
                        }
                        let rows = (size >> 16) as u16;
                        let cols = (size & 0xffff) as u16;
                        Some(formatter(WindowSize {
                            num_lines: rows,
                            num_cols: cols,
                            cell_width: 0,
                            cell_height: 0,
                        }))
                    }
                    _ => None,
                };

                let Some(text) = text else {
                    return;
                };

                // Queue access is best-effort because this callback runs on the reader thread.
                // Contention or saturation drops the whole reply before any bytes are written.
                let Some(write_queue) = self.write_queue.try_lock() else {
                    return;
                };
                let Some(write_queue) = write_queue.as_ref() else {
                    return;
                };
                let _ = write_queue.try_send(PtyWrite::TerminalResponse(text.into_bytes()));
            }
        }

        fn emit_snapshot(term: &Term<PtyEventProxy>, id: u64, sink: &RunSink) {
            let _rows = term.screen_lines();
            let cols = term.columns();
            let content = term.renderable_content();

            let mut snapshot = String::new();
            let mut cur_style = DEFAULT_CELL_STYLE;
            let mut skip_next_wide = false;

            for indexed in content.display_iter {
                let cell = indexed.cell;
                let point = indexed.point;

                if point.column.0 == 0 {
                    if !snapshot.is_empty() {
                        snapshot.push('\n');
                    }
                    cur_style = DEFAULT_CELL_STYLE;
                    push_sgr(&mut snapshot, cur_style);
                    skip_next_wide = false;
                }

                if skip_next_wide {
                    skip_next_wide = false;
                    if cell
                        .flags
                        .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                    {
                        continue;
                    }
                }

                if cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                {
                    continue;
                }

                let style = cell_style(cell, content.colors);
                if style != cur_style {
                    cur_style = style;
                    push_sgr(&mut snapshot, cur_style);
                }

                let mut c = cell.c;
                if cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::HIDDEN)
                {
                    c = ' ';
                }
                snapshot.push(c);

                if let Some(zero_width) = cell.zerowidth() {
                    for &c in zero_width {
                        snapshot.push(c);
                    }
                }

                if cell
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR)
                    && point.column.0 + 1 < cols
                {
                    skip_next_wide = true;
                }
            }

            sink.append_log(
                OutputStream::Stdout,
                LogUpdateKind::LiveSnapshot { id },
                snapshot,
            );
        }

        let LogReaderArgs {
            service_id,
            run_id,
            sink,
            reader,
            write_queue,
            events_tx,
            pty_rows,
            pty_cols,
            pty_size,
            mode,
        } = args;

        // The scheduler reserves this run ID until acknowledgement, so every thread exit path must
        // send one, including I/O errors and unwinding.
        let _finished = LogReaderFinishedGuard {
            events_tx: &events_tx,
            service_id: &service_id,
            run_id,
        };
        #[cfg(test)]
        let _active_reader = ActiveLogReaderGuard::new(service_id.clone(), run_id);

        let mut reader = reader;
        let mut buf = [0u8; PTY_READ_BYTES];
        let mut line = OpenLine::default();
        let mut scratch: Vec<u8> = Vec::new();
        let mut filter = AnsiFilter::new();
        let proxy = PtyEventProxy {
            write_queue,
            pty_size: pty_size.clone(),
        };
        let size = TermSize {
            columns: usize::from(pty_cols),
            screen_lines: usize::from(pty_rows),
        };
        let config = AlacrittyConfig {
            scrolling_history: 0,
            ..AlacrittyConfig::default()
        };
        let mut term: Term<PtyEventProxy> = Term::new(config, &size, proxy);
        let mut processor: ansi::Processor<ansi::StdSyncHandler> = ansi::Processor::default();
        let mut snapshot_mode = false;
        // Each stay on the alternate screen is one live screen.
        let mut snapshot_id = 0u64;
        let mut last_snapshot_at: Option<Instant> = None;
        // Whether the live screen changed since its last capture.
        let mut dirty = false;
        let mut last_size = 0u32;
        let mut last_alt_screen = false;
        // Tracks a pending CR so a following LF (i.e. a \r\n pair) does not emit a second,
        // spurious blank record after the \r already flushed the line.
        let mut prev_was_cr = false;
        // A CR seen at column 0 (empty line buffer) is ambiguous one byte early: an LF next makes
        // it the CRLF of a blank line, while content, EOF, or nothing makes it a cursor no-op that
        // must produce no record. Defer the blank until the next byte decides. BSD/macOS tty
        // drivers re-emit a CR around an ONLCR-expanded `\r\n` when output-queue backpressure
        // splits the write, so undeferred CRs inject spurious blank records under load.
        let mut pending_cr_blank = false;

        loop {
            let size = pty_size.load(Ordering::Relaxed);
            if size != 0 && size != last_size {
                last_size = size;
                let rows = (size >> 16) as u16;
                let cols = (size & 0xffff) as u16;
                term.resize(TermSize {
                    columns: usize::from(cols),
                    screen_lines: usize::from(rows),
                });
                dirty |= snapshot_mode;
            }

            // Show what the log does not show yet once it is due, else wait for output until then
            let now = Instant::now();
            let due = if snapshot_mode {
                dirty.then(|| last_snapshot_at.map_or(now, |last| last + LIVE_UPDATE_INTERVAL))
            } else {
                line.news_since.map(|since| since + LIVE_UPDATE_INTERVAL)
            };
            let wait = due.map(|due| due.saturating_duration_since(now));
            if wait == Some(Duration::ZERO) {
                if snapshot_mode {
                    emit_snapshot(&term, snapshot_id, &sink);
                    last_snapshot_at = Some(now);
                    dirty = false;
                } else {
                    line.show(&sink);
                }
                continue;
            }

            let n = match reader.read(&mut buf, wait) {
                Ok(PtyRead::Output(n)) => n.get(),
                Ok(PtyRead::Quiet) => continue,
                Ok(PtyRead::Ended) => break,
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        %service_id,
                        run_id = run_id.get(),
                        "failed to read service pty"
                    );
                    break;
                }
            };

            let Some(chunk) = buf.get(..n) else {
                continue;
            };

            for &b in chunk {
                let line_break_is_visible = !snapshot_mode && filter.captures_line_break();
                match b {
                    // \r and \n both terminate a line. A \r\n pair is coalesced (the \r flushes,
                    // the trailing \n is swallowed) so it produces one record, while a lone \n
                    // still flushes — preserving intentional blank lines.
                    //
                    // Records mirror what a terminal displays: a \r that arrives at column 0
                    // (empty line buffer) is a cursor no-op, not a line ending. It becomes a blank
                    // record only when an LF completes it (`pending_cr_blank`); content or EOF
                    // after it produces nothing. This absorbs the duplicated CR that BSD/macOS tty
                    // drivers emit around an ONLCR-expanded `\r\n` under load — whichever side of
                    // the pair the duplicate lands on — while keeping genuine blank lines intact.
                    b'\r' if line_break_is_visible => {
                        if line.bytes.is_empty() {
                            // Successive CRs collapse: after a CR the cursor is already at
                            // column 0, so returning it again cannot open another record.
                            if !prev_was_cr {
                                pending_cr_blank = true;
                            }
                        } else {
                            line.finish(&sink);
                        }
                        prev_was_cr = true;
                    }
                    b'\n' if line_break_is_visible => {
                        if pending_cr_blank || !prev_was_cr {
                            line.finish(&sink);
                        }
                        pending_cr_blank = false;
                        prev_was_cr = false;
                    }
                    _ => {
                        pending_cr_blank = false;
                        prev_was_cr = false;
                        if snapshot_mode {
                            scratch.clear();
                            let _ = filter.push(b, &mut scratch);
                        } else {
                            let boundary = filter.push(b, &mut line.bytes);
                            if boundary {
                                line.break_off(&sink);
                            }
                        }

                        if !snapshot_mode && line.bytes.len() >= PTY_LOG_LINE_MAX_BYTES {
                            line.break_at_limit(&sink);
                        }
                    }
                }

                // Consume the byte in the mode that was active when its control sequence began.
                // The final byte of an alt-screen transition completes that sequence; switching
                // capture first would strand the line-mode ANSI filter in its intermediate state.
                processor.advance(&mut term, std::slice::from_ref(&b));
                mode.store(term.mode().bits(), Ordering::Relaxed);
                let alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
                if alt_screen != last_alt_screen {
                    last_alt_screen = alt_screen;
                    snapshot_id = snapshot_id.wrapping_add(1);
                    snapshot_mode = alt_screen;
                    dirty = alt_screen;
                    if alt_screen && !line.bytes.is_empty() {
                        line.finish(&sink);
                    } else {
                        line = OpenLine::default();
                    }
                    // The mode switch ends the current line record, so a CR seen before the flip
                    // must not carry over and swallow the next newline once line mode resumes.
                    prev_was_cr = false;
                    pending_cr_blank = false;
                }
                if snapshot_mode {
                    dirty = true;
                }
            }

            line.note_news();
        }

        if snapshot_mode {
            if dirty {
                emit_snapshot(&term, snapshot_id, &sink);
            }
        } else if shows_text(&line.bytes) {
            line.break_off(&sink);
        }
    });
}

/// What happened to a run's child.
#[derive(Debug)]
enum ChildEvent {
    /// The owner of the run's processes reported: the shim of a contained run whether it started
    /// the command, and a shim that owns the cleanup, or a direct child's owner, how the service
    /// and the cleanup went on.
    Reported(std::io::Result<crate::containment::Report>),
    /// A direct child's owner force-killed its process tree, which hangs the terminal up a little
    /// later should the child still be there.
    ForceKilled,
    /// The child exited with this exit code and was reaped, or, for a direct child, its owner
    /// ended.
    Exited(i32),
}

/// What a launch spawns on its PTY.
struct Spawn<'a> {
    program: &'a OsStr,
    args: Vec<OsString>,
    working_dir: &'a std::path::Path,
    env: Vec<(OsString, OsString)>,
    /// What a contained launch, whose shim the spawn starts, needs besides the command.
    contained: Option<Contained>,
    /// The locked fence of the resource the run needs.
    fence: Option<std::fs::File>,
    /// The cleanup of a direct launch, which the child's owner runs.
    cleanup: Option<crate::cleanup::Cleanup>,
    service_id: &'a ServiceID,
    run_id: RunId,
}

/// What a contained launch's spawn needs besides the command.
struct Contained {
    /// The shim's end of the launch's channel.
    start: crate::containment::PendingStart,
    /// What the run registered with the runtime for the wait for the shim's exit.
    registrations: Registrations,
}

/// A process a launch spawned.
struct SpawnedChild {
    /// The run's task's handle on the process.
    child: RunChild,
    /// The owner of a direct launch's process, which stays on the launch's thread.
    owner: Option<Owner>,
}

/// How the service's shim stops its processes.
fn stop_policy(service: &Service) -> crate::containment::StopPolicy {
    crate::containment::StopPolicy {
        signal: service.spec.stop_signal,
        grace: service.spec.stop_grace_period,
    }
}

#[cfg(all(test, unix))]
impl PtyHandles {
    /// Handles whose writer has stopped, for unit tests that need a started run without a
    /// terminal.
    pub(in crate::scheduler) fn test_dummy() -> Self {
        Self {
            write_queue: Arc::new(Mutex::new(None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn log_reader_finished_guard_reports_completion_on_drop() {
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let service_id = "svc".to_string();
        let run_id = RunId::new(7);

        {
            let _finished = LogReaderFinishedGuard {
                events_tx: &events_tx,
                service_id: &service_id,
                run_id,
            };
        }

        assert_matches!(
            events_rx.blocking_recv(),
            Some(ProcessEvent::LogReaderFinished {
                service_id: finished_service_id,
                run_id: finished_run_id,
            }) if finished_service_id == service_id && finished_run_id == run_id
        );
    }

    #[test]
    fn ansi_filter_recovers_from_unterminated_string_sequences() {
        for introducer in *b"]P^_" {
            let mut filter = AnsiFilter::new();
            let mut output = Vec::new();
            for byte in [0x1b, introducer]
                .into_iter()
                .chain(std::iter::repeat_n(
                    b'x',
                    ANSI_SEQUENCE_PAYLOAD_MAX_BYTES + 1,
                ))
                .chain(*b"visible")
            {
                let _ = filter.push(byte, &mut output);
            }
            assert_eq!(output, b"visible");
        }
    }

    /// Every cursor key of a batch changes its form, and no other key does.
    #[test]
    fn application_cursor_keys_leave_other_keys_alone() {
        let mut keys = b"\x1b[Ax\x1b[H\x1b[1;5C\x1b[3~".to_vec();
        use_application_cursor_keys(&mut keys);
        assert_eq!(
            String::from_utf8_lossy(&keys),
            "\x1bOAx\x1bOH\x1b[1;5C\x1b[3~"
        );
    }

    /// Colors and spaces alone, such as a reset after the last line, are no unfinished line.
    #[test]
    fn colors_and_spaces_show_no_text() {
        for (line, shows) in [
            ("", false),
            ("  \t", false),
            ("\x1b[0m", false),
            ("\x1b[1;38;5;2m \x1b[0m", false),
            ("\x1b[32m>\x1b[0m ", true),
            ("password: ", true),
        ] {
            assert_eq!(shows_text(line.as_bytes()), shows, "{line:?}");
        }
    }

    #[test]
    fn ansi_filter_recognizes_string_terminators_across_reads() {
        let mut filter = AnsiFilter::new();
        let mut output = Vec::new();
        for byte in b"\x1b]title\x1b" {
            let _ = filter.push(*byte, &mut output);
        }
        for byte in b"\\visible" {
            let _ = filter.push(*byte, &mut output);
        }

        assert_eq!(output, b"visible");

        // `✅` holds the byte 0x9c, the 8-bit terminator, and ends no title.
        let mut filter = AnsiFilter::new();
        let mut output = Vec::new();
        for byte in "\x1b]0;✅ build ok\x07visible".bytes() {
            let _ = filter.push(byte, &mut output);
        }
        assert_eq!(output, b"visible");

        let mut filter = AnsiFilter::new();
        let mut output = Vec::new();
        for byte in b"\x1b]"
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'x', ANSI_SEQUENCE_PAYLOAD_MAX_BYTES))
            .chain(*b"\x1b\\visible")
        {
            let _ = filter.push(byte, &mut output);
        }
        assert_eq!(output, b"visible");
    }
}
