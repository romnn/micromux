use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use color_eyre::eyre;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use indoc::indoc;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::widgets::Widget as _;
use similar_asserts::assert_eq;

use super::MouseState;
use crate::state::CachedLine;
use crate::{App, Effect, Focus, LocalSource, SessionSource, SidePane, ViewOptions};

const WIDTH: u16 = 120;
const HEIGHT: u16 = 30;

const SERVICES: &str = indoc! {r#"
    version: 1
    services:
      api:
        command: ["sleep", "30"]
      web:
        command: ["sleep", "30"]
      worker:
        command: ["sleep", "30"]
"#};

/// An app over `yaml`'s services that has drawn one frame, with mouse capture on.
fn app(yaml: &str) -> eyre::Result<App> {
    let mut diagnostics = Vec::new();
    let parsed = micromux::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;
    // The run-log spool goes to a directory of the test's own, never the user's cache.
    // The runner never runs, so nothing writes to it after it is removed with this function.
    let cache = tempfile::tempdir()?;
    let mux =
        std::sync::Arc::new(micromux::Micromux::new(&parsed)?.with_cache_directory(cache.path()));
    let (_runner, handles) = mux.start(micromux::CancellationToken::new());
    let mut app = App::new(
        SessionSource::Local(LocalSource::new(handles.reader, handles.commands.clone())),
        Some(handles.terminal),
        micromux::CancellationToken::new(),
        ViewOptions::default(),
    );
    app.terminal_cols = WIDTH;
    app.terminal_rows = HEIGHT;
    draw(&mut app);
    Ok(app)
}

/// Gives the selected service `lines` as its log, as if it had printed them.
fn set_logs(app: &mut App, lines: impl IntoIterator<Item = String>) -> eyre::Result<()> {
    let format = app
        .state
        .current_service()
        .ok_or_else(|| eyre::eyre!("no service is selected"))?
        .line_format(app.pretty_json_logs);
    let log = app
        .state
        .shown_log_mut(app.state.selected_service)
        .ok_or_else(|| eyre::eyre!("no service is selected"))?;
    // The first frame read the model's log already, so these lines are not overwritten.
    log.read_lines(
        format,
        lines
            .into_iter()
            .enumerate()
            // Sequence numbers start at 1, apart from the line indices.
            .map(|(index, text)| CachedLine {
                seq: u64::try_from(index).unwrap_or(u64::MAX) + 1,
                timestamp_unix_ms: 0,
                text,
            })
            .collect(),
    );
    draw(app);
    Ok(())
}

fn draw(app: &mut App) -> Buffer {
    let area = Rect::new(0, 0, WIDTH, HEIGHT);
    let mut buffer = Buffer::empty(area);
    app.render(area, &mut buffer);
    buffer
}

fn row_text(buffer: &Buffer, y: u16) -> String {
    (0..buffer.area.width)
        .filter_map(|x| buffer.cell((x, y)).map(ratatui::buffer::Cell::symbol))
        .collect()
}

/// The screen cell where `needle` is drawn, found in the frame itself rather than the hit map.
fn find(buffer: &Buffer, needle: &str) -> eyre::Result<Position> {
    for y in 0..buffer.area.height {
        let row = row_text(buffer, y);
        if let Some(byte) = row.find(needle) {
            let column = row.get(..byte).map_or(0, |prefix| prefix.chars().count());
            return Ok(Position::new(u16::try_from(column)?, y));
        }
    }
    eyre::bail!("{needle:?} is not on screen")
}

/// Sends a mouse event; each turn of the wheel counts as a notch of its own.
fn mouse(app: &mut App, kind: MouseEventKind, position: Position) {
    if matches!(kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) {
        app.mouse.last_wheel = None;
    }
    app.handle_mouse(
        MouseEvent {
            kind,
            column: position.x,
            row: position.y,
            modifiers: KeyModifiers::NONE,
        },
        Instant::now(),
    );
}

fn click(app: &mut App, position: Position) {
    mouse(app, MouseEventKind::Down(MouseButton::Left), position);
    mouse(app, MouseEventKind::Up(MouseButton::Left), position);
}

/// Presses at `from`, drags through `through` in order, and releases at the last place.
fn drag(app: &mut App, from: Position, through: &[Position]) {
    mouse(app, MouseEventKind::Down(MouseButton::Left), from);
    let mut last = from;
    for &position in through {
        mouse(app, MouseEventKind::Drag(MouseButton::Left), position);
        last = position;
    }
    mouse(app, MouseEventKind::Up(MouseButton::Left), last);
}

fn press_key(app: &mut App, code: KeyCode) {
    app.handle_key_press(KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
}

fn copied(app: &mut App) -> Vec<String> {
    std::mem::take(&mut app.effects)
        .into_iter()
        .filter_map(|effect| match effect {
            Effect::Copy(text) => Some(text),
            _ => None,
        })
        .collect()
}

/// Copies the selection with `y`, as a user does, and returns what was copied.
fn yank(app: &mut App) -> Vec<String> {
    press_key(app, KeyCode::Char('y'));
    copied(app)
}

fn numbered(lines: usize) -> impl Iterator<Item = String> {
    (0..lines).map(|line| format!("line {line} of the log"))
}

#[tokio::test]
async fn clicks_select_services_and_focus_the_pane_under_them() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    press_key(&mut app, KeyCode::Char('H'));
    let frame = draw(&mut app);

    // A click on a service's name selects it and focuses the services pane.
    app.focus = Focus::Logs;
    click(&mut app, find(&frame, "worker")?);
    assert_eq!(app.state.selected_service, 2);
    assert_eq!(app.focus, Focus::Services);

    // A click anywhere in another pane focuses it, as Tab would, without changing the service.
    let logs = find(&frame, "Logs")?;
    click(&mut app, Position::new(logs.x + 4, logs.y + 3));
    assert_eq!(app.focus, Focus::Logs);
    let health = find(&frame, "Healthcheck")?;
    click(&mut app, Position::new(health.x + 2, health.y + 3));
    assert_eq!(app.focus, Focus::Side);
    assert_eq!(app.state.selected_service, 2);

    // A click below the last service focuses the list but selects nothing new.
    let below = find(&frame, "worker")?;
    click(&mut app, Position::new(below.x, below.y + 2));
    assert_eq!(app.state.selected_service, 2);
    assert_eq!(app.focus, Focus::Services);
    Ok(())
}

#[tokio::test]
async fn service_clicks_follow_the_list_when_it_scrolls() -> eyre::Result<()> {
    let mut services = String::new();
    for index in 0..40 {
        writeln!(services, "  svc{index:02}:")?;
        writeln!(services, r#"    command: ["sleep", "30"]"#)?;
    }
    let mut app = app(&indoc::formatdoc!(
        r"
        version: 1
        services:
        {services}"
    ))?;

    // Selecting the last service scrolls the list so it shows.
    app.state.selected_service = 39;
    let frame = draw(&mut app);
    assert!(app.first_service > 0);

    // A click on a row picks the service drawn there, not the one at that index from the top.
    click(&mut app, find(&frame, "svc30")?);
    assert_eq!(
        app.state
            .current_service()
            .map(|service| service.snapshot.id.as_str()),
        Some("svc30")
    );
    Ok(())
}

#[tokio::test]
async fn the_wheel_scrolls_the_pane_under_the_pointer_and_follows_again_at_the_bottom()
-> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(100))?;
    let frame = draw(&mut app);
    let logs = find(&frame, "Logs")?;
    let in_logs = Position::new(logs.x + 4, logs.y + 4);
    let bottom = app.log_view.scroll_offset;
    assert!(app.log_view.follow_tail);

    // Turning the wheel up leaves follow mode and scrolls three rows, without moving the focus.
    mouse(&mut app, MouseEventKind::ScrollUp, in_logs);
    mouse(&mut app, MouseEventKind::ScrollUp, in_logs);
    assert!(!app.log_view.follow_tail);
    assert_eq!(app.log_view.scroll_offset, bottom - 6);
    assert_eq!(app.focus, Focus::Services);

    // Turning it back down to the bottom follows the tail again.
    mouse(&mut app, MouseEventKind::ScrollDown, in_logs);
    assert!(!app.log_view.follow_tail);
    mouse(&mut app, MouseEventKind::ScrollDown, in_logs);
    assert_eq!(app.log_view.scroll_offset, bottom);
    assert!(app.log_view.follow_tail);

    // Over the services, the wheel moves the selection.
    let services = find(&frame, "web")?;
    mouse(&mut app, MouseEventKind::ScrollDown, services);
    assert_eq!(app.state.selected_service, 1);
    mouse(&mut app, MouseEventKind::ScrollUp, services);
    assert_eq!(app.state.selected_service, 0);
    Ok(())
}

/// The page keys scroll the logs, also while the services have the focus, keep two rows in view
/// and follow the tail again at the bottom, as the wheel does.
#[tokio::test]
async fn the_page_keys_scroll_the_logs_by_a_page() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(100))?;
    let bottom = app.log_view.scroll_offset;
    let page = usize::from(app.log_viewport_height()) - 2;
    assert_eq!(app.focus, Focus::Services);

    press_key(&mut app, KeyCode::PageUp);
    press_key(&mut app, KeyCode::PageUp);
    assert_eq!(app.log_view.scroll_offset, bottom - 2 * page);
    assert!(!app.log_view.follow_tail);

    press_key(&mut app, KeyCode::PageDown);
    press_key(&mut app, KeyCode::PageDown);
    assert_eq!(app.log_view.scroll_offset, bottom);
    assert!(app.log_view.follow_tail);
    Ok(())
}

#[tokio::test]
async fn a_drag_selects_text_inside_one_pane_and_copies_it_on_release() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(10))?;
    let frame = draw(&mut app);
    let start = find(&frame, "line 2 of")?;
    let end = find(&frame, "line 4 of")?;

    // From "of" on the line 2 to "line 4": the middle line is whole, the ends are partial.
    drag(
        &mut app,
        Position::new(start.x + 7, start.y),
        &[Position::new(end.x + 5, end.y)],
    );
    assert_eq!(
        yank(&mut app),
        vec![
            indoc::indoc! {r"
            of the log
            line 3 of the log
            line 4"}
            .to_string()
        ]
    );
    assert_eq!(
        app.mouse.notice,
        Some(crate::mouse::Notice::Copied {
            text: "copied 3 lines".to_string(),
            url: false,
        })
    );

    // The selection stays highlighted, on the selected cells only.
    let frame = draw(&mut app);
    let reversed = |position: Position| {
        frame
            .cell(position)
            .is_some_and(|cell| cell.modifier.contains(Modifier::REVERSED))
    };
    assert!(reversed(Position::new(start.x + 7, start.y)));
    assert!(reversed(Position::new(end.x + 5, end.y)));
    assert!(!reversed(Position::new(end.x + 6, end.y)));
    assert!(!reversed(Position::new(start.x + 6, start.y)));
    // A row inside the selection is highlighted to the end of its text, not to the pane's edge.
    assert!(reversed(Position::new(start.x + 16, start.y + 1)));
    assert!(!reversed(Position::new(start.x + 17, start.y + 1)));

    // A drag that leaves the pane stays in it: across the services list, the selection runs to
    // the start of the row, and nothing of the list is copied.
    let services = find(&frame, "worker")?;
    drag(
        &mut app,
        Position::new(end.x + 4, end.y),
        &[Position::new(services.x, end.y)],
    );
    assert_eq!(yank(&mut app), vec!["line ".to_string()]);

    // Esc drops the selection, and a plain click copies nothing.
    press_key(&mut app, KeyCode::Esc);
    assert!(app.mouse.selection.is_none());
    click(&mut app, Position::new(start.x + 1, start.y));
    assert_eq!(yank(&mut app), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn double_and_triple_clicks_select_a_word_and_a_whole_wrapped_line() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let long = format!("start {} end", "x".repeat(150));
    set_logs(
        &mut app,
        ["short line".to_string(), long.clone(), "after".to_string()],
    )?;
    press_key(&mut app, KeyCode::Char('w'));
    let frame = draw(&mut app);
    let short = find(&frame, "short line")?;
    let wrapped = find(&frame, "start")?;
    let now = Instant::now();

    // A second press on the same cell selects the word there.
    app.press(Position::new(short.x + 7, short.y), now);
    app.press(
        Position::new(short.x + 7, short.y),
        now + Duration::from_millis(100),
    );
    app.release(Position::new(0, 0));
    assert_eq!(yank(&mut app), vec!["line".to_string()]);

    // A third selects the whole line, and the rows of a wrapped line join without a break.
    for offset in 0..3 {
        app.press(
            Position::new(wrapped.x + 1, wrapped.y),
            now + Duration::from_millis(1000 + 100 * offset),
        );
    }
    app.release(Position::new(0, 0));
    assert_eq!(yank(&mut app), vec![long]);

    // A press that comes too late starts over.
    app.press(Position::new(short.x, short.y), now);
    app.press(
        Position::new(short.x, short.y),
        now + Duration::from_secs(1),
    );
    app.release(Position::new(0, 0));
    assert_eq!(yank(&mut app), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn a_drag_past_the_pane_scrolls_it_and_keeps_selecting() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(100))?;
    let frame = draw(&mut app);
    // The title starts in the first column of text.
    let logs = find(&frame, "Logs")?;
    let first_row = Position::new(logs.x, logs.y + 1);
    let top = app.log_view.scroll_offset;

    // Dragging above the pane scrolls up a row per event and extends the selection to the top
    // row drawn, which is now an earlier line.
    let above = Position::new(logs.x + 2, logs.y.saturating_sub(1));
    drag(&mut app, first_row, &[above, above]);
    assert_eq!(app.log_view.scroll_offset, top - 2);
    assert!(!app.log_view.follow_tail);
    let copied = yank(&mut app);
    assert_eq!(copied.len(), 1);
    let text = copied.first().map(String::as_str).unwrap_or_default();
    assert_eq!(
        text,
        indoc::formatdoc!(
            r"
            ne {} of the log
            line {} of the log
            l",
            top - 2,
            top - 1
        )
    );
    Ok(())
}

#[tokio::test]
async fn a_press_outside_a_popup_closes_it_and_a_press_inside_does_not() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let outside = Position::new(1, HEIGHT / 2);

    // Help
    press_key(&mut app, KeyCode::Char('?'));
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "Log level threshold")?);
    assert!(app.show_help);
    click(&mut app, outside);
    assert!(!app.show_help);
    // The press that closed the popup did not also act behind it.
    assert_eq!(app.focus, Focus::Services);
    assert_eq!(app.state.selected_service, 0);

    // Details, whose text can be selected and copied
    press_key(&mut app, KeyCode::Char('i'));
    let frame = draw(&mut app);
    let state = find(&frame, "State")?;
    drag(&mut app, state, &[Position::new(state.x + 4, state.y)]);
    assert_eq!(yank(&mut app), vec!["State".to_string()]);
    assert!(app.info.is_some());
    click(&mut app, outside);
    assert!(app.info.is_none());

    // The level picker applies the choice clicked.
    press_key(&mut app, KeyCode::Char('L'));
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "ERROR")?);
    assert!(app.level_picker.is_none());
    assert_eq!(
        app.state
            .current_service()
            .map(crate::state::Service::min_level),
        Some(Some(micromux::StructuredLogLevel::Error))
    );
    Ok(())
}

#[tokio::test]
async fn the_wheel_scrolls_an_open_popup_wherever_the_pointer_is() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    // A short terminal leaves the help less room than it needs.
    app.terminal_rows = 16;
    press_key(&mut app, KeyCode::Char('?'));
    let area = Rect::new(0, 0, WIDTH, 16);
    let mut frame = Buffer::empty(area);
    (&mut app).render(area, &mut frame);
    assert!((0..16).any(|y| row_text(&frame, y).contains("↑/↓ scroll")));

    mouse(&mut app, MouseEventKind::ScrollDown, Position::new(1, 1));
    assert_eq!(app.popup_scroll, 3);
    mouse(&mut app, MouseEventKind::ScrollUp, Position::new(1, 1));
    assert_eq!(app.popup_scroll, 0);
    // The logs behind it did not move.
    assert!(app.log_view.follow_tail);
    Ok(())
}

#[tokio::test]
async fn hints_run_their_key_but_never_quit() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let frame = draw(&mut app);

    // Header and footer hints act like their keys.
    click(&mut app, find(&frame, "H/E Pane")?);
    assert_eq!(app.side_pane, Some(SidePane::Health));
    click(&mut app, find(&frame, "Tab Focus")?);
    assert_eq!(app.focus, Focus::Logs);
    click(&mut app, find(&frame, "? Help")?);
    assert!(app.show_help);
    press_key(&mut app, KeyCode::Esc);

    // Until a frame shows the popup that a click opened, further mouse events are ignored rather
    // than landing on what the popup now covers.
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "? Help")?);
    assert!(app.show_help);
    click(&mut app, find(&frame, "worker")?);
    assert!(app.show_help);
    assert_eq!(app.state.selected_service, 0);
    press_key(&mut app, KeyCode::Esc);

    // Quitting from a stray click would stop every service, so its hint does nothing.
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "q Quit")?);
    assert!(app.running);

    // The arrows name two keys each, so a click on them is ambiguous and does nothing.
    let selected = app.state.selected_service;
    click(&mut app, find(&frame, "↑/↓ Move")?);
    assert_eq!(app.state.selected_service, selected);
    Ok(())
}

/// The side panes share one header hint, which names the pane on screen; a click on it shows
/// them in turn, the healthcheck pane, the events pane, then neither.
#[tokio::test]
async fn the_side_pane_hint_cycles_through_the_side_panes() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let mut expected = [
        (Some(SidePane::Health), "H/E Pane:HEALTH"),
        (Some(SidePane::Events), "H/E Pane:EVENTS"),
        (None, "H/E Pane:OFF"),
    ]
    .into_iter();
    assert!(row_text(&draw(&mut app), 0).contains("H/E Pane:OFF"));
    for (pane, hint) in expected.by_ref() {
        let frame = draw(&mut app);
        click(&mut app, find(&frame, "H/E Pane")?);
        assert_eq!(app.side_pane, pane);
        assert!(row_text(&draw(&mut app), 0).contains(hint), "{hint}");
    }
    Ok(())
}

#[tokio::test]
async fn m_toggles_capture_and_the_footer_says_so() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    assert!(row_text(&draw(&mut app), HEIGHT - 1).contains("m Mouse:ON"));

    press_key(&mut app, KeyCode::Char('m'));
    assert!(!app.mouse.capture);
    assert_eq!(app.effects, vec![Effect::MouseCapture(false)]);
    let frame = draw(&mut app);
    let footer = (0..HEIGHT)
        .map(|y| row_text(&frame, y))
        .find(|row| row.contains("Mouse:"))
        .unwrap_or_default();
    assert!(footer.contains("m Mouse:OFF"), "{footer}");

    // Without capture, events the terminal sent before it stopped are ignored.
    click(&mut app, find(&frame, "worker")?);
    assert_eq!(app.state.selected_service, 0);

    press_key(&mut app, KeyCode::Char('m'));
    assert!(app.mouse.capture);
    assert_eq!(
        app.effects,
        vec![Effect::MouseCapture(false), Effect::MouseCapture(true)]
    );
    Ok(())
}

/// Ctrl-Z suspends where Unix job control can continue micromux, and does nothing elsewhere.
#[tokio::test]
async fn ctrl_z_asks_the_event_loop_to_suspend() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    app.handle_key_press(KeyEvent {
        code: KeyCode::Char('z'),
        modifiers: KeyModifiers::CONTROL,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
    let expected = if cfg!(unix) {
        vec![Effect::Suspend]
    } else {
        Vec::new()
    };
    assert_eq!(app.effects, expected);
    assert!(app.running);
    Ok(())
}

#[tokio::test]
async fn a_selection_in_one_service_is_dropped_when_another_is_selected() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 1 of")?;
    drag(&mut app, line, &[Position::new(line.x + 3, line.y)]);
    assert!(app.mouse.selection.is_some());

    app.focus = Focus::Services;
    press_key(&mut app, KeyCode::Down);
    draw(&mut app);
    assert!(app.mouse.selection.is_none());
    Ok(())
}

#[tokio::test]
async fn padding_after_the_text_is_neither_highlighted_nor_copied() -> eyre::Result<()> {
    // Terminal output pads its rows with spaces to the width of the service's terminal.
    let mut app = app(SERVICES)?;
    set_logs(
        &mut app,
        [
            format!("first{}", " ".repeat(60)),
            format!("second{}", " ".repeat(60)),
        ],
    )?;
    let frame = draw(&mut app);
    let first = find(&frame, "first")?;
    let second = find(&frame, "second")?;
    drag(&mut app, first, &[Position::new(second.x + 70, second.y)]);
    assert_eq!(
        yank(&mut app),
        vec![
            indoc::indoc! {r"
        first
        second"}
            .to_string()
        ]
    );

    let frame = draw(&mut app);
    let reversed = |x: u16, y: u16| {
        frame
            .cell((x, y))
            .is_some_and(|cell| cell.modifier.contains(Modifier::REVERSED))
    };
    assert!(reversed(first.x + 4, first.y));
    assert!(!reversed(first.x + 5, first.y));
    Ok(())
}

#[tokio::test]
async fn a_selection_stays_on_its_text_while_a_full_log_drops_its_oldest_lines() -> eyre::Result<()>
{
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(20))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 10 of")?;
    // Double-click selects "10" on line 10, and the release copies it.
    let now = Instant::now();
    let on_number = Position::new(line.x + 5, line.y);
    app.press(on_number, now);
    app.press(on_number, now + Duration::from_millis(50));
    app.release(on_number);
    assert_eq!(yank(&mut app), vec!["10".to_string()]);

    // The log reaches its cap: five new lines arrive and the five oldest go.
    let service = app
        .state
        .shown_log_mut(app.state.selected_service)
        .ok_or_else(|| eyre::eyre!("no service is selected"))?;
    for seq in 21..26u64 {
        service.lines.pop_front();
        service.lines.push_back(CachedLine {
            seq,
            timestamp_unix_ms: 0,
            text: format!("line {seq} of the log"),
        });
    }
    let frame = draw(&mut app);

    // The highlight moved up with its line, and copying it again still gives that line's text.
    let moved = find(&frame, "line 10 of")?;
    assert_eq!(moved.y + 5, line.y);
    assert!(
        frame
            .cell((moved.x + 5, moved.y))
            .is_some_and(|cell| cell.modifier.contains(Modifier::REVERSED))
    );
    assert_eq!(app.selected_text().as_deref(), Some("10"));
    Ok(())
}

#[tokio::test]
async fn changing_what_the_log_lines_say_drops_the_selection() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 1 of")?;
    drag(&mut app, line, &[Position::new(line.x + 3, line.y)]);
    assert!(app.mouse.selection.is_some());

    // Timestamps change every structured line, so the selected cells no longer hold its text.
    press_key(&mut app, KeyCode::Char('T'));
    draw(&mut app);
    assert!(app.mouse.selection.is_none());
    Ok(())
}

#[tokio::test]
async fn an_unwrapped_line_is_copied_whole_past_the_panes_edge() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let long = format!("start {} end", "x".repeat(150));
    set_logs(&mut app, ["short".to_string(), long.clone()])?;
    let frame = draw(&mut app);
    let row = find(&frame, "start")?;
    let now = Instant::now();

    // A triple click takes the whole line, though the pane shows only its start.
    for offset in 0..3 {
        app.press(row, now + Duration::from_millis(50 * offset));
    }
    app.release(row);
    assert_eq!(yank(&mut app), vec![long.clone()]);

    // So does a drag that leaves the pane on the right.
    let short = find(&frame, "short")?;
    drag(
        &mut app,
        Position::new(short.x + 2, short.y),
        &[Position::new(WIDTH - 1, row.y)],
    );
    assert_eq!(
        yank(&mut app),
        vec![indoc::formatdoc!(
            r"
        ort
        {long}"
        )]
    );
    Ok(())
}

#[tokio::test]
async fn a_second_click_in_a_scrolled_list_picks_the_same_service() -> eyre::Result<()> {
    let mut services = String::new();
    for index in 0..40 {
        writeln!(services, "  svc{index:02}:")?;
        writeln!(services, r#"    command: ["sleep", "30"]"#)?;
    }
    let mut app = app(&indoc::formatdoc!(
        r"
        version: 1
        services:
        {services}"
    ))?;
    app.state.selected_service = 39;
    let frame = draw(&mut app);
    let target = find(&frame, "svc30")?;

    // The list does not jump when the selection moves up to a row it already shows.
    click(&mut app, target);
    draw(&mut app);
    click(&mut app, target);
    assert_eq!(
        app.state
            .current_service()
            .map(|service| service.snapshot.id.as_str()),
        Some("svc30")
    );
    Ok(())
}

#[tokio::test]
async fn in_pty_input_mode_the_mouse_never_changes_the_service_typed_into() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    press_key(&mut app, KeyCode::Char('a'));
    assert!(app.pty_input_mode);
    let frame = draw(&mut app);
    let web = find(&frame, "web")?;

    mouse(&mut app, MouseEventKind::ScrollDown, web);
    click(&mut app, web);
    assert_eq!(app.state.selected_service, 0);
    Ok(())
}

#[tokio::test]
async fn a_hint_acts_only_when_the_button_comes_up_on_it() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let frame = draw(&mut app);
    let health = find(&frame, "H/E Pane")?;

    // Pressing does nothing yet, and releasing elsewhere cancels the click.
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), health);
    assert_eq!(app.side_pane, None);
    mouse(
        &mut app,
        MouseEventKind::Drag(MouseButton::Left),
        Position::new(1, HEIGHT / 2),
    );
    mouse(
        &mut app,
        MouseEventKind::Up(MouseButton::Left),
        Position::new(1, HEIGHT / 2),
    );
    assert_eq!(app.side_pane, None);

    // Releasing on the hint it went down on runs its key.
    mouse(&mut app, MouseEventKind::Down(MouseButton::Left), health);
    mouse(&mut app, MouseEventKind::Up(MouseButton::Left), health);
    assert_eq!(app.side_pane, Some(SidePane::Health));
    Ok(())
}

#[tokio::test]
async fn a_blank_last_line_keeps_the_selection_on_its_text() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    // A burst of output ending with a blank line, as many services print.
    set_logs(&mut app, numbered(10).chain([String::new()]))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 5 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    assert_eq!(yank(&mut app), vec!["line 5".to_string()]);

    // Another line arrives, and later a blank one again, each pushing the text up.
    for text in ["next", ""] {
        let service = app
            .state
            .shown_log_mut(app.state.selected_service)
            .ok_or_else(|| eyre::eyre!("no service is selected"))?;
        let seq = service.lines.back().map_or(1, |cached| cached.seq + 1);
        service.lines.pop_front();
        service.lines.push_back(CachedLine {
            seq,
            timestamp_unix_ms: 0,
            text: text.to_string(),
        });
        draw(&mut app);
        assert_eq!(
            app.selected_text().as_deref(),
            Some("line 5"),
            "after {text:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_taller_pane_scrolls_the_services_list_back_up() -> eyre::Result<()> {
    let mut services = String::new();
    for index in 0..40 {
        writeln!(services, "  svc{index:02}:")?;
        writeln!(services, r#"    command: ["sleep", "30"]"#)?;
    }
    let mut app = app(&indoc::formatdoc!(
        r"
        version: 1
        services:
        {services}"
    ))?;
    app.state.selected_service = 39;
    draw(&mut app);
    assert!(app.first_service > 0);

    // At a height that fits every service, the list starts at the first one again.
    let area = Rect::new(0, 0, WIDTH, 60);
    let mut frame = Buffer::empty(area);
    (&mut app).render(area, &mut frame);
    assert_eq!(app.first_service, 0);
    Ok(())
}

#[tokio::test]
async fn copying_a_very_long_unwrapped_line_lays_it_out_without_drawing_it() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    // As long as a log line can get, among the lines of a full log.
    let long = "y".repeat(16 * 1024);
    set_logs(
        &mut app,
        numbered(500).chain([long.clone()]).chain(numbered(10)),
    )?;
    let frame = draw(&mut app);
    let first = find(&frame, "yyyy")?;
    let last = find(&frame, "line 9 of")?;
    // Select from the start of the long line to the end of the last line.
    drag(&mut app, first, &[Position::new(WIDTH - 1, last.y)]);
    let copied = yank(&mut app);
    let text = copied.first().map(String::as_str).unwrap_or_default();
    assert!(text.contains(&long));
    assert!(
        text.ends_with("line 9 of the log"),
        "{}",
        &text[text.len() - 40..]
    );
    Ok(())
}

#[tokio::test]
async fn a_selection_stays_on_its_text_next_to_a_screen_snapshot_record() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    // A live screen snapshot is one record holding every row of the screen.
    set_logs(
        &mut app,
        [indoc::indoc! {r"
            snapshot row one
            snapshot row two"}
        .to_string()]
        .into_iter()
        .chain(numbered(10)),
    )?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 5 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    assert_eq!(yank(&mut app), vec!["line 5".to_string()]);

    // A row of the snapshot itself is found by its record and its row within it.
    let row = find(&frame, "snapshot row two")?;
    drag(&mut app, row, &[Position::new(row.x + 7, row.y)]);
    assert_eq!(yank(&mut app), vec!["snapshot".to_string()]);
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);

    // The log drops its oldest record, the snapshot, and gains a line.
    let service = app
        .state
        .shown_log_mut(app.state.selected_service)
        .ok_or_else(|| eyre::eyre!("no service is selected"))?;
    let seq = service.lines.back().map_or(1, |cached| cached.seq + 1);
    service.lines.pop_front();
    service.lines.push_back(CachedLine {
        seq,
        timestamp_unix_ms: 0,
        text: "next".to_string(),
    });
    draw(&mut app);
    assert_eq!(app.selected_text().as_deref(), Some("line 5"));
    Ok(())
}

#[tokio::test]
async fn a_double_click_takes_a_long_word_whole_past_the_panes_edge() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let token = "z".repeat(16 * 1024);
    set_logs(&mut app, [format!("token {token} end")])?;
    let frame = draw(&mut app);
    let word = find(&frame, "zzzz")?;
    let now = Instant::now();
    app.press(word, now);
    app.press(word, now + Duration::from_millis(50));
    app.release(word);
    assert_eq!(yank(&mut app), vec![token]);
    Ok(())
}

fn key_with(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
    app.handle_key_press(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    });
}

fn footer(app: &mut App) -> String {
    let frame = draw(app);
    (HEIGHT - 2..HEIGHT)
        .map(|y| row_text(&frame, y))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn selecting_only_highlights_and_copying_takes_an_explicit_key() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 2 of")?;
    let select = |app: &mut App| drag(app, line, &[Position::new(line.x + 5, line.y)]);

    // Ending the drag copies nothing and says nothing.
    select(&mut app);
    assert_eq!(copied(&mut app), Vec::<String>::new());
    assert_eq!(app.mouse.notice, None);

    // While text is selected, the footer offers the copy key in the mouse toggle's place.
    let shown = footer(&mut app);
    assert!(shown.contains("y Copy"), "{shown}");
    assert!(!shown.contains("Mouse:"), "{shown}");

    // `y`, Enter, and the terminals' copy chords each copy the same text, which stays selected.
    for (code, modifiers) in [
        (KeyCode::Char('y'), KeyModifiers::NONE),
        (KeyCode::Enter, KeyModifiers::NONE),
        (
            KeyCode::Char('c'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        (KeyCode::Insert, KeyModifiers::CONTROL),
        (KeyCode::Char('c'), KeyModifiers::SUPER),
    ] {
        key_with(&mut app, code, modifiers);
        assert_eq!(copied(&mut app), vec!["line 2".to_string()], "{code:?}");
    }
    assert_eq!(
        app.mouse.notice,
        Some(crate::mouse::Notice::Copied {
            text: "copied 6 characters".to_string(),
            url: false,
        })
    );
    assert!(app.running);

    // Ctrl-C never copies, not even with text selected: it only says that `q` quits.
    key_with(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(copied(&mut app), Vec::<String>::new());
    assert!(app.quit_hint_at.is_some());
    assert!(app.running);
    app.quit_hint_at = None;

    // Clicking the copy hint copies too, without the press dropping the selection.
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "y Copy")?);
    assert_eq!(copied(&mut app), vec!["line 2".to_string()]);

    // Without a selection, Enter and the copy key do nothing, and the footer shows the toggle.
    press_key(&mut app, KeyCode::Esc);
    press_key(&mut app, KeyCode::Enter);
    press_key(&mut app, KeyCode::Char('y'));
    assert_eq!(copied(&mut app), Vec::<String>::new());
    assert!(footer(&mut app).contains("m Mouse:ON"));
    Ok(())
}

#[tokio::test]
async fn copy_on_select_copies_when_the_drag_ends() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    app.mouse = MouseState::new(crate::MouseOptions {
        copy_on_select: true,
        ..crate::MouseOptions::default()
    });
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 2 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    assert_eq!(copied(&mut app), vec!["line 2".to_string()]);
    Ok(())
}

#[tokio::test]
async fn a_selection_holds_while_its_text_moves_and_copies_later() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    press_key(&mut app, KeyCode::Char('H'));
    set_logs(&mut app, numbered(40))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 30 of")?;
    drag(&mut app, line, &[Position::new(line.x + 6, line.y)]);

    // Lines arrive and the oldest go, the pane scrolls both ways and redraws many times.
    for round in 0..5u64 {
        let service = app
            .state
            .shown_log_mut(app.state.selected_service)
            .ok_or_else(|| eyre::eyre!("no service is selected"))?;
        let seq = service.lines.back().map_or(1, |cached| cached.seq + 1);
        service.lines.pop_front();
        service.lines.push_back(CachedLine {
            seq,
            timestamp_unix_ms: 0,
            text: format!("arrived in round {round}"),
        });
        draw(&mut app);
    }
    let logs = find(&draw(&mut app), "Logs")?;
    mouse(
        &mut app,
        MouseEventKind::ScrollUp,
        Position::new(logs.x + 2, logs.y + 2),
    );
    draw(&mut app);
    mouse(
        &mut app,
        MouseEventKind::ScrollDown,
        Position::new(logs.x + 2, logs.y + 2),
    );
    for _ in 0..3 {
        draw(&mut app);
    }

    // A healthcheck refresh and a terminal resize leave the unwrapped log's selection alone.
    if let Some(service) = app.state.current_service_mut() {
        service.healthcheck_dirty = true;
    }
    draw(&mut app);
    let area = Rect::new(0, 0, WIDTH - 10, HEIGHT);
    let mut resized = Buffer::empty(area);
    (&mut app).render(area, &mut resized);
    draw(&mut app);

    // Copying now gives what was selected at the start.
    assert_eq!(yank(&mut app), vec!["line 30".to_string()]);
    Ok(())
}

#[tokio::test]
async fn a_selection_in_a_popup_holds_while_the_popup_redraws() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    press_key(&mut app, KeyCode::Char('i'));
    let frame = draw(&mut app);
    let state = find(&frame, "State")?;
    drag(&mut app, state, &[Position::new(state.x + 4, state.y)]);
    for _ in 0..3 {
        draw(&mut app);
    }
    assert_eq!(yank(&mut app), vec!["State".to_string()]);
    Ok(())
}

#[tokio::test]
async fn a_wrapped_selection_is_dropped_when_a_resize_rewraps_it() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, [format!("start {} end", "x".repeat(150))])?;
    press_key(&mut app, KeyCode::Char('w'));
    let frame = draw(&mut app);
    let start = find(&frame, "start")?;
    drag(&mut app, start, &[Position::new(start.x + 4, start.y)]);
    assert!(app.has_selection());

    let area = Rect::new(0, 0, WIDTH - 10, HEIGHT);
    let mut resized = Buffer::empty(area);
    (&mut app).render(area, &mut resized);
    assert!(!app.has_selection());
    Ok(())
}

#[tokio::test]
async fn one_notch_is_one_step_however_many_events_the_terminal_sends() -> eyre::Result<()> {
    let mut services = String::new();
    for index in 0..20 {
        writeln!(services, "  svc{index:02}:")?;
        writeln!(services, r#"    command: ["sleep", "30"]"#)?;
    }
    let mut app = app(&indoc::formatdoc!(
        r"
        version: 1
        services:
        {services}"
    ))?;
    let frame = draw(&mut app);
    let list = find(&frame, "svc05")?;
    let now = Instant::now();

    // A notch reported as a burst of three events moves one service.
    for _ in 0..3 {
        app.wheel(list, true, now);
    }
    assert_eq!(app.state.selected_service, 1);

    // The notches of a fast spin, 20 ms apart, each move one service.
    for notch in 1..=10u64 {
        app.wheel(list, true, now + Duration::from_millis(20 * notch));
    }
    assert_eq!(app.state.selected_service, 11);

    // How late the TUI gets to them does not matter, only when they arrived.
    let start = now + Duration::from_secs(1);
    for notch in 0..5u64 {
        app.wheel(list, true, start + Duration::from_millis(20 * notch));
    }
    assert_eq!(app.state.selected_service, 16);

    // The list never wraps around.
    for notch in 1..=30u64 {
        app.wheel(
            list,
            true,
            now + Duration::from_secs(2) + Duration::from_millis(100 * notch),
        );
    }
    assert_eq!(app.state.selected_service, 19);
    let later = now + Duration::from_secs(10);
    app.wheel(list, false, later);
    assert_eq!(app.state.selected_service, 18);

    // The list scrolls along, keeping the selection on screen.
    let frame = draw(&mut app);
    assert!(find(&frame, "svc18").is_ok());
    Ok(())
}

#[tokio::test]
async fn the_wheel_leaves_a_pane_with_nothing_to_scroll_following() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    // Like a full-screen program's live screen, the text fits the pane.
    set_logs(&mut app, numbered(3))?;
    let frame = draw(&mut app);
    let logs = find(&frame, "Logs")?;
    let inside = Position::new(logs.x + 2, logs.y + 2);
    for down in [false, true, false, false, true] {
        let kind = if down {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        };
        mouse(&mut app, kind, inside);
        assert!(app.log_view.follow_tail);
        assert!(row_text(&draw(&mut app), 0).contains("Tail:ON"));
    }
    Ok(())
}

#[tokio::test]
async fn the_focused_pane_has_a_thick_accented_frame() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    press_key(&mut app, KeyCode::Char('H'));
    // Each pane's top-left corner, found by its name drawn right after it.
    let corners = |app: &mut App| -> eyre::Result<Vec<(String, String)>> {
        let frame = draw(app);
        ["Services", "Logs", "Healthcheck"]
            .into_iter()
            .map(|name| {
                let at = find(&frame, name)?;
                let corner = frame
                    .cell((at.x - 1, at.y))
                    .ok_or_else(|| eyre::eyre!("no corner before {name}"))?;
                Ok((name.to_string(), corner.symbol().to_string()))
            })
            .collect()
    };
    let thick = |corners: &[(String, String)]| {
        corners
            .iter()
            .filter(|(_, corner)| corner == "┏")
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
    };

    // Exactly the focused pane is drawn thick, which tells it apart without any color.
    assert_eq!(thick(&corners(&mut app)?), vec!["Services".to_string()]);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(thick(&corners(&mut app)?), vec!["Logs".to_string()]);
    press_key(&mut app, KeyCode::Tab);
    assert_eq!(thick(&corners(&mut app)?), vec!["Healthcheck".to_string()]);

    // A click moves the frame as Tab does, and the focused frame takes the accent color.
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "web")?);
    assert_eq!(thick(&corners(&mut app)?), vec!["Services".to_string()]);
    let frame = draw(&mut app);
    let services = find(&frame, "Services")?;
    let logs = find(&frame, "Logs")?;
    let color = |at: Position| frame.cell((at.x - 1, at.y)).map(|cell| cell.fg);
    assert_eq!(color(services), Some(crate::render::FOCUS_COLOR));
    assert_ne!(color(logs), Some(crate::render::FOCUS_COLOR));
    Ok(())
}

#[tokio::test]
async fn the_copy_hint_copies_a_selection_in_a_popup_without_closing_it() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    press_key(&mut app, KeyCode::Char('?'));
    let frame = draw(&mut app);
    let text = find(&frame, "Log level threshold")?;
    drag(&mut app, text, &[Position::new(text.x + 2, text.y)]);
    let frame = draw(&mut app);

    click(&mut app, find(&frame, "y Copy")?);
    assert_eq!(copied(&mut app), vec!["Log".to_string()]);
    assert!(app.show_help);

    // The level picker has no use for `y`, so its footer offers no copy.
    press_key(&mut app, KeyCode::Esc);
    press_key(&mut app, KeyCode::Char('L'));
    assert!(!footer(&mut app).contains("y Copy"));
    Ok(())
}

#[tokio::test]
async fn a_copy_chord_copies_a_selection_in_a_popup() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    press_key(&mut app, KeyCode::Char('i'));
    let frame = draw(&mut app);
    let text = find(&frame, "State")?;
    drag(&mut app, text, &[Position::new(text.x + 4, text.y)]);
    key_with(
        &mut app,
        KeyCode::Char('c'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert_eq!(copied(&mut app), vec!["State".to_string()]);
    assert!(app.info.is_some());
    Ok(())
}

fn right_click(app: &mut App, position: Position) {
    mouse(app, MouseEventKind::Down(MouseButton::Right), position);
    mouse(app, MouseEventKind::Up(MouseButton::Right), position);
}

/// A right-click copies the selection as `y` does, wherever it lands, and changes nothing else:
/// not the selection, the focus or the selected service.
#[tokio::test]
async fn a_right_click_copies_the_selection_and_changes_nothing_else() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);

    // Without a selection it does nothing.
    right_click(&mut app, find(&frame, "worker")?);
    assert_eq!(copied(&mut app), Vec::<String>::new());
    assert_eq!(app.state.selected_service, 0);

    let line = find(&frame, "line 2 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    app.focus = Focus::Services;
    let selection = app.mouse.selection.clone();

    // Over another service, over other log text and over the selection itself.
    for position in [
        find(&frame, "worker")?,
        find(&frame, "line 4 of")?,
        Position::new(line.x + 2, line.y),
    ] {
        right_click(&mut app, position);
        assert_eq!(copied(&mut app), vec!["line 2".to_string()], "{position:?}");
        assert_eq!(app.mouse.selection, selection);
        assert_eq!(app.focus, Focus::Services);
        assert_eq!(app.state.selected_service, 0);
    }
    assert_eq!(
        app.mouse.notice,
        Some(crate::mouse::Notice::Copied {
            text: "copied 6 characters".to_string(),
            url: false,
        })
    );

    // The release copies, so a press alone does nothing yet.
    mouse(&mut app, MouseEventKind::Down(MouseButton::Right), line);
    assert_eq!(copied(&mut app), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn a_right_click_copies_in_the_healthcheck_pane_and_popups() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    press_key(&mut app, KeyCode::Char('H'));
    let frame = draw(&mut app);
    let text = find(&frame, "no healthcheck")?;
    drag(&mut app, text, &[Position::new(text.x + 1, text.y)]);
    right_click(&mut app, Position::new(0, 0));
    assert_eq!(copied(&mut app), vec!["no".to_string()]);

    for (key, word) in [('?', "Select"), ('i', "State"), ('u', "reports")] {
        press_key(&mut app, KeyCode::Esc);
        press_key(&mut app, KeyCode::Char(key));
        let frame = draw(&mut app);
        let text = find(&frame, word)?;
        let end = u16::try_from(word.len())? - 1;
        drag(&mut app, text, &[Position::new(text.x + end, text.y)]);
        // Outside the popup, where a left click would close it.
        right_click(&mut app, Position::new(0, 0));
        assert_eq!(copied(&mut app), vec![word.to_string()], "{key}");
        assert!(app.show_help || app.info.is_some(), "{key}");
    }
    Ok(())
}

/// In PTY input mode the keys belong to the service, so with text selected neither the copy
/// shortcuts nor a right-click copy, and Ctrl-C neither prompts nor quits.
#[tokio::test]
async fn nothing_copies_or_quits_in_pty_input_mode() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 2 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    assert!(app.has_selection());
    press_key(&mut app, KeyCode::Char('a'));
    assert!(app.pty_input_mode);
    for _ in 0..2 {
        for (code, modifiers) in [
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
            (
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            (KeyCode::Insert, KeyModifiers::CONTROL),
            (KeyCode::Char('c'), KeyModifiers::SUPER),
            (KeyCode::Char('y'), KeyModifiers::NONE),
            (KeyCode::Enter, KeyModifiers::NONE),
        ] {
            key_with(&mut app, code, modifiers);
        }
        right_click(&mut app, line);
    }
    assert_eq!(copied(&mut app), Vec::<String>::new());
    assert!(app.has_selection());
    assert_eq!(app.quit_hint_at, None);
    assert!(app.running);
    Ok(())
}

/// A drag that starts below a short log's last line starts at that line's end, so lines that
/// arrive later never join the selection.
#[tokio::test]
async fn a_selection_started_below_the_text_never_takes_in_new_lines() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(3))?;
    let frame = draw(&mut app);
    let first = find(&frame, "line 0 of")?;
    let below = Position::new(first.x + 10, first.y + 10);
    drag(&mut app, below, &[first]);
    let selected = vec![
        indoc::indoc! {r"
        line 0 of the log
        line 1 of the log
        line 2 of the log"}
        .to_string(),
    ];
    assert_eq!(yank(&mut app), selected);

    set_logs(&mut app, numbered(8))?;
    assert_eq!(yank(&mut app), selected);

    // A drag down into the space below the text takes the last line whole, and one only across
    // that space takes nothing.
    set_logs(&mut app, numbered(3))?;
    let frame = draw(&mut app);
    let first = find(&frame, "line 0 of")?;
    app.mouse.last_press = None;
    drag(&mut app, first, &[Position::new(first.x + 2, first.y + 10)]);
    assert_eq!(yank(&mut app), selected);
    app.mouse.last_press = None;
    drag(
        &mut app,
        Position::new(first.x + 2, first.y + 10),
        &[Position::new(first.x + 30, first.y + 12)],
    );
    assert_eq!(yank(&mut app), Vec::<String>::new());

    // A triple click below the text takes the last line, and no later one.
    let now = Instant::now();
    set_logs(&mut app, numbered(3))?;
    let frame = draw(&mut app);
    let first = find(&frame, "line 0 of")?;
    for offset in 0..3 {
        app.press(
            Position::new(first.x + 2, first.y + 10),
            now + Duration::from_millis(100 * offset),
        );
    }
    app.release(Position::new(0, 0));
    set_logs(&mut app, numbered(8))?;
    assert_eq!(yank(&mut app), vec!["line 2 of the log".to_string()]);
    Ok(())
}

/// A one-character word can be selected by a double click or a drag that ends where it
/// started, while a plain click selects nothing.
#[tokio::test]
async fn a_single_cell_can_be_selected() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, ["exit 1 done".to_string()])?;
    let frame = draw(&mut app);
    let one = find(&frame, " 1 ")?;
    let one = Position::new(one.x + 1, one.y);
    let now = Instant::now();
    app.press(one, now);
    app.press(one, now + Duration::from_millis(100));
    app.release(one);
    assert_eq!(yank(&mut app), vec!["1".to_string()]);

    // A drag away and back keeps that one cell; its press starts no series with the earlier
    // ones.
    press_key(&mut app, KeyCode::Esc);
    app.mouse.last_press = None;
    drag(&mut app, one, &[Position::new(one.x + 3, one.y), one]);
    assert_eq!(yank(&mut app), vec!["1".to_string()]);

    // A plain click only places a caret.
    press_key(&mut app, KeyCode::Esc);
    app.mouse.last_press = None;
    click(&mut app, Position::new(one.x + 5, one.y));
    assert_eq!(yank(&mut app), Vec::<String>::new());
    assert!(!footer(&mut app).contains("y Copy"));
    Ok(())
}

/// Ctrl+] leaves PTY input mode as every terminal sends it, the byte 0x1d that crossterm reads as
/// Ctrl+5, and as the kitty protocol reports it; so does Alt+Esc where it arrives apart, while a
/// plain Esc stays in the mode.
#[tokio::test]
async fn ctrl_close_bracket_leaves_pty_input_mode() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    for (code, modifiers) in [
        (KeyCode::Char('5'), KeyModifiers::CONTROL),
        (KeyCode::Char(']'), KeyModifiers::CONTROL),
        (KeyCode::Esc, KeyModifiers::ALT),
    ] {
        press_key(&mut app, KeyCode::Char('a'));
        assert!(app.pty_input_mode);
        press_key(&mut app, KeyCode::Esc);
        assert!(app.pty_input_mode);
        key_with(&mut app, code, modifiers);
        assert!(!app.pty_input_mode, "{code:?} {modifiers:?}");
    }

    // Its footer hint says so, and a click on it leaves the mode too.
    press_key(&mut app, KeyCode::Char('a'));
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "Ctrl+] Exit")?);
    assert!(!app.pty_input_mode);
    Ok(())
}

/// An app over the test services that may do with the mouse only what `options` turns on.
fn app_with(options: crate::MouseOptions) -> eyre::Result<App> {
    let mut app = app(SERVICES)?;
    app.mouse = MouseState::new(options);
    Ok(app)
}

/// Without navigation, a press selects text and the copy hint copies it, but nothing else a
/// click does happens: no focus, service, hint or level changes, though a press outside a popup
/// still closes it.
#[tokio::test]
async fn without_navigation_a_press_only_selects_text() -> eyre::Result<()> {
    let mut app = app_with(crate::MouseOptions {
        navigate: false,
        ..crate::MouseOptions::default()
    })?;
    assert!(app.mouse.capture);
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);

    // A click on a service, on a hint or on the side pane hint changes nothing.
    click(&mut app, find(&frame, "worker")?);
    click(&mut app, find(&frame, "H/E Pane")?);
    assert_eq!(app.state.selected_service, 0);
    assert_eq!(app.focus, Focus::Services);
    assert_eq!(app.side_pane, None);

    // A drag in the logs selects text there and leaves the focus where it was.
    let line = find(&frame, "line 2 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    assert_eq!(app.focus, Focus::Services);

    // The copy hint still copies, since copying belongs to selecting.
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "y Copy")?);
    assert_eq!(copied(&mut app), vec!["line 2".to_string()]);

    // The level picker keeps its level under a click, and a press outside closes it.
    press_key(&mut app, KeyCode::Char('L'));
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "ERROR")?);
    assert!(app.level_picker.is_some());
    click(&mut app, Position::new(1, HEIGHT / 2));
    assert!(app.level_picker.is_none());
    assert_eq!(
        app.state
            .current_service()
            .map(crate::state::Service::min_level),
        Some(None)
    );

    // The wheel still scrolls.
    let frame = draw(&mut app);
    mouse(&mut app, MouseEventKind::ScrollDown, find(&frame, "web")?);
    assert_eq!(app.state.selected_service, 1);
    Ok(())
}

/// Without selecting, a drag selects nothing and a right click copies nothing, while a click
/// still focuses the pane under it.
#[tokio::test]
async fn without_selecting_a_drag_selects_nothing() -> eyre::Result<()> {
    let mut app = app_with(crate::MouseOptions {
        select: false,
        ..crate::MouseOptions::default()
    })?;
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);

    let line = find(&frame, "line 2 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    assert_eq!(app.mouse.selection, None);
    assert_eq!(app.focus, Focus::Logs);
    right_click(&mut app, line);
    assert_eq!(copied(&mut app), Vec::<String>::new());
    Ok(())
}

/// Without scrolling, the wheel moves neither a pane nor the services list.
#[tokio::test]
async fn without_scrolling_the_wheel_does_nothing() -> eyre::Result<()> {
    let mut app = app_with(crate::MouseOptions {
        scroll: false,
        ..crate::MouseOptions::default()
    })?;
    set_logs(&mut app, numbered(100))?;
    let frame = draw(&mut app);
    let logs = find(&frame, "Logs")?;
    let bottom = app.log_view.scroll_offset;

    mouse(
        &mut app,
        MouseEventKind::ScrollUp,
        Position::new(logs.x + 4, logs.y + 4),
    );
    assert_eq!(app.log_view.scroll_offset, bottom);
    assert!(app.log_view.follow_tail);
    mouse(&mut app, MouseEventKind::ScrollDown, find(&frame, "web")?);
    assert_eq!(app.state.selected_service, 0);
    Ok(())
}

/// `m` switches capture between the parts that are on and off, and with every part off it turns
/// on all of them.
#[tokio::test]
async fn m_brings_back_the_parts_that_are_on() -> eyre::Result<()> {
    // Navigation stays off across the toggle.
    let mut app = app_with(crate::MouseOptions {
        navigate: false,
        ..crate::MouseOptions::default()
    })?;
    press_key(&mut app, KeyCode::Char('m'));
    press_key(&mut app, KeyCode::Char('m'));
    assert!(app.mouse.capture);
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "worker")?);
    assert_eq!(app.state.selected_service, 0);

    // With every part off, capture starts off and `m` turns on the whole mouse.
    let mut app = app_with(crate::MouseOptions {
        select: false,
        navigate: false,
        scroll: false,
        copy_on_select: false,
    })?;
    assert!(!app.mouse.capture);
    press_key(&mut app, KeyCode::Char('m'));
    assert!(app.mouse.capture);
    let frame = draw(&mut app);
    click(&mut app, find(&frame, "worker")?);
    assert_eq!(app.state.selected_service, 2);
    Ok(())
}

/// Whether every cell of the `len` cells from `at` shows as selected.
fn highlighted(buffer: &Buffer, at: Position, len: u16) -> bool {
    (at.x..at.x + len).all(|x| {
        buffer
            .cell((x, at.y))
            .is_some_and(|cell| cell.modifier.contains(Modifier::REVERSED))
    })
}

/// A service's name selects like a pane's text: a double click on it selects the name, which `y`
/// copies, while the press still selects the service and focuses the list.
#[tokio::test]
async fn a_double_click_selects_a_service_name() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let frame = draw(&mut app);
    let worker = find(&frame, "worker")?;
    click(&mut app, worker);
    click(&mut app, worker);
    assert_eq!(app.state.selected_service, 2);
    assert_eq!(app.focus, Focus::Services);
    let frame = draw(&mut app);
    assert!(
        highlighted(&frame, worker, 6),
        "{}",
        row_text(&frame, worker.y)
    );
    assert!(!highlighted(
        &frame,
        Position::new(worker.x - 1, worker.y),
        1
    ));
    assert_eq!(yank(&mut app), vec!["worker".to_string()]);
    Ok(())
}

/// Of a service's row only its name selects: a drag from the name across the list keeps to the
/// name, and a press on the status selects the service but no text.
#[tokio::test]
async fn only_a_service_name_selects() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let frame = draw(&mut app);
    let worker = find(&frame, "worker")?;
    let api = find(&frame, "api")?;
    drag(
        &mut app,
        worker,
        &[Position::new(0, worker.y), Position::new(WIDTH - 1, api.y)],
    );
    assert_eq!(yank(&mut app), vec!["worker".to_string()]);

    let status = Position::new(worker.x - 3, worker.y);
    for _ in 0..3 {
        click(&mut app, status);
    }
    assert_eq!(app.state.selected_service, 2);
    assert_eq!(app.mouse.selection, None);
    assert_eq!(yank(&mut app), Vec::<String>::new());
    Ok(())
}

/// Without navigation a press on a service's name neither selects the service nor moves the
/// focus, but a drag still selects the name; without selecting, a drag selects nothing.
#[tokio::test]
async fn the_services_list_selects_text_as_its_mouse_parts_allow() -> eyre::Result<()> {
    let mut app = app_with(crate::MouseOptions {
        navigate: false,
        ..crate::MouseOptions::default()
    })?;
    app.focus = Focus::Logs;
    let frame = draw(&mut app);
    let worker = find(&frame, "worker")?;
    drag(&mut app, worker, &[Position::new(worker.x + 5, worker.y)]);
    assert_eq!(app.state.selected_service, 0);
    assert_eq!(app.focus, Focus::Logs);
    assert_eq!(yank(&mut app), vec!["worker".to_string()]);

    let mut app = app_with(crate::MouseOptions {
        select: false,
        ..crate::MouseOptions::default()
    })?;
    let frame = draw(&mut app);
    let worker = find(&frame, "worker")?;
    drag(&mut app, worker, &[Position::new(worker.x + 5, worker.y)]);
    assert_eq!(app.state.selected_service, 2);
    assert_eq!(yank(&mut app), Vec::<String>::new());
    Ok(())
}

/// A selection in a service's name holds while its row shows the same service under the same
/// name, as when the selected service or a status changes, and goes once the row shows another
/// service or the service another name.
#[tokio::test]
async fn a_name_selection_goes_with_its_name() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let frame = draw(&mut app);
    let worker = find(&frame, "worker")?;
    drag(&mut app, worker, &[Position::new(worker.x + 5, worker.y)]);
    press_key(&mut app, KeyCode::Up);
    draw(&mut app);
    assert!(app.has_selection());

    app.state.services.swap(1, 2);
    draw(&mut app);
    assert!(!app.has_selection());
    assert_eq!(yank(&mut app), Vec::<String>::new());

    // A service that keeps its ID under another name shows other text in the same columns.
    let frame = draw(&mut app);
    let web = find(&frame, "web")?;
    drag(&mut app, web, &[Position::new(web.x + 2, web.y)]);
    draw(&mut app);
    assert!(app.has_selection());
    if let Some(service) = app.state.services.get_mut(2) {
        service.snapshot.name = "frontend".to_string();
    }
    draw(&mut app);
    assert!(!app.has_selection());
    Ok(())
}

/// A double click on a service started at runtime selects its name without the `+` that marks
/// it.
#[tokio::test]
async fn a_double_click_leaves_out_a_runtime_services_marker() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    if let Some(service) = app.state.services.get_mut(2) {
        service.snapshot.origin = micromux::OriginKind::Dynamic;
    }
    let frame = draw(&mut app);
    assert!(row_text(&frame, find(&frame, "worker")?.y).contains("+worker"));
    let worker = find(&frame, "worker")?;
    click(&mut app, worker);
    click(&mut app, worker);
    assert_eq!(yank(&mut app), vec!["worker".to_string()]);
    Ok(())
}

/// A name the narrow list cuts short selects and copies what its row shows of it, up to the
/// list's edge.
#[tokio::test]
async fn a_name_cut_short_copies_what_shows() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    app.state.chosen_sidebar_width = Some(40);
    let name = "worker-with-a-name-longer-than-the-list";
    if let Some(service) = app.state.services.get_mut(2) {
        service.snapshot.name = name.to_string();
    }
    let frame = draw(&mut app);
    let worker = find(&frame, "worker-with")?;
    assert!(!row_text(&frame, worker.y).contains(name));
    let area = app
        .hits
        .service_names
        .get(2)
        .ok_or_else(|| eyre::eyre!("no name on the third row"))?;
    let (area, item) = (area.area, area.item);
    assert_eq!(area.right(), item.right());
    let row = row_text(&frame, worker.y);
    let shown = row
        .chars()
        .skip(usize::from(area.x))
        .take(usize::from(area.width))
        .collect::<String>();
    assert!(
        name.starts_with(&shown) && shown.len() < name.len(),
        "{shown}"
    );
    for _ in 0..3 {
        click(&mut app, worker);
    }
    assert_eq!(yank(&mut app), vec![shown]);
    Ok(())
}

/// The screen cell of the first cell at or after `from` on row `y` that holds `symbol`, found by
/// cells rather than characters, since a cell can hold several characters.
fn find_cell(buffer: &Buffer, y: u16, from: u16, symbol: &str) -> eyre::Result<Position> {
    (from..buffer.area.width)
        .find(|&x| {
            buffer
                .cell((x, y))
                .is_some_and(|cell| cell.symbol() == symbol)
        })
        .map(|x| Position::new(x, y))
        .ok_or_else(|| eyre::eyre!("{symbol:?} is not on row {y}: {}", row_text(buffer, y)))
}

/// A drag that starts on the second cell of a wide character selects the character whole: it
/// lights up both its cells and copies it, unwrapped or wrapped, as it does from the first cell.
#[tokio::test]
async fn a_selection_takes_a_wide_character_from_either_cell() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, ["ab界xy".to_string()])?;
    for wrap in [false, true] {
        if wrap {
            press_key(&mut app, KeyCode::Char('w'));
        }
        let frame = draw(&mut app);
        let wide = find(&frame, "界")?;
        let x = find_cell(&frame, wide.y, wide.x, "x")?;
        drag(&mut app, Position::new(wide.x + 1, wide.y), &[x]);
        let frame = draw(&mut app);
        assert!(highlighted(&frame, wide, 3), "wrap {wrap}");
        assert!(!highlighted(&frame, Position::new(wide.x - 1, wide.y), 1));
        assert_eq!(yank(&mut app), vec!["界x".to_string()], "wrap {wrap}");

        // Ending on the wide character's second cell takes it too.
        let a = find(&frame, "ab")?;
        drag(&mut app, a, &[Position::new(wide.x + 1, wide.y)]);
        assert_eq!(yank(&mut app), vec!["ab界".to_string()], "wrap {wrap}");
    }
    Ok(())
}

/// A service's name selects a wide character whole from either of its cells, as a pane does.
#[tokio::test]
async fn a_name_takes_a_wide_character_from_either_cell() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    if let Some(service) = app.state.services.get_mut(2) {
        service.snapshot.name = "界x".to_string();
    }
    let frame = draw(&mut app);
    let wide = find(&frame, "界")?;
    drag(
        &mut app,
        Position::new(wide.x + 1, wide.y),
        &[Position::new(wide.x + 2, wide.y)],
    );
    assert_eq!(yank(&mut app), vec!["界x".to_string()]);
    Ok(())
}

/// Text is laid out in cells as ratatui draws it, so after a halfwidth katakana with its sound
/// mark, which takes a cell of its own, a double click on the next word selects that word.
#[tokio::test]
async fn text_after_a_halfwidth_sound_mark_selects_where_it_shows() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, ["ｶﾞ xy z".to_string()])?;
    let frame = draw(&mut app);
    let kana = find(&frame, "ｶﾞ")?;
    let x = find_cell(&frame, kana.y, kana.x, "x")?;
    click(&mut app, x);
    click(&mut app, x);
    assert_eq!(yank(&mut app), vec!["xy".to_string()]);
    let z = find_cell(&frame, kana.y, x.x, "z")?;
    click(&mut app, z);
    click(&mut app, z);
    assert_eq!(yank(&mut app), vec!["z".to_string()]);
    Ok(())
}

const FAILED_URL: &str = "http://example.localhost";

/// Reports that a URL clicked just now failed to open, as the event loop does once the input
/// around the click is handled.
fn fail_to_open(app: &mut App, now: Instant) {
    let notice_changes = app.mouse.notice_changes;
    app.url_open_failed(FAILED_URL, notice_changes, now);
}

/// What the footer says of the failed URL in a frame whose Logs title shows it.
fn failure_note_showing_it(app: &App) -> &'static str {
    let link = super::LinkHit {
        area: Rect::new(0, 0, 1, 1),
        url: FAILED_URL.to_string(),
        line: ratatui::text::Line::raw(FAILED_URL),
    };
    app.open_failure_note(FAILED_URL, &[link])
}

/// A URL that cannot be opened says so in red on the footer's last row, covering its hints when
/// they leave no room, says that a right-click copies it where one would, and goes after a few
/// seconds.
#[tokio::test]
async fn a_url_that_cannot_open_says_so_over_the_footer() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    let text = "cannot open the URL; right-click it to copy it";
    let last_row = |app: &mut App, width: u16| {
        let area = Rect::new(0, 0, width, HEIGHT);
        let mut frame = Buffer::empty(area);
        app.render(area, &mut frame);
        (row_text(&frame, HEIGHT - 1), frame)
    };
    // A width whose footer leaves no room beside its last row's hints, where a copy's notice
    // does not show.
    let full = (60..=200)
        .find(|&width| {
            app.mouse.notice = Some(super::Notice::Copied {
                text: text.to_string(),
                url: true,
            });
            !last_row(&mut app, width).0.contains(text)
        })
        .ok_or_else(|| eyre::eyre!("every footer has room for the notice"))?;

    let now = Instant::now();
    fail_to_open(&mut app, now);
    assert_eq!(failure_note_showing_it(&app), text);
    let (last, frame) = last_row(&mut app, full);
    // This frame shows no URL to right-click.
    assert!(
        last.contains("cannot open the URL "),
        "{full} columns: {last}"
    );
    let notice = find(&frame, "cannot open")?;
    assert_eq!(
        frame.cell(notice).map(|cell| cell.fg),
        Some(ratatui::style::Color::Red)
    );

    // The notice goes on its own: the event loop wakes for it, and the hints come back.
    let deadline = now + Duration::from_secs(4);
    assert_eq!(app.next_timer(), Some(deadline));
    app.on_timer(deadline);
    assert_eq!(app.next_timer(), None);
    assert_eq!(app.mouse.notice, None);
    assert!(!last_row(&mut app, full).0.contains("cannot open"));

    // Where a right-click would not copy, the notice does not offer it.
    let mut unselecting = app_with(crate::MouseOptions {
        select: false,
        ..crate::MouseOptions::default()
    })?;
    fail_to_open(&mut unselecting, now);
    assert_eq!(failure_note_showing_it(&unselecting), "cannot open the URL");
    press_key(&mut app, KeyCode::Char('m'));
    fail_to_open(&mut app, now);
    assert_eq!(failure_note_showing_it(&app), "cannot open the URL");
    Ok(())
}

/// Draws the app `width` columns wide, as a terminal that wide would.
fn draw_at(app: &mut App, width: u16) -> Buffer {
    let area = Rect::new(0, 0, width, HEIGHT);
    let mut buffer = Buffer::empty(area);
    app.render(area, &mut buffer);
    buffer
}

/// The footer's rows as drawn `width` columns wide.
fn footer_at(app: &mut App, width: u16) -> String {
    let frame = draw_at(app, width);
    let rows = app.chrome_rows(width).footer;
    (HEIGHT - rows..HEIGHT)
        .map(|y| row_text(&frame, y))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The widest terminal, from 200 columns down, whose footer has no room beside its last row's
/// hints for the copy notice that is current.
fn width_without_room(app: &mut App) -> eyre::Result<u16> {
    let Some(super::Notice::Copied { text, .. }) = app.mouse.notice.clone() else {
        eyre::bail!("no copy notice is current");
    };
    (60..=200)
        .rev()
        .find(|&width| !footer_at(app, width).contains(&text))
        .ok_or_else(|| eyre::eyre!("every footer has room for {text:?}"))
}

/// A copy whose notice has no room beside the footer's hints says so in the copy hint, which
/// keeps its width, so the footer keeps its rows; where the notice has room, the hint stays as
/// it was. Either goes after a few seconds.
#[tokio::test]
async fn a_copy_says_so_in_the_copy_hint_without_room() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    set_logs(&mut app, numbered(5))?;
    let frame = draw(&mut app);
    let line = find(&frame, "line 2 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    let before = (60..=200)
        .map(|width| app.chrome_rows(width))
        .collect::<Vec<_>>();
    assert_eq!(yank(&mut app), vec!["line 2".to_string()]);
    let full = width_without_room(&mut app)?;

    let footer = footer_at(&mut app, full);
    assert!(footer.contains("y Copied"), "{footer}");
    assert!(!footer.contains("y Copy "), "{footer}");
    let after = (60..=200)
        .map(|width| app.chrome_rows(width))
        .collect::<Vec<_>>();
    assert_eq!(after, before);
    let footer = footer_at(&mut app, 200);
    assert!(footer.contains("copied 6 characters"), "{footer}");
    assert!(footer.contains("y Copy "), "{footer}");

    let deadline = app.mouse.notice_at + Duration::from_secs(3);
    assert_eq!(app.next_timer(), Some(deadline));
    app.on_timer(deadline);
    let footer = footer_at(&mut app, full);
    assert!(footer.contains("y Copy "), "{footer}");
    assert!(!footer.contains("Copied"), "{footer}");
    Ok(())
}

/// A copy in PTY input mode, as copy-on-select makes there, says so in the mouse hint's place
/// and leaves `Ctrl+]`, the one hint that acts in the mode, where a click still finds it.
#[tokio::test]
async fn a_copy_in_pty_input_mode_leaves_its_exit_hint() -> eyre::Result<()> {
    let mut app = app_with(crate::MouseOptions {
        copy_on_select: true,
        ..crate::MouseOptions::default()
    })?;
    set_logs(&mut app, numbered(5))?;
    press_key(&mut app, KeyCode::Char('a'));
    assert!(app.pty_input_mode);
    let frame = draw(&mut app);
    let line = find(&frame, "line 2 of")?;
    drag(&mut app, line, &[Position::new(line.x + 5, line.y)]);
    assert_eq!(copied(&mut app), vec!["line 2".to_string()]);
    let full = width_without_room(&mut app)?;
    // The footer takes the same rows at every width as it does without the notice.
    let chrome = |app: &App| {
        (60..=200)
            .map(|width| app.chrome_rows(width))
            .collect::<Vec<_>>()
    };
    let with_notice = chrome(&app);
    let notice = app.mouse.notice.take();
    assert_eq!(with_notice, chrome(&app));
    app.mouse.notice = notice;

    let frame = draw_at(&mut app, full);
    let footer = footer_at(&mut app, full);
    assert!(footer.contains("Copied"), "{footer}");
    assert!(!footer.contains("Mouse:"), "{footer}");
    click(&mut app, find(&frame, "Ctrl+]")?);
    assert!(!app.pty_input_mode);
    Ok(())
}

/// The service popup is wide enough for its widest row as ratatui draws it, so a command with
/// halfwidth katakana sound marks, which take a cell of their own, shows to its end.
#[tokio::test]
async fn the_service_popup_shows_a_row_with_sound_marks_to_its_end() -> eyre::Result<()> {
    let mut app = app(indoc! {r#"
        version: 1
        services:
          api:
            command: ["echo", "ｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞ-a-command-wider-than-any-other-row-END"]
    "#})?;
    press_key(&mut app, KeyCode::Char('i'));
    let frame = draw(&mut app);
    find(&frame, "row-END")?;
    Ok(())
}

/// A popup is as wide as its title needs, in the cells the terminal draws it in, so a service
/// name longer than any of the popup's rows shows to its end, both a long ASCII id and a display
/// name with halfwidth katakana sound marks, which take a cell more than their unicode width.
#[tokio::test]
async fn a_popup_title_longer_than_its_rows_shows_to_its_end() -> eyre::Result<()> {
    for yaml in [
        indoc! {r#"
            version: 1
            services:
              a-service-whose-name-is-wider-than-every-row-of-its-popup-END:
                command: ["true"]
        "#},
        indoc! {r#"
            version: 1
            services:
              api:
                name: "ｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞｶﾞ-popup-END"
                command: ["true"]
        "#},
    ] {
        let mut app = app(yaml)?;
        press_key(&mut app, KeyCode::Char('i'));
        let frame = draw(&mut app);
        find(&frame, "popup-END ")?;
    }
    Ok(())
}

/// A popup one row high keeps the hint that closes it, which its title would otherwise cover.
#[tokio::test]
async fn a_one_row_popup_keeps_its_close_hint() -> eyre::Result<()> {
    let mut app = app(indoc! {r#"
        version: 1
        services:
          a-service-whose-name-is-wider-than-every-row-of-its-popup:
            command: ["true"]
    "#})?;
    press_key(&mut app, KeyCode::Char('i'));
    let area = Rect::new(0, 0, WIDTH, 1);
    let mut buffer = Buffer::empty(area);
    app.render_info(crate::InfoView::Service, area, &mut buffer);
    let row = row_text(&buffer, 0);
    assert!(row.contains("i or Esc closes"), "{row}");
    Ok(())
}

/// The selected service's ID.
fn selected(app: &App) -> Option<&str> {
    app.state
        .current_service()
        .map(|service| service.snapshot.id.as_str())
}

/// Gives the services at `indexes` resource `desk`, as the scheduler projects it from their
/// definitions, and records `read` as where the session stands with it.
fn share(app: &mut App, indexes: &[usize], read: crate::reservation::ReservationRead) {
    for index in indexes {
        if let Some(service) = app.state.services.get_mut(*index) {
            service.snapshot.resource = Some("desk".to_string());
        }
    }
    app.source.set_reservation("desk", read);
}

/// `count` services that each need resource `desk`, which this session holds.
fn shared_app(count: usize) -> eyre::Result<App> {
    let mut services = String::new();
    for index in 0..count {
        writeln!(services, "  svc{index:02}:")?;
        writeln!(services, r#"    command: ["sleep", "30"]"#)?;
    }
    let mut app = app(&indoc::formatdoc!(
        r"
        version: 1
        services:
        {services}"
    ))?;
    let indexes = (0..count).collect::<Vec<_>>();
    let now = crate::render::now_unix_ms();
    share(
        &mut app,
        &indexes,
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Granted,
            Some("own"),
            &[],
            Some("own"),
            now,
        )),
    );
    Ok(app)
}

/// A queued shared service takes a row for its holder and one for its place under its own,
/// and a click on any of them selects it, while the service after it keeps its own row.
#[tokio::test]
async fn a_shared_services_notes_select_it() -> eyre::Result<()> {
    let mut app = app(indoc! {r#"
        version: 1
        services:
          api:
            command: ["sleep", "30"]
          display:
            command: ["sleep", "30"]
          worker:
            command: ["sleep", "30"]
    "#})?;
    let now = crate::render::now_unix_ms();
    share(
        &mut app,
        &[1],
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Waiting { position: 2 },
            Some("feature-x"),
            &["bugfix-y", "own"],
            Some("own"),
            now,
        )),
    );
    let frame = draw(&mut app);
    let display = find(&frame, "display")?;
    let held = find(&frame, "held by feature-x")?;
    let place = find(&frame, "2/2 in queue")?;
    let worker = find(&frame, "worker")?;
    assert_eq!(
        [held.y, place.y, worker.y],
        [display.y + 1, display.y + 2, display.y + 3]
    );

    // Either note row selects the service it belongs to; the next service's row selects that.
    click(&mut app, place);
    assert_eq!(selected(&app), Some("display"));
    click(&mut app, worker);
    assert_eq!(selected(&app), Some("worker"));
    click(&mut app, held);
    assert_eq!(selected(&app), Some("display"));
    Ok(())
}

/// A list of two-row services scrolls by whole services: selecting the last shows it with its
/// note, and a click lands on the service drawn there.
#[tokio::test]
async fn a_list_of_shared_services_scrolls_by_whole_services() -> eyre::Result<()> {
    let mut app = shared_app(30)?;
    app.state.selected_service = 29;
    let frame = draw(&mut app);
    assert!(app.first_service > 0);
    let last = find(&frame, "svc29")?;
    assert!(row_text(&frame, last.y + 1).contains("until"));

    click(&mut app, find(&frame, "svc25")?);
    assert_eq!(selected(&app), Some("svc25"));
    Ok(())
}

/// The sidebar is as wide as its longest name needs, in at most half of the terminal, until a key
/// sets its width.
#[tokio::test]
async fn the_sidebar_fits_its_names() -> eyre::Result<()> {
    let mut app = app(indoc! {r#"
        version: 1
        services:
          api:
            command: ["sleep", "30"]
          payments-reconciliation-worker:
            command: ["sleep", "30"]
    "#})?;

    // Three blank columns keep the longest name off the border.
    find(&draw(&mut app), "payments-reconciliation-worker   ┃")?;
    assert_eq!(app.state.sidebar_width(80), 40);

    let fitted = app.state.sidebar_width(WIDTH);
    press_key(&mut app, KeyCode::Right);
    assert_eq!(app.state.sidebar_width(WIDTH), fitted + 2);
    Ok(())
}

/// The sidebar has room for when a shared service's turn ends and how many sessions wait for it,
/// however short the names are.
#[tokio::test]
async fn the_sidebar_fits_a_shared_services_note() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    share(
        &mut app,
        &[0],
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Granted,
            Some("own"),
            &["feature-x", "bugfix-y"],
            Some("own"),
            crate::render::now_unix_ms(),
        )),
    );
    find(&draw(&mut app), "· 2 waiting┃")?;
    Ok(())
}

/// The reservation pane shows while a shared service is selected and takes its rows from the
/// logs, which the service terminals follow; a terminal too short for it and a log row leaves
/// it out.
#[tokio::test]
async fn the_reservation_pane_shows_for_a_shared_service() -> eyre::Result<()> {
    let mut app = app(indoc! {r#"
        version: 1
        services:
          api:
            command: ["sleep", "30"]
          display:
            command: ["sleep", "30"]
    "#})?;
    let now = crate::render::now_unix_ms();
    share(
        &mut app,
        &[1],
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Granted,
            Some("own"),
            &[],
            Some("own"),
            now,
        )),
    );
    let area = Rect::new(0, 0, WIDTH, HEIGHT);

    // Without a shared service selected, the logs take the whole column.
    let frame = draw(&mut app);
    assert!(find(&frame, "Reservation").is_err());
    let (_, unshared_rows) = app.desired_pty_size();
    let chrome = app.chrome_rows(WIDTH);
    assert!(app.screen_layout(area, chrome).reservation.is_empty());

    // With one selected, the pane takes five rows from them.
    app.state.selected_service = 1;
    let frame = draw(&mut app);
    find(&frame, "Reservation · desk")?;
    find(&frame, "this session")?;
    let layout = app.screen_layout(area, chrome);
    assert_eq!(layout.reservation.height, 5);
    let (_, shared_rows) = app.desired_pty_size();
    assert_eq!(shared_rows, unshared_rows - 5);

    // A page of the logs beside it is that much shorter.
    set_logs(&mut app, numbered(100))?;
    press_key(&mut app, KeyCode::PageUp);
    assert_eq!(
        app.log_view.scroll_offset,
        100 - 2 * usize::from(shared_rows) + 2
    );

    // A short terminal shrinks the pane while the logs keep a row, and drops it below that.
    let short = |main: u16| {
        let area = Rect::new(0, 0, WIDTH, chrome.header + main + chrome.footer);
        app.screen_layout(area, chrome).reservation.height
    };
    assert_eq!(short(7), 4);
    assert_eq!(short(5), 0);
    Ok(())
}

/// An app with the side pane open whose second service names a resource, so selecting it shows
/// the reservation pane.
fn side_pane_app() -> eyre::Result<App> {
    let mut app = app(SERVICES)?;
    app.side_pane = Some(SidePane::Health);
    share(
        &mut app,
        &[1],
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Granted,
            Some("own"),
            &[],
            Some("own"),
            crate::render::now_unix_ms(),
        )),
    );
    Ok(app)
}

/// One of the screens a terminal of one size shows.
struct Screen {
    layout: crate::render::ScreenLayout,
    /// Whether the selected service names a resource, which the reservation pane is for.
    shared: bool,
}

/// The screens a terminal of `area` shows: with each pane focused, with a service selected that
/// names a resource and one that names none, and with and without a warning's row in the header.
fn screens(app: &mut App, area: Rect) -> Vec<Screen> {
    let first_focus = app.focus;
    let mut screens = Vec::new();
    loop {
        for selected in 0..2 {
            app.state.selected_service = selected;
            let shared = app
                .state
                .current_service()
                .is_some_and(|service| service.snapshot.resource.is_some());
            let chrome = app.chrome_rows(area.width);
            for warning_rows in 0..2 {
                let chrome = crate::render::ChromeRows {
                    header: chrome.header + warning_rows,
                    ..chrome
                };
                screens.push(Screen {
                    layout: app.screen_layout(area, chrome),
                    shared,
                });
            }
        }
        press_key(app, KeyCode::Tab);
        if app.focus == first_focus {
            return screens;
        }
    }
}

/// The terminals the layout's rules are checked on, from too small for any pane to wide enough
/// for the logs and the side pane side by side, with the two widths at that boundary.
fn terminals(app: &App) -> Vec<Rect> {
    let narrow = app.state.sidebar_width(200) + 119;
    (20..=200)
        .step_by(10)
        .chain([narrow, narrow + 1])
        .flat_map(|width| (1..=24).map(move |height| Rect::new(0, 0, width, height)))
        .collect()
}

/// The side pane is beside the logs where both get 60 columns, and below them, at their width, in
/// every narrower terminal.
#[tokio::test]
async fn the_side_pane_goes_below_the_logs_where_side_by_side_is_too_narrow() -> eyre::Result<()> {
    let mut app = side_pane_app()?;
    let mut columns = std::collections::BTreeSet::new();
    for area in terminals(&app) {
        for Screen { layout, .. } in screens(&mut app, area) {
            let (logs, side) = (layout.logs, layout.side);
            let column = layout.main.width - layout.services.width;
            columns.insert(column);
            if column < 120 {
                // Below, each takes the column's whole width
                assert_eq!((logs.width, side.width), (column, column));
                assert_eq!((side.x, side.y), (logs.x, logs.bottom()));
            } else {
                // Beside, they share it
                assert_eq!(logs.width + side.width, column);
                assert!(logs.width.min(side.width) >= 60);
                assert_eq!((side.x, side.y), (logs.right(), logs.y));
                assert_eq!(side.height, logs.height);
            }
        }
    }
    // The sizes reach both sides of the boundary.
    assert!(columns.contains(&119) && columns.contains(&120));
    Ok(())
}

/// The columns of the logs and of the side pane, and so whether it is beside or below them,
/// follow from the terminal's size alone: the focus, the selected service and a warning change the
/// rows of the header, the footer and the reservation pane, and must not move the side pane.
#[tokio::test]
async fn only_the_terminal_size_places_the_side_pane() -> eyre::Result<()> {
    let mut app = side_pane_app()?;
    for area in terminals(&app) {
        let columns = screens(&mut app, area)
            .into_iter()
            .map(|Screen { layout, .. }| {
                let (logs, side) = (layout.logs, layout.side);
                [logs.x, logs.width, side.x, side.width]
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(columns.len(), 1, "on {area}: {columns:?}");
    }
    Ok(())
}

/// Wherever the rows between the header and the footer hold a pane with a row of text, every pane
/// on screen has one.
///
/// The rows go to the logs first, then to a side pane below them, then to the reservation pane,
/// so none of them takes the last row of text from one before it.
#[tokio::test]
async fn every_pane_on_screen_has_a_row_of_text() -> eyre::Result<()> {
    let text_rows = |pane: Rect| crate::render::log_view::text_area(pane).height;
    let mut app = side_pane_app()?;
    for area in terminals(&app) {
        for Screen { layout, shared } in screens(&mut app, area) {
            let at = format!("on {area}: {layout:?}");
            let rows = layout.main.height;
            let below = layout.side.x == layout.logs.x;

            // The logs have text wherever a pane can, and the side pane wherever both can: with
            // three rows beside the logs, and with six below them.
            let both = if below { 6 } else { 3 };
            assert_eq!(text_rows(layout.logs) > 0, rows >= 3, "{at}");
            assert_eq!(text_rows(layout.side) > 0, rows >= both, "{at}");

            // The reservation pane takes up to five of the rows they can spare.
            let spare = rows.saturating_sub(both);
            let reservation = if shared && spare >= 3 {
                spare.min(5)
            } else {
                0
            };
            assert_eq!(layout.reservation.height, reservation, "{at}");

            // A pane without a row of text is left out.
            for pane in [layout.reservation, layout.logs, layout.side] {
                assert!(rows < 3 || pane.is_empty() || text_rows(pane) > 0, "{at}");
            }

            // The panes fill the column between them.
            let stacked = if below { layout.side.height } else { 0 };
            assert_eq!(reservation + layout.logs.height + stacked, rows, "{at}");
        }
    }
    Ok(())
}

/// The level picker shows every choice where the side pane below the logs leaves them too short
/// for it.
#[tokio::test]
async fn the_level_picker_shows_every_choice_over_short_logs() -> eyre::Result<()> {
    let mut app = app(SERVICES)?;
    app.side_pane = Some(SidePane::Health);
    press_key(&mut app, KeyCode::Char('L'));
    let area = Rect::new(0, 0, WIDTH, 14);
    let mut frame = Buffer::empty(area);
    (&mut app).render(area, &mut frame);
    for choice in ["ALL    (current)", "DEBUG", "INFO", "WARN", "ERROR"] {
        find(&frame, choice)?;
    }
    Ok(())
}

/// A selection in the info popup is dropped once the popup's rows change under it, as when the
/// queue moves, so a copy never takes another row's text.
#[tokio::test]
async fn a_popup_selection_is_dropped_when_its_rows_change() -> eyre::Result<()> {
    let mut app = app(indoc! {r#"
        version: 1
        services:
          display:
            command: ["sleep", "30"]
    "#})?;
    let now = crate::render::now_unix_ms();
    let waiting = |waiter: &str| {
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Granted,
            Some("own"),
            &[waiter],
            Some("own"),
            now,
        ))
    };
    share(&mut app, &[0], waiting("feature-a"));
    press_key(&mut app, KeyCode::Char('i'));
    let frame = draw(&mut app);
    // The reservation pane above names the waiter too, so look only inside the popup.
    let popup = app
        .hits
        .popup
        .as_ref()
        .map(|popup| popup.area)
        .ok_or_else(|| eyre::eyre!("the info popup is not open"))?;
    let waiter = (popup.y..popup.bottom())
        .find_map(|y| {
            let row = row_text(&frame, y);
            let byte = row.find("feature-a")?;
            let x = row.get(..byte)?.chars().count();
            Some(Position::new(u16::try_from(x).ok()?, y))
        })
        .ok_or_else(|| eyre::eyre!("the popup does not name the waiter"))?;
    drag(&mut app, waiter, &[Position::new(waiter.x + 8, waiter.y)]);
    draw(&mut app);
    assert!(app.mouse.selection.is_some());

    // Another waiter of a name as long takes the place: the popup keeps its size and rows, but
    // they say something else.
    app.source.set_reservation("desk", waiting("feature-b"));
    draw(&mut app);
    assert!(app.mouse.selection.is_none());
    Ok(())
}

/// Draws `app` with a services list `list_rows` rows tall.
fn draw_list_rows(app: &mut App, list_rows: u16) -> Buffer {
    let chrome = app.chrome_rows(WIDTH);
    let area = Rect::new(0, 0, WIDTH, chrome.header + chrome.footer + list_rows + 2);
    let mut buffer = Buffer::empty(area);
    app.render(area, &mut buffer);
    buffer
}

/// A short list of services of two rows and one draws every service its clicks can land on,
/// with no blank row left where a service would fit, and a queued start that only has room
/// for one note keeps its place in the queue.
#[tokio::test]
async fn a_short_list_draws_every_service_a_click_can_select() -> eyre::Result<()> {
    let mut app = app(indoc! {r#"
        version: 1
        services:
          alpha:
            command: ["sleep", "30"]
          bravo:
            command: ["sleep", "30"]
          charlie:
            command: ["sleep", "30"]
    "#})?;
    let now = crate::render::now_unix_ms();
    share(
        &mut app,
        &[0, 1],
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Granted,
            Some("own"),
            &[],
            Some("own"),
            now,
        )),
    );

    // Three rows hold `bravo` and its note, then `charlie`.
    app.state.selected_service = 1;
    let frame = draw_list_rows(&mut app, 3);
    let charlie = find(&frame, "charlie")?;
    assert_eq!(find(&frame, "bravo")?.y + 2, charlie.y);
    for hit in &app.hits.service_names {
        assert!(row_text(&frame, hit.item.y).contains(hit.service.as_str()));
    }
    click(&mut app, charlie);
    assert_eq!(selected(&app), Some("charlie"));

    // In two rows a queued start keeps its place rather than its holder.
    app.source.set_reservation(
        "desk",
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Waiting { position: 2 },
            Some("feature-x"),
            &["bugfix-y", "own"],
            Some("own"),
            now,
        )),
    );
    app.state.selected_service = 1;
    let frame = draw_list_rows(&mut app, 2);
    find(&frame, "2/2 in queue")?;
    assert!(find(&frame, "held by").is_err());
    Ok(())
}

/// A holder with the longest name a session may have still leaves the pane's second column in
/// view, with this session's place in the queue.
#[tokio::test]
async fn a_long_holder_name_leaves_the_place_in_view() -> eyre::Result<()> {
    let mut app = shared_app(1)?;
    let holder = "h".repeat(63);
    app.source.set_reservation(
        "desk",
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Waiting { position: 1 },
            Some(&holder),
            &["own"],
            Some("own"),
            crate::render::now_unix_ms(),
        )),
    );
    let frame = draw(&mut app);
    let place = find(&frame, "Place")?;
    assert!(row_text(&frame, place.y).contains("1/1"));
    find(&frame, "Queue")?;
    Ok(())
}

/// On an 80-column terminal the reservation pane is one column wide, which takes the whole
/// pane, so the holder and this session's place show in full.
#[tokio::test]
async fn a_narrow_pane_gives_its_one_column_the_whole_width() -> eyre::Result<()> {
    let mut app = shared_app(1)?;
    app.source.set_reservation(
        "desk",
        Ok(crate::reservation::test_reply(
            micromux::ReservationState::Waiting { position: 1 },
            Some("payments-fix"),
            &["own"],
            Some("own"),
            crate::render::now_unix_ms(),
        )),
    );
    let area = Rect::new(0, 0, 80, HEIGHT);
    let mut frame = Buffer::empty(area);
    ratatui::widgets::Widget::render(&mut app, area, &mut frame);
    let holder = find(&frame, "Holder")?;
    assert!(row_text(&frame, holder.y).contains("payments-fix"));
    let place = find(&frame, "Place")?;
    assert!(row_text(&frame, place.y).contains("1/1"));
    Ok(())
}
