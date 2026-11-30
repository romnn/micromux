use super::{LogUpdateKind, OutputStream, ProcessEvent, RunId, ServiceID, input::PreparedPtyInput};
use crate::{health_check, model::RunSink, service::Service};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

/// Why a run's launch failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("service command is empty")]
    EmptyCommand,
    #[error("the service did not start within {0:?}")]
    TimedOut(Duration),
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
    LeaderIdentity, ProcessJob, ProcessTarget, PtyCancellation, PtyOutputReader, SpawnedChild,
    WriterEndpoint, open_pty_writer,
};

const ALT_SCREEN_MAX_UPDATES_PER_SEC: u32 = 4;
const PTY_LOG_LINE_MAX_BYTES: usize = 16 * 1024;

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

/// Bounds queued write batches when a service stops consuming input.
const PTY_WRITE_QUEUE_CAPACITY: usize = 64;

/// How long output may drain after escalation before the PTY is closed.
///
/// The delay preserves normal tail output while bounding how long an escaped session can retain the
/// slave side and prevent the original child from being reaped.
pub(super) const PTY_HANGUP_AFTER_ESCALATION: Duration = Duration::from_secs(2);
/// Maximum time allowed for an active healthcheck task to finish after its service exits.
pub(super) const HEALTH_TASK_STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// How long termination waits inline before continuing lifecycle notification independently.
const TERMINATION_EVENT_NOTIFY_TIMEOUT: Duration = Duration::from_millis(100);

type SharedPtyMaster = Arc<Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>>;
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
    events_tx: mpsc::Sender<ProcessEvent>,
    cancellation: PtyCancellation,
    endpoint: WriterEndpoint,
}

#[derive(Debug)]
enum PtyWrite {
    Input(PreparedPtyInput),
    TerminalResponse(Vec<u8>),
}

pub(super) struct PtyHandles {
    master: SharedPtyMaster,
    write_queue: SharedPtyWriteQueue,
    size: Arc<AtomicU32>,
}

/// A teardown capability for disconnecting every PTY endpoint associated with one run.
struct PtyShutdown {
    master: SharedPtyMaster,
    write_queue: SharedPtyWriteQueue,
    reader_cancellation: PtyCancellation,
    writer_cancellation: PtyCancellation,
}

/// A run whose process started, as its task hands it to the scheduler.
pub(crate) struct StartedPty {
    /// Pid of the spawned child, when the pty backend reports one. A missing pid must never fail
    /// the start — it only degrades the runtime-identity snapshot.
    pub(super) pid: Option<u32>,
    /// When the run's task saw the process start, so the run's uptime does not depend on when the
    /// scheduler handles the start.
    pub(super) since: tokio::time::Instant,
    pub(super) handles: PtyHandles,
    pub(super) log_reader: LogReaderHandle,
}

impl std::fmt::Debug for StartedPty {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StartedPty")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

/// What the task of a run that the scheduler admitted needs to launch it.
#[derive(Clone)]
pub(super) struct LaunchParams {
    pub(super) service: Service,
    pub(super) run_id: RunId,
    pub(super) sink: RunSink,
    pub(super) events_tx: mpsc::Sender<ProcessEvent>,
    pub(super) shutdown: CancellationToken,
    pub(super) terminate: CancellationToken,
    pub(super) pty_size: portable_pty::PtySize,
    /// The session's reservations, for a service that needs a resource.
    ///
    /// The run locks the resource's fence before the spawn and holds it for the whole run: the
    /// run's shim locks it by path too, and its cleanup gets the locked descriptor.
    pub(super) resources: Option<crate::session::ResourceStore>,
}

impl PtyHandles {
    fn new(
        service_id: ServiceID,
        run_id: RunId,
        events_tx: mpsc::Sender<ProcessEvent>,
        master: Box<dyn portable_pty::MasterPty + Send>,
        writer: Box<dyn Write + Send>,
        size: Arc<AtomicU32>,
        log_reader: &LogReaderHandle,
    ) -> Result<(Self, PtyShutdown), Error> {
        let (endpoint, writer_cancellation) = WriterEndpoint::new(master.as_ref(), writer)?;

        let master = Arc::new(Mutex::new(Some(master)));
        let (writer_tx, writer_rx) = std_mpsc::sync_channel(PTY_WRITE_QUEUE_CAPACITY);
        let write_queue = Arc::new(Mutex::new(Some(writer_tx)));
        spawn_pty_writer_thread(
            PtyWriter {
                service_id,
                run_id,
                events_tx,
                cancellation: writer_cancellation.clone(),
                endpoint,
            },
            writer_rx,
        );
        let shutdown = PtyShutdown {
            master: master.clone(),
            write_queue: write_queue.clone(),
            reader_cancellation: log_reader.cancellation.clone(),
            writer_cancellation,
        };
        Ok((
            Self {
                master,
                write_queue,
                size,
            },
            shutdown,
        ))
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

    pub(super) fn resize(&self, service_id: &ServiceID, size: portable_pty::PtySize) {
        let packed = (u32::from(size.rows) << 16) | u32::from(size.cols);
        self.size.store(packed, Ordering::Relaxed);

        let master = self.master.lock();
        let Some(master) = master.as_ref() else {
            return;
        };
        if let Err(err) = master.resize(size) {
            tracing::warn!(?err, service_id, "failed to resize pty");
        }
    }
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
                    let (data, kind, permit) = input.into_parts();
                    let result = self.write_input(&data);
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
                        // Never wait for scheduler capacity while this thread owns the PTY writer.
                        // Teardown depends on the endpoint being dropped even if the event channel
                        // is saturated; the warning above remains as the diagnostic fallback.
                        let _ = self.events_tx.try_send(ProcessEvent::InputDropped {
                            service_id: self.service_id.clone(),
                            run_id: self.run_id,
                            input_kind: kind.as_str(),
                            reason: format!("PTY write stopped before the complete payload: {err}"),
                        });
                    }
                    // Keep the reservation until the payload allocation is gone, so neither
                    // retained-input budget undercounts live bytes.
                    drop(data);
                    drop(permit);
                }
                PtyWrite::TerminalResponse(data) => {
                    let _ = self.write_terminal_response(&data);
                }
            }
        }
    }
}

fn spawn_pty_writer_thread(writer: PtyWriter, receiver: std_mpsc::Receiver<PtyWrite>) {
    thread::spawn(move || writer.run(&receiver));
}

impl PtyShutdown {
    fn close(self) {
        // The Unix reader and writer workers own duplicated master descriptors, so the slave
        // remains connected until both workers release them.
        //
        // Wake the workers before disconnecting the queue and interactive master.
        //
        // Other platforms cannot interrupt an in-flight portable-pty read or write.
        //
        // Cancellation prevents later queued writes, while endpoint release still depends on the
        // active call returning.
        self.reader_cancellation.cancel();
        self.writer_cancellation.cancel();
        self.write_queue.lock().take();
        self.master.lock().take();
    }
}

impl Drop for PtyShutdown {
    fn drop(&mut self) {
        // Preserve the output reader for post-exit drain, but request writer cancellation as soon
        // as the run's task relinquishes the run.
        //
        // On Unix, this also wakes a terminal response waiting on backpressure without a deadline,
        // preventing it from retaining its master descriptor.
        self.writer_cancellation.cancel();
    }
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
        .entry("TERM".to_string())
        .or_insert_with(|| "xterm-256color".to_string());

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
        if b == 0x9c {
            self.finish_string();
            return;
        }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotDecision {
    Emit,
    Warn,
    Drop,
}

#[derive(Debug)]
struct RateLimit {
    alt_screen: bool,
    window_start: Instant,
    sent_in_window: u32,
    warned_in_window: bool,
    snapshot_id: u64,
}

impl RateLimit {
    fn new() -> Self {
        Self {
            alt_screen: false,
            window_start: Instant::now(),
            sent_in_window: 0,
            warned_in_window: false,
            snapshot_id: 0,
        }
    }

    fn set_alt_screen(&mut self, alt_screen: bool) {
        self.alt_screen = alt_screen;
        self.window_start = Instant::now();
        self.sent_in_window = 0;
        self.warned_in_window = false;
        self.snapshot_id = self.snapshot_id.wrapping_add(1).max(1);
    }

    const fn snapshot_id(&self) -> u64 {
        self.snapshot_id
    }

    fn snapshot_decision(&mut self, force: bool, now: Instant) -> SnapshotDecision {
        // `force` bypasses the rate limiter so the program's final frame at EOF is never
        // dropped just because the current window's update budget was already spent.
        if !self.alt_screen || force {
            return SnapshotDecision::Emit;
        }

        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.sent_in_window = 0;
            self.warned_in_window = false;
        }

        if self.sent_in_window < ALT_SCREEN_MAX_UPDATES_PER_SEC {
            return SnapshotDecision::Emit;
        }

        if self.warned_in_window {
            SnapshotDecision::Drop
        } else {
            self.warned_in_window = true;
            SnapshotDecision::Warn
        }
    }

    fn record_snapshot_sent(&mut self) {
        if self.alt_screen {
            self.sent_in_window = self.sent_in_window.saturating_add(1);
        }
    }
}

pub(super) struct LogReaderHandle {
    cancellation: PtyCancellation,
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
    events_tx: mpsc::Sender<ProcessEvent>,
    pty_rows: u16,
    pty_cols: u16,
    pty_size: Arc<AtomicU32>,
}

struct LogReaderFinishedGuard<'a> {
    events_tx: &'a mpsc::Sender<ProcessEvent>,
    service_id: &'a ServiceID,
    run_id: RunId,
}

impl Drop for LogReaderFinishedGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .events_tx
            .blocking_send(ProcessEvent::LogReaderFinished {
                service_id: self.service_id.clone(),
                run_id: self.run_id,
            });
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the PTY reader thread owns the terminal emulator and rate-limit state in one loop"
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

        fn emit_snapshot(
            term: &Term<PtyEventProxy>,
            rate: &mut RateLimit,
            sink: &RunSink,
            force: bool,
        ) {
            match rate.snapshot_decision(force, Instant::now()) {
                SnapshotDecision::Emit => {}
                SnapshotDecision::Warn => {
                    sink.append_log(
                        OutputStream::Stdout,
                        LogUpdateKind::Append,
                        "[micromux] interactive output rate-limited".to_string(),
                    );
                    return;
                }
                SnapshotDecision::Drop => return,
            }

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
                LogUpdateKind::LiveSnapshot {
                    id: rate.snapshot_id(),
                },
                snapshot,
            );
            rate.record_snapshot_sent();
        }

        fn flush(line: &mut Vec<u8>, sink: &RunSink) {
            if line.is_empty() {
                return;
            }
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            while matches!(line.last(), Some(b' ')) {
                line.pop();
            }
            if line.is_empty() {
                return;
            }

            let s = String::from_utf8_lossy(line).to_string();
            sink.append_log(OutputStream::Stdout, LogUpdateKind::Append, s);
            line.clear();
        }

        fn flush_bounded(line: &mut Vec<u8>, sink: &RunSink) {
            let split = bounded_line_split(line);
            let suffix = line.split_off(split);
            flush(line, sink);
            *line = suffix;
        }

        /// Emit a complete newline-terminated record, preserving blank/whitespace-only lines.
        ///
        /// Unlike [`flush`] (used for partial lines at EOF / the 16 KiB overflow guard), this
        /// emits the record even when empty so intentional blank lines are not silently dropped.
        /// `line` never contains the terminating newline bytes themselves.
        fn flush_record(line: &mut Vec<u8>, sink: &RunSink) {
            let s = String::from_utf8_lossy(line).to_string();
            sink.append_log(OutputStream::Stdout, LogUpdateKind::Append, s);
            line.clear();
        }

        fn finish_stream(
            snapshot_mode: bool,
            term: &Term<PtyEventProxy>,
            rate: &mut RateLimit,
            sink: &RunSink,
            line: &mut Vec<u8>,
        ) {
            if snapshot_mode {
                emit_snapshot(term, rate, sink, true);
            } else {
                flush(line, sink);
            }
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
        let mut buf = [0u8; 4096];
        let mut line: Vec<u8> = Vec::new();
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
        let mut last_snapshot_at: Option<Instant> = None;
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

        let mut rate = RateLimit::new();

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
                dirty = true;
            }

            let n = match reader.read(&mut buf) {
                Ok(Some(n)) => n.get(),
                Ok(None) => break,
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
                        if line.is_empty() {
                            // Successive CRs collapse: after a CR the cursor is already at
                            // column 0, so returning it again cannot open another record.
                            if !prev_was_cr {
                                pending_cr_blank = true;
                            }
                        } else {
                            flush_record(&mut line, &sink);
                        }
                        prev_was_cr = true;
                    }
                    b'\n' if line_break_is_visible => {
                        if pending_cr_blank || !prev_was_cr {
                            flush_record(&mut line, &sink);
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
                            let boundary = filter.push(b, &mut line);
                            if boundary {
                                flush(&mut line, &sink);
                            }
                        }

                        if !snapshot_mode && line.len() >= PTY_LOG_LINE_MAX_BYTES {
                            flush_bounded(&mut line, &sink);
                        }
                    }
                }

                // Consume the byte in the mode that was active when its control sequence began.
                // The final byte of an alt-screen transition completes that sequence; switching
                // capture first would strand the line-mode ANSI filter in its intermediate state.
                processor.advance(&mut term, std::slice::from_ref(&b));
                let alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
                if alt_screen != last_alt_screen {
                    last_alt_screen = alt_screen;
                    rate.set_alt_screen(alt_screen);
                    snapshot_mode = alt_screen;
                    dirty = alt_screen;
                    if alt_screen && !line.is_empty() {
                        flush_record(&mut line, &sink);
                    } else {
                        line.clear();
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

            if snapshot_mode {
                let interval = Duration::from_millis(250);
                let now = Instant::now();
                let due = last_snapshot_at.is_none_or(|t| now.duration_since(t) >= interval);
                if dirty && due {
                    emit_snapshot(&term, &mut rate, &sink, false);
                    last_snapshot_at = Some(now);
                    dirty = false;
                }
            }
        }
        finish_stream(snapshot_mode, &term, &mut rate, &sink, &mut line);
    });
}

/// The wait for a run's process to exit.
type ExitWait = Pin<Box<dyn Future<Output = io::Result<portable_pty::ExitStatus>> + Send>>;

struct TerminationTaskArgs {
    service_id: ServiceID,
    run_id: RunId,
    events_tx: mpsc::Sender<ProcessEvent>,
    shutdown: CancellationToken,
    terminate: CancellationToken,
    /// The process tree the stop targets.
    process: ProcessTarget,
    pid: Option<u32>,
    stop_signal: crate::spec::StopSignal,
    /// A contained run's channel to its shim, which owns the stop.
    shim: Option<crate::containment::StopHandle>,
    pty_shutdown: PtyShutdown,
    exit: ExitWait,
    health_task: Option<tokio::task::JoinHandle<()>>,
    /// The service's cleanup, which runs once the process exited.
    cleanup: Option<crate::cleanup::CleanupTask>,
    /// The locked fence of a run without a cleanup, held until the run exited; a run with a
    /// cleanup hands it to the cleanup instead.
    fence: Option<std::fs::File>,
    process_job: ProcessJob,
}

#[derive(Clone, Copy)]
struct TerminationTiming {
    force_kill_after: Duration,
    pty_hangup_after: Duration,
}

struct TerminationStart {
    kill_deadline: Option<tokio::time::Instant>,
    escalated: bool,
    pending_notification: Option<tokio::task::JoinHandle<()>>,
}

struct TerminationTarget {
    /// The spawned process tree, which the supervisor stops itself unless a shim does.
    process: ProcessTarget,
    /// A contained run's channel to its shim, which sends the stop signal and sweeps the
    /// descendants itself; the supervisor only force-kills a shim that overstays the stop.
    ///
    /// Held until the termination ends, since the shim takes a closed channel for the
    /// supervisor's death.
    shim: Option<crate::containment::StopHandle>,
}

impl TerminationTarget {
    async fn request(
        &mut self,
        events_tx: &mpsc::Sender<ProcessEvent>,
        service_id: &ServiceID,
        run_id: RunId,
        force_kill_after: Duration,
        stop_signal: crate::spec::StopSignal,
    ) -> TerminationStart {
        self.process.log_stop(service_id, stop_signal);

        let kill_deadline = if let Some(shim) = &self.shim {
            /// How long a shim may take past the grace period to kill what is left and exit,
            /// which takes it milliseconds, before it is force-killed itself.
            const SHIM_STOP_MARGIN: Duration = Duration::from_secs(5);

            shim.request_stop();
            let now = tokio::time::Instant::now();
            Some(
                now.checked_add(force_kill_after + SHIM_STOP_MARGIN)
                    .unwrap_or(now),
            )
        } else {
            self.process.stop(force_kill_after, stop_signal).await
        };
        // A stop without a force-kill deadline was forceful already.
        let escalated = kill_deadline.is_none();

        // Signal delivery establishes the stop deadline. If notification outlives the short inline
        // wait, finish it independently so escalation continues while `Killed` remains ordered
        // before `Exited`.
        let killed = || ProcessEvent::Killed {
            service_id: service_id.clone(),
            run_id,
        };
        let pending_notification =
            if tokio::time::timeout(TERMINATION_EVENT_NOTIFY_TIMEOUT, events_tx.send(killed()))
                .await
                .is_err()
            {
                let events_tx = events_tx.clone();
                let event = killed();
                Some(tokio::spawn(async move {
                    let _ = events_tx.send(event).await;
                }))
            } else {
                None
            };
        TerminationStart {
            kill_deadline,
            escalated,
            pending_notification,
        }
    }
}

fn exit_code_from_wait(
    result: io::Result<portable_pty::ExitStatus>,
    service_id: &ServiceID,
    run_id: RunId,
    pid: Option<u32>,
) -> i32 {
    match result {
        Ok(status) => i32::try_from(status.exit_code()).unwrap_or(i32::MAX),
        Err(err) => {
            tracing::error!(
                ?err,
                ?pid,
                %service_id,
                run_id = run_id.get(),
                "failed to wait for process"
            );
            -1
        }
    }
}

/// Waits until the run is cancelled, by its own stop or the session's.
async fn cancelled(shutdown: &CancellationToken, terminate: &CancellationToken) {
    tokio::select! {
        () = shutdown.cancelled() => {}
        () = terminate.cancelled() => {}
    }
}

async fn stop_health_task(
    service_id: &ServiceID,
    health_task: &mut Option<tokio::task::JoinHandle<()>>,
) {
    if let Some(mut task) = health_task.take()
        && tokio::time::timeout(HEALTH_TASK_STOP_TIMEOUT, &mut task)
            .await
            .is_err()
    {
        tracing::warn!(%service_id, "timed out stopping healthcheck task");
        task.abort();
        let _ = task.await;
    }
}

struct FinishChildExitArgs<'a> {
    exit_code: i32,
    exited_at: tokio::time::Instant,
    service_id: &'a ServiceID,
    run_id: RunId,
    events_tx: &'a mpsc::Sender<ProcessEvent>,
    health_task: &'a mut Option<tokio::task::JoinHandle<()>>,
    pending_killed_notification: Option<tokio::task::JoinHandle<()>>,
    cleanup: Option<crate::cleanup::PreparedCleanup>,
}

/// Publishes the exit event once the child wait completes, after the health task and
/// any pending killed notification wind down and the cleanup ran.
async fn finish_child_exit(args: FinishChildExitArgs<'_>) {
    let FinishChildExitArgs {
        exit_code,
        exited_at,
        service_id,
        run_id,
        events_tx,
        health_task,
        pending_killed_notification,
        cleanup,
    } = args;
    stop_health_task(service_id, health_task).await;
    if let Some(notification) = pending_killed_notification {
        let _ = notification.await;
    }
    let cleanup = match cleanup {
        Some(cleanup) => Some(cleanup.run().await),
        None => None,
    };
    let event = ProcessEvent::Exited {
        service_id: service_id.clone(),
        run_id,
        exit_code,
        exited_at,
        cleanup,
    };
    let _ = events_tx.send(event).await;
}

/// Closes every pty master endpoint when escalation leaves the child unreaped.
///
/// A descendant in another session can retain the slave after process-group
/// escalation; without the hangup the terminal could keep the original child's wait
/// from completing.
fn hangup_unreaped_pty(
    pid: Option<u32>,
    service_id: &ServiceID,
    run_id: RunId,
    pty_shutdown: &mut Option<PtyShutdown>,
) {
    tracing::warn!(
        ?pid,
        %service_id,
        run_id = run_id.get(),
        "termination escalated but the process is still unreaped; closing its pty"
    );
    if let Some(shutdown) = pty_shutdown.take() {
        shutdown.close();
    }
}

/// Supervises a run's spawned process until it was reaped: stops it once the run or the session
/// is cancelled, escalates a stop that overstays its grace, and reports the exit.
#[expect(
    clippy::too_many_lines,
    reason = "the escalation ladder is one state machine; its arms share deadlines and \
              cancellation state that splitting further would have to thread by hand"
)]
async fn supervise(args: TerminationTaskArgs, timing: TerminationTiming) {
    let TerminationTaskArgs {
        service_id,
        run_id,
        events_tx,
        shutdown,
        terminate,
        process,
        pid,
        stop_signal,
        shim,
        pty_shutdown,
        mut exit,
        mut health_task,
        mut cleanup,
        fence,
        process_job: _process_job,
    } = args;

    let mut target = TerminationTarget { process, shim };
    let mut termination_started = false;
    let mut termination_escalated = false;
    let mut kill_deadline: Option<tokio::time::Instant> = None;
    let mut pty_hangup_deadline: Option<tokio::time::Instant> = None;
    let mut pending_killed_notification = None;
    let mut pty_shutdown = Some(pty_shutdown);
    loop {
        tokio::select! {
            biased;
            res = &mut exit => {
                let exited_at = tokio::time::Instant::now();
                terminate.cancel();
                let exit_code = exit_code_from_wait(res, &service_id, run_id, pid);
                // Hand the cleanup to its shim first, so a supervisor that dies during the
                // reap below still leaves the cleanup to run.
                let cleanup = cleanup.take().map(crate::cleanup::CleanupTask::prepare);
                if cleanup.is_some() {
                    let _ = events_tx
                        .send(ProcessEvent::CleanupStarted {
                            service_id: service_id.clone(),
                            run_id,
                            exit_code,
                        })
                        .await;
                }
                // The kill must land before `Exited`: that event frees the scheduler
                // to start a replacement or finish a shutdown drain, and neither may
                // outrun live escapees.
                // A contained run's shim stops its processes itself once it read the stop
                // request, so the supervisor sweeps nothing after it.
                if termination_started && target.shim.is_none() {
                    // On Unix the writer is released before the reap, so the reap's grace
                    // wait cannot pin PTY input meanwhile.
                    if cfg!(unix) {
                        drop(pty_shutdown.take());
                    }
                    target
                        .process
                        .reap_escapees(&service_id, run_id, kill_deadline)
                        .await;
                }
                finish_child_exit(FinishChildExitArgs {
                    exit_code,
                    exited_at,
                    service_id: &service_id,
                    run_id,
                    events_tx: &events_tx,
                    health_task: &mut health_task,
                    pending_killed_notification: pending_killed_notification.take(),
                    cleanup,
                }).await;
                break;
            }
            () = cancelled(&shutdown, &terminate), if !termination_started => {
                let started = target.request(
                    &events_tx,
                    &service_id,
                    run_id,
                    timing.force_kill_after,
                    stop_signal,
                ).await;
                kill_deadline = started.kill_deadline;
                termination_escalated = started.escalated;
                pending_killed_notification = started.pending_notification;
                pty_hangup_deadline = started
                    .escalated
                    .then(|| tokio::time::Instant::now() + timing.pty_hangup_after);
                termination_started = true;
            }
            () = async {
                match kill_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            }, if termination_started && !termination_escalated => {
                target.process.escalate().await;
                termination_escalated = true;
                pty_hangup_deadline =
                    Some(tokio::time::Instant::now() + timing.pty_hangup_after);
            }
            () = async {
                match pty_hangup_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            }, if pty_hangup_deadline.is_some() => {
                hangup_unreaped_pty(pid, &service_id, run_id, &mut pty_shutdown);
                pty_hangup_deadline = None;
            }
        }
    }
    // The run has exited, so the resource's fence may go.
    drop(fence);

    // Best-effort tail: the kills themselves already landed before `Exited`, so a
    // runtime teardown cutting this short loses only the retry rounds and the leak
    // warning.
    target.process.verify_kills(&service_id, run_id).await;
}

/// How long a launch may take, from the run's admission until its process started, before it
/// fails.
///
/// A launch takes milliseconds: the spawn returns once the process exec'd, and a containment shim
/// reports right after it started the command.
/// The bound fails a launch that a slow working directory, fence or exec holds up, while the run
/// still owns whatever that launch starts, and stops and reaps it.
pub(super) const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Starts the task that owns a run from its launch until its process was reaped.
///
/// The task reports the launch with [`ProcessEvent::Launched`], and the run's end with
/// [`ProcessEvent::Exited`], which also closes a run whose launch failed once nothing the launch
/// started is left.
pub(super) fn launch(params: LaunchParams) {
    tokio::spawn(run(params).instrument(tracing::Span::current()));
}

/// A process the launch spawned, with what the run needs to supervise it.
struct Spawned {
    child: SpawnedChild,
    pid: Option<u32>,
    leader: LeaderIdentity,
    terminal: Terminal,
    /// A contained run's channel to its shim, which asks for the stop, before the report too.
    shim: Option<crate::containment::StopHandle>,
    /// The shim's report that it started the command, still to come.
    report: Option<crate::containment::PendingStart>,
    working_dir: crate::service::SpawnWorkingDirectory,
    env_vars: HashMap<String, String>,
    /// The locked fence of the resource the service needs.
    fence: Option<std::fs::File>,
}

/// The run's side of its terminal.
struct Terminal {
    /// What the scheduler writes input through and resizes the terminal with.
    handles: PtyHandles,
    log_reader: LogReaderHandle,
    /// The capture of the output, whose thread starts once the run reported its start, so the
    /// scheduler holds `log_reader` before the capture can report that it finished.
    capture: LogReaderArgs,
    shutdown: PtyShutdown,
}

/// A launch whose process spawned.
struct LaunchedProcess {
    spawned: Spawned,
    process_job: ProcessJob,
    /// The reserved report of the start, for a process that started before the run was
    /// cancelled.
    start: Option<mpsc::OwnedPermit<ProcessEvent>>,
}

/// Launches the run, then supervises its process until it was reaped.
async fn run(params: LaunchParams) {
    // The launch's report takes its room in the scheduler's queue before anything starts, so once
    // a process exists, neither its start nor a failure waits for the scheduler.
    let Ok(notice) = params.events_tx.clone().reserve_owned().await else {
        // The scheduler, and with it the session, is gone.
        return;
    };
    let Some(LaunchedProcess {
        spawned,
        process_job,
        start,
    }) = launch_process(&params, notice).await
    else {
        return;
    };
    let Spawned {
        child,
        pid,
        leader,
        terminal,
        shim,
        working_dir,
        env_vars,
        fence: mut fence_lock,
        ..
    } = spawned;
    let Terminal {
        handles,
        log_reader,
        capture,
        shutdown: pty_shutdown,
    } = terminal;
    let cleanup = params
        .service
        .spec
        .cleanup
        .clone()
        .map(|spec| crate::cleanup::CleanupTask {
            spec,
            run_generation: params.run_id.get(),
            stop_signal: params.service.spec.stop_signal,
            environment: env_vars,
            working_dir: working_dir.clone(),
            sink: params.sink.clone(),
            fence: fence_lock.take(),
        });

    let started_pty = StartedPty {
        pid,
        since: tokio::time::Instant::now(),
        handles,
        log_reader,
    };
    // A run stopped before its start was reported keeps its terminal to itself until the process
    // is gone.
    let mut unreported = None;
    let health_task = if let Some(start) = start {
        start.send(ProcessEvent::Launched {
            service_id: params.service.id.clone(),
            run_id: params.run_id,
            result: Ok(Box::new(started_pty)),
        });
        spawn_log_reader_thread(capture);
        // Probes start once the start was reported, so their results follow it.
        start_health_task(&params, working_dir)
    } else {
        // Its output is drained but never captured: the scheduler holds no reader of the run,
        // which would keep the run's identity reserved until the capture finished.
        drain_output(capture.reader);
        unreported = Some(started_pty);
        None
    };

    let LaunchParams {
        service,
        run_id,
        events_tx,
        shutdown,
        terminate,
        ..
    } = params;
    supervise(
        TerminationTaskArgs {
            service_id: service.id,
            run_id,
            process: child.target(leader),
            exit: child.wait(),
            events_tx,
            shutdown,
            terminate,
            pid,
            stop_signal: service.spec.stop_signal,
            shim,
            pty_shutdown,
            health_task,
            cleanup,
            fence: fence_lock,
            process_job,
        },
        TerminationTiming {
            force_kill_after: service.spec.stop_grace_period,
            pty_hangup_after: PTY_HANGUP_AFTER_ESCALATION,
        },
    )
    .await;
    // Dropping the reader's handle ends the drain.
    drop(unreported);
}

/// Starts the probes of the run's healthcheck, for a service with one.
fn start_health_task(
    params: &LaunchParams,
    working_dir: crate::service::SpawnWorkingDirectory,
) -> Option<tokio::task::JoinHandle<()>> {
    let LaunchParams {
        service,
        run_id,
        sink,
        events_tx,
        shutdown,
        terminate,
        ..
    } = params;
    let health_check = service.spec.healthcheck.clone()?;
    Some(tokio::spawn(health_check::run_loop(
        health_check,
        health_check::RunLoopParams {
            service_id: service.id.clone(),
            run_id: *run_id,
            sink: sink.clone(),
            working_dir: Some(working_dir),
            environment: service.spec.environment.clone().into_iter().collect(),
            events_tx: events_tx.clone(),
            shutdown: shutdown.clone(),
            terminate: terminate.clone(),
            stop: stop_policy(service),
        },
    )))
}

/// Spawns the run's process and waits, until the launch's deadline, for it to start.
///
/// `notice` reports a failure, and comes back with a process that started, to report its start.
/// Returns `None` for a launch that failed, or that its run's cancellation stopped before the
/// spawn, once it reported the run's end and tore down what it spawned.
async fn launch_process(
    params: &LaunchParams,
    notice: mpsc::OwnedPermit<ProcessEvent>,
) -> Option<LaunchedProcess> {
    let LaunchParams {
        service,
        run_id,
        events_tx,
        shutdown,
        terminate,
        ..
    } = params;
    let run_id = *run_id;
    let service_id = &service.id;
    let deadline = tokio::time::sleep(LAUNCH_TIMEOUT);
    tokio::pin!(deadline);
    let failure = |error: Error| ProcessEvent::Launched {
        service_id: service_id.clone(),
        run_id,
        result: Err(error),
    };
    // A failed launch reports the failure at once, and then tears down what it spawned.
    let fail =
        async |notice: mpsc::OwnedPermit<ProcessEvent>, error: Error, spawned: Option<Spawned>| {
            notice.send(failure(error));
            abandon(spawned, events_tx, service_id, run_id).await;
        };

    // The spawn touches the filesystem and returns only once the process exec'd, so it runs on
    // the blocking pool.
    // A launch past its deadline fails at once, while the run still waits for a late process,
    // which it stops and reaps.
    let mut spawning = tokio::task::spawn_blocking({
        let params = params.clone();
        move || spawn(&params)
    });
    let spawned = tokio::select! {
        biased;
        spawned = &mut spawning => spawned,
        () = &mut deadline => {
            notice.send(failure(Error::TimedOut(LAUNCH_TIMEOUT)));
            let late = spawning.await.ok().and_then(Result::ok).flatten();
            abandon(late, events_tx, service_id, run_id).await;
            return None;
        }
    };
    let mut spawned = match spawned
        .map_err(|err| Error::operation("the launch task failed", err))
        .flatten()
    {
        Ok(Some(spawned)) => spawned,
        // A run cancelled before its spawn started nothing, so only its end is reported.
        Ok(None) => {
            abandon(None, events_tx, service_id, run_id).await;
            return None;
        }
        Err(err) => {
            fail(notice, err, None).await;
            return None;
        }
    };
    let process_job = match platform::attach_job(&spawned.child) {
        Ok(process_job) => process_job,
        Err(err) => {
            fail(notice, err, Some(spawned)).await;
            return None;
        }
    };

    match confirm_start(spawned.report.take(), shutdown, terminate, deadline).await {
        Ok(started) => Some(LaunchedProcess {
            spawned,
            process_job,
            start: started.then_some(notice),
        }),
        Err(err) => {
            fail(notice, err, Some(spawned)).await;
            None
        }
    }
}

/// Waits, until `deadline`, for the start of a spawned process, and returns whether it started
/// before the run was cancelled.
///
/// An uncontained process has started once its exec succeeded.
/// A contained one has once its shim started the command, which `report` confirms right after.
/// A report that already arrived decides over a cancellation, so a command the shim failed to start
/// never counts as started, and its cleanup never runs.
/// A run cancelled before the report never reports its start: it asks the shim for the stop at
/// once instead, and a report that comes later is never read.
async fn confirm_start(
    report: Option<crate::containment::PendingStart>,
    shutdown: &CancellationToken,
    terminate: &CancellationToken,
    deadline: Pin<&mut tokio::time::Sleep>,
) -> Result<bool, Error> {
    let Some(report) = report else {
        return Ok(true);
    };
    tokio::select! {
        biased;
        reported = report.wait() => reported
            .map(|()| true)
            .map_err(|err| Error::operation("failed to spawn in pty", err)),
        () = cancelled(shutdown, terminate) => Ok(false),
        () = deadline => Err(Error::TimedOut(LAUNCH_TIMEOUT)),
    }
}

/// The stop a contained run's shim enforces.
fn stop_policy(service: &Service) -> crate::containment::StopPolicy {
    crate::containment::StopPolicy {
        signal: service.spec.stop_signal,
        grace: service.spec.stop_grace_period,
    }
}

/// Spawns the service's process on a new PTY: the blocking part of a launch, since resolving the
/// working directory and locking the fence touch the filesystem, and the spawn returns only once
/// the process exec'd.
///
/// Every step that can fail comes before the spawn, so a failure leaves no process behind.
/// Returns `None` for a run cancelled before the spawn, which then starts nothing.
fn spawn(params: &LaunchParams) -> Result<Option<Spawned>, Error> {
    let LaunchParams {
        service,
        run_id,
        sink,
        events_tx,
        shutdown,
        terminate,
        pty_size,
        resources,
    } = params;
    // A run whose fence cannot be locked does not start.
    let fence = resources
        .as_ref()
        .zip(service.spec.resource.as_deref())
        .map(|(store, resource)| store.lock_fence(resource))
        .transpose()
        .map_err(|err| Error::operation("failed to lock the resource fence", err))?;
    let (fence_path, fence) = fence.map(|fence| (fence.path, fence.lock)).unzip();
    let service_id = &service.id;
    let Some((prog, args)) = service.spec.command.split_first() else {
        return Err(Error::EmptyCommand);
    };
    let working_dir = service
        .spawn_working_directory()
        .map_err(|err| Error::operation("failed to resolve anchored working directory", err))?;
    let program = working_dir.resolve_program(prog);

    let env_vars = env_vars_for_service(service);
    let mut env_keys = env_vars.keys().map(String::as_str).collect::<Vec<_>>();
    env_keys.sort_unstable();
    // Values may contain secrets from env files; log only the key names.
    tracing::info!(
        service_id,
        prog,
        args_count = args.len(),
        ?env_keys,
        "start service"
    );

    // The terminal is connected before the process starts, so nothing that can fail is left
    // once it runs.
    let portable_pty::PtyPair { slave, master } = portable_pty::native_pty_system()
        .openpty(*pty_size)
        .map_err(|err| Error::operation("failed to open pty", err))?;
    let slave = platform::PtySlave::new(slave, master.as_ref())?;
    let terminal = connect_terminal(ConnectTerminal {
        master,
        service_id,
        run_id: *run_id,
        sink,
        events_tx,
        pty_size: *pty_size,
    })?;

    let LaunchCommand {
        program,
        args,
        carriers,
        report,
    } = launch_command(service, &program, args, fence_path.as_deref())?;
    let shim = report
        .as_ref()
        .map(crate::containment::PendingStart::stop_handle)
        .transpose()
        .map_err(|err| Error::operation("failed to spawn in pty", err))?;
    let env = env_vars
        .iter()
        .map(|(name, value)| (OsStr::new(name), OsStr::new(value)))
        .chain(
            carriers
                .iter()
                .map(|(name, value)| (OsStr::new(name), value.as_os_str())),
        );

    // A run cancelled while the steps above held its launch up never starts its process, such as
    // one whose session gave up the resource whose fence the launch waited for.
    if shutdown.is_cancelled() || terminate.is_cancelled() {
        return Ok(None);
    }
    let child = platform::spawn_child(
        &slave,
        program.as_os_str(),
        args,
        working_dir.as_path(),
        env,
        report.as_ref(),
    )?;
    let pid = child.pid();
    let leader = LeaderIdentity::observe(pid, service_id);
    #[cfg(all(test, unix))]
    stalls::wait(&service.id);
    Ok(Some(Spawned {
        child,
        pid,
        leader,
        terminal,
        shim,
        report,
        working_dir,
        env_vars,
        fence,
    }))
}

/// What the PTY's session leader runs.
struct LaunchCommand {
    program: std::path::PathBuf,
    args: Vec<OsString>,
    /// The environment variables that carry the command to its shim.
    carriers: Vec<(String, OsString)>,
    /// The shim's report that it started the command, for a contained launch.
    report: Option<crate::containment::PendingStart>,
}

/// The command that starts `program` with `args`: under containment the shim, which starts the
/// command itself, else the command as it is.
fn launch_command(
    service: &Service,
    program: &std::path::Path,
    args: &[String],
    fence_path: Option<&std::path::Path>,
) -> Result<LaunchCommand, Error> {
    let contained = crate::containment::wrap(
        program,
        args,
        stop_policy(service),
        service.spec.cleanup.as_ref(),
        fence_path,
    )
    .map_err(|err| Error::operation("failed to spawn in pty", err))?;
    Ok(match contained {
        Some(crate::containment::Contained { shim, start }) => LaunchCommand {
            program: shim.program,
            args: shim.args,
            carriers: shim.env,
            report: Some(start),
        },
        None => LaunchCommand {
            program: program.to_path_buf(),
            args: args.iter().map(OsString::from).collect(),
            carriers: Vec::new(),
            report: None,
        },
    })
}

/// Launches that a test holds up in their blocking part right after their spawn, so the process
/// runs while its launch is still stuck, as it does during a slow exec.
#[cfg(all(test, unix))]
pub(super) mod stalls {
    use parking_lot::{Condvar, Mutex};

    static STALLED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static RELEASED: Condvar = Condvar::new();

    /// Holds up every launch of `service_id` until the returned stall is dropped.
    pub(in crate::scheduler) fn stall(service_id: &str) -> Stall {
        STALLED.lock().push(service_id.to_string());
        Stall {
            service_id: service_id.to_string(),
        }
    }

    /// Held-up launches of one service, which go on once it is dropped.
    pub(in crate::scheduler) struct Stall {
        service_id: String,
    }

    impl Drop for Stall {
        fn drop(&mut self) {
            STALLED.lock().retain(|stalled| *stalled != self.service_id);
            RELEASED.notify_all();
        }
    }

    /// Blocks while the launches of `service_id` are held up.
    pub(super) fn wait(service_id: &str) {
        let mut stalled = STALLED.lock();
        while stalled.iter().any(|stalled| stalled == service_id) {
            RELEASED.wait(&mut stalled);
        }
    }
}

/// What [`connect_terminal`] connects.
struct ConnectTerminal<'a> {
    master: Box<dyn portable_pty::MasterPty + Send>,
    service_id: &'a ServiceID,
    run_id: RunId,
    sink: &'a RunSink,
    events_tx: &'a mpsc::Sender<ProcessEvent>,
    pty_size: portable_pty::PtySize,
}

impl Terminal {
    /// Disconnects every endpoint of the terminal, while a thread drains what output is left, see
    /// [`drain_output`].
    fn close(self) {
        let Self {
            capture, shutdown, ..
        } = self;
        drain_output(capture.reader);
        shutdown.close();
    }
}

/// Starts a thread that reads the output of a run whose start the scheduler never recorded, and
/// discards it, until the terminal closes or the reader is cancelled.
///
/// No log records that output, and no completion reports the drain's end, since the scheduler
/// keeps no identity of such a run reserved for them.
/// Meanwhile the process never blocks writing to its terminal, and on Windows, closing the
/// pseudoconsole, which waits until its output was read, completes.
fn drain_output(mut reader: PtyOutputReader) {
    thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(Some(_)) = reader.read(&mut buf) {}
    });
}

/// Starts the thread that writes the run's input to its terminal, and prepares the capture of
/// its output.
/// its output.
fn connect_terminal(params: ConnectTerminal<'_>) -> Result<Terminal, Error> {
    let ConnectTerminal {
        master,
        service_id,
        run_id,
        sink,
        events_tx,
        pty_size,
    } = params;
    let (reader, log_reader) = PtyOutputReader::new(master.as_ref())?;
    let writer = open_pty_writer(master.as_ref())?;
    let size = Arc::new(AtomicU32::new(
        (u32::from(pty_size.rows) << 16) | u32::from(pty_size.cols),
    ));
    let (handles, shutdown) = PtyHandles::new(
        service_id.clone(),
        run_id,
        events_tx.clone(),
        master,
        writer,
        size.clone(),
        &log_reader,
    )?;
    let capture = LogReaderArgs {
        service_id: service_id.clone(),
        run_id,
        sink: sink.clone(),
        reader,
        write_queue: handles.write_queue.clone(),
        events_tx: events_tx.clone(),
        pty_rows: pty_size.rows,
        pty_cols: pty_size.cols,
        pty_size: size,
    };
    Ok(Terminal {
        handles,
        log_reader,
        capture,
        shutdown,
    })
}

/// Ends a run whose launch failed: kills what the launch spawned, if anything, waits until it is
/// gone, and then reports the run's end with the exit code -1 of a failed start.
///
/// The run keeps its slot and the resource it needs until then, so nothing replaces it while its
/// process lives.
async fn abandon(
    spawned: Option<Spawned>,
    events_tx: &mpsc::Sender<ProcessEvent>,
    service_id: &ServiceID,
    run_id: RunId,
) {
    let mut target = None;
    if let Some(spawned) = spawned {
        // What else the launch holds, the shim's channel and the fence among it, goes with
        // `spawned` only once the process is gone.
        let Spawned {
            child,
            pid,
            leader,
            terminal,
            ..
        } = spawned;
        let mut process = child.target(leader);
        process.escalate().await;
        // On macOS an exiting session leader waits until its terminal's output drained, so the
        // terminal goes before the process is reaped.
        terminal.close();
        if let Err(err) = child.wait().await {
            tracing::debug!(
                ?err,
                ?pid,
                %service_id,
                "failed to reap the process of a failed launch"
            );
        }
        target = Some(process);
    }
    let _ = events_tx
        .send(ProcessEvent::Exited {
            service_id: service_id.clone(),
            run_id,
            exit_code: -1,
            exited_at: tokio::time::Instant::now(),
            cleanup: None,
        })
        .await;
    if let Some(mut target) = target {
        target.verify_kills(service_id, run_id).await;
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use color_eyre::eyre;

    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn log_reader_finished_guard_reports_completion_on_drop() {
        let (events_tx, mut events_rx) = mpsc::channel(1);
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

        let mut filter = AnsiFilter::new();
        let mut output = Vec::new();
        for byte in b"\x1b]title\x9cvisible" {
            let _ = filter.push(*byte, &mut output);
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

    #[test]
    fn rate_limit_increments_id_on_alt_screen_transition() {
        let mut rate = RateLimit::new();

        assert_eq!(rate.snapshot_id(), 0);
        rate.set_alt_screen(true);
        assert_eq!(rate.snapshot_id(), 1);
        rate.set_alt_screen(false);
        assert_eq!(rate.snapshot_id(), 2);
    }

    #[test]
    fn rate_limit_window_reset_keeps_snapshot_id() {
        let mut rate = RateLimit::new();
        let start = Instant::now();
        rate.set_alt_screen(true);
        rate.window_start = start;
        let snapshot_id = rate.snapshot_id();

        for _ in 0..ALT_SCREEN_MAX_UPDATES_PER_SEC {
            assert_eq!(rate.snapshot_decision(false, start), SnapshotDecision::Emit);
            rate.record_snapshot_sent();
        }

        assert_eq!(
            rate.snapshot_decision(false, start + Duration::from_secs(1)),
            SnapshotDecision::Emit
        );
        assert_eq!(rate.snapshot_id(), snapshot_id);
    }

    #[test]
    fn rate_limit_warning_keeps_snapshot_id() {
        let mut rate = RateLimit::new();
        let start = Instant::now();
        rate.set_alt_screen(true);
        rate.window_start = start;
        let snapshot_id = rate.snapshot_id();

        for _ in 0..ALT_SCREEN_MAX_UPDATES_PER_SEC {
            assert_eq!(rate.snapshot_decision(false, start), SnapshotDecision::Emit);
            rate.record_snapshot_sent();
        }

        assert_eq!(
            rate.snapshot_decision(false, start + Duration::from_millis(100)),
            SnapshotDecision::Warn
        );
        assert_eq!(rate.snapshot_id(), snapshot_id);
        assert_eq!(
            rate.snapshot_decision(false, start + Duration::from_millis(100)),
            SnapshotDecision::Drop
        );
        assert_eq!(rate.snapshot_id(), snapshot_id);
    }

    /// The parameters of a run's launch of `command`, which reports to `events_tx`.
    fn launch_params(
        command: (&str, &[&str]),
        events_tx: mpsc::Sender<ProcessEvent>,
        terminate: CancellationToken,
    ) -> eyre::Result<LaunchParams> {
        let service = Service::new(
            "svc",
            std::path::Path::new("."),
            crate::test_util::service_config("svc", command),
        )?;
        let services: crate::ServiceMap = [(service.id.clone(), service.clone())]
            .into_iter()
            .collect();
        let (_reader, writer) = crate::model::new(crate::initial_model_entries(&services));
        Ok(LaunchParams {
            sink: writer.run_sink(&service.id, 1),
            service,
            run_id: RunId::new(1),
            events_tx,
            shutdown: CancellationToken::new(),
            terminate,
            pty_size: portable_pty::PtySize::default(),
            resources: None,
        })
    }

    /// A run cancelled while its launch was held up never starts its process.
    #[test]
    fn a_launch_cancelled_before_its_spawn_starts_nothing() -> eyre::Result<()> {
        // The command cannot run, so a spawn the cancellation failed to prevent fails the launch.
        let (events_tx, _events_rx) = mpsc::channel(1);
        let terminate = CancellationToken::new();
        terminate.cancel();
        let params = launch_params(
            ("micromux-definitely-missing-command", &[]),
            events_tx,
            terminate,
        )?;

        let spawned = spawn(&params).map_err(|err| eyre::eyre!("the launch failed: {err}"))?;
        assert!(
            spawned.is_none(),
            "the cancelled launch spawned its process"
        );
        Ok(())
    }

    /// A shim's report that it could not start the command decides the launch, though the run
    /// was cancelled meanwhile, so the run never counts as started and runs no cleanup.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_start_that_arrived_outweighs_a_cancellation() -> eyre::Result<()> {
        let report = crate::containment::PendingStart::failed(nix::libc::ENOENT)?;
        let terminate = CancellationToken::new();
        terminate.cancel();
        let deadline = tokio::time::sleep(LAUNCH_TIMEOUT);
        tokio::pin!(deadline);

        let started = confirm_start(
            Some(report),
            &CancellationToken::new(),
            &terminate,
            deadline,
        )
        .await;
        assert_matches!(started, Err(Error::Operation { .. }));
        Ok(())
    }

    /// A launch takes the room for its report in the scheduler's queue before it starts anything,
    /// so once its process runs, the report of its start or failure waits for nobody.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_launch_starts_nothing_until_its_report_has_room() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_path = dir.path().join("pid");
        let command = format!("echo $$ > {}; exec sleep 60", pid_path.display());
        // An event that nobody took yet fills the scheduler's queue.
        let (events_tx, mut events_rx) = mpsc::channel(1);
        events_tx
            .send(ProcessEvent::Killed {
                service_id: "other".to_string(),
                run_id: RunId::new(1),
            })
            .await
            .map_err(|_| eyre::eyre!("the queue is closed"))?;
        let terminate = CancellationToken::new();
        launch(launch_params(
            ("sh", &["-c", &command]),
            events_tx,
            terminate.clone(),
        )?);

        // Nothing starts while the report has no room.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !pid_path.exists(),
            "the process started before its report had room"
        );

        // Once it has, the process starts and reports its start.
        assert_matches!(events_rx.recv().await, Some(ProcessEvent::Killed { .. }));
        let launched = tokio::time::timeout(Duration::from_secs(10), events_rx.recv()).await?;
        assert_matches!(launched, Some(ProcessEvent::Launched { result: Ok(_), .. }));

        terminate.cancel();
        loop {
            match tokio::time::timeout(Duration::from_secs(10), events_rx.recv()).await? {
                Some(ProcessEvent::Exited { .. }) | None => return Ok(()),
                Some(_) => {}
            }
        }
    }
}
