//! TUI shell: widget list + overlay callback + mouse selection.
//!
//! Mouse capture is enabled for:
//! - Click-drag text selection in the log area (character, word, line, block modes)
//! - Scrollbar dragging (click + drag to scroll)
//! - Scroll wheel for scrolling
//! - Selection persists and extends during scroll/auto-scroll
//!
//! Selection is copied to clipboard via OSC 52 on mouse release.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::connection::{RawConnection, SocketConnection, TypedConnection};
use crate::console::Console;
use crate::protocol::Protocol;
use tui_input::Input;

/// Poll/single-fd and read-buffer fill.
const POLL_FDS_COUNT: u64 = 1;
const READ_FILL: u8 = 0;
/// Layout: the inner margin, chunk indexes, history start.
const INNER_MARGIN: u16 = 1;
const INPUT_CHUNK_INDEX: usize = 1;
const LOG_CHUNK_INDEX: usize = 0;
const HISTORY_START: usize = 0;
/// Column origin / wrap-offset start (tuple-element and assignment
/// positions the trivial rules do not reach).
const COLUMN_START: u16 = 0;
const COLUMN_START_USIZE: usize = 0;
const WRAP_OFFSET_START: usize = 0;
/// The unscrolled offset.
const SCROLL_TOP: u16 = 0;
/// Else-arm length floors.
const LINE_LEN_FLOOR: usize = 0;
/// Scrollbar track minimum height.
const SCROLL_TRACK_MIN_H: usize = 1;
/// A confirmed single click.
const CLICK_SINGLE: u32 = 1;
/// Scrollbar button height.
const SB_BUTTON_H: u16 = 1;
/// Scrollbar right padding.
const SB_RIGHT_PAD: u16 = 1;


/// Scroll offsets and steps: the unscrolled offset, per-key steps, and
/// the poll pacing with/without auto-scroll.
const SCROLL_STEP_FAST: u16 = 3;
const SCROLL_STEP_JUMP: u16 = 5;
const AUTO_SCROLL_POLL_MS: u64 = 30;
const IDLE_POLL_MS: u64 = 100;
/// Mouse tracking: origin, click counting, double-click window.
const SCREEN_ORIGIN: (u16, u16) = (0, 0);
const DOUBLE_CLICK_WINDOW_MS: u64 = 500;
/// Terminal interrogation: the tty, the size query, the reply framing.
const TTY_PATH: &str = "/dev/tty";
const SIZE_QUERY: &[u8] = b"\x1b[18t";
const SIZE_RESP_PREFIX: &str = "\x1b[8;";
const SIZE_RESP_SUFFIX: char = 't';
/// Env vars sizing heuristics may consult.
const COLUMNS_ENV_VAR: &str = "COLUMNS";
const LINES_ENV_VAR: &str = "LINES";
/// Input polling: interval, readiness, and the read buffer.
const INPUT_POLL_INTERVAL_MS: i32 = 15;
const READ_BUFFER_SIZE: usize = 32;
/// Dimensions: zero means "no size yet"; the fallback when nothing
/// better is known.
const FALLBACK_TERMINAL_SIZE: (u16, u16) = (80, 24);
/// Grid coordinates and offsets.
/// Wrapping: the continuation marker and its fill/newline chars, tab
/// handling, control-char replacement.
const CONTINUATION_MARKER: &str = "↪ ";
const CONT_FILL: char = ' ';
const NEWLINE: char = '\n';
const TAB: char = '\t';
const TAB_EXPANSION: &str = "    ";
const CONTROL_FILL: char = ' ';
const CARRIAGE_RETURN: char = '\r';
/// Layout: inner margin, input rows, log minimum, chunk index, title,
/// cursor blink.
const INPUT_ROWS: u16 = 3;
const LOG_MIN_ROWS: u16 = 3;
const LOG_TITLE: &str = "Log";
const CURSOR_BLINK_INTERVAL_MS: u64 = 600;
/// Scrollbar geometry: right/bottom padding, track minimum height.
const SB_HEIGHT_PAD: u16 = 2;
/// Word scan floor; first row index; row-count floor.
/// The single fd polled for input.
/// How long before "now" the click guard epoch sits (so the first
/// click is never a double).
const CLICK_GUARD_EPOCH_AGO_SECS: u64 = 10;
/// The command-line prompt.
const INPUT_PROMPT: &str = "> ";
/// Width of the continuation marker cells dimmed after wrap.
const CONTINUATION_WIDTH: usize = 2;
/// The commands listing heading; input box title; log chunk index.
const COMMANDS_HEADING: &str = "COMMANDS:";
const INPUT_TITLE: &str = "Input";
/// Line-length floor when the line does not exist.
/// Scrollbar button height.
/// Poll readiness floor (zero or negative: timeout/error).
/// Separator of the size reply's fields.
const SIZE_FIELD_SEPARATOR: char = ';';
/// Command line: the builtin commands, the argument separator, and
/// what the help echo logs.
const COMMAND_EXIT: &str = "exit";
const COMMAND_QUIT: &str = "quit";
const COMMAND_HELP: &str = "help";
const ARG_SEPARATOR: char = ' ';
const HELP_ECHO: &str = "> help";
/// Word navigation: extra characters counted as word characters.
const WORD_EXTRA_CHARS: &str = "-./:%_@~";


/// First log line of the interactive mode.
const INTERACTIVE_HINT: &str = "servatui interactive mode. Type 'help' for commands.";

/// Name constants for servatui's built-in widgets.
pub const WIDGET_LOG: &str = "servatui.log";
pub const WIDGET_INPUT: &str = "servatui.input";
pub const WIDGET_SCROLLBAR: &str = "servatui.scrollbar";

/// The scrollbar as a `WidgetRef` entry so it can live in the widget vec
/// (and therefore stack with the builtin layer instead of always drawing
/// over everything). Clones its state per render — the stateful render
/// API needs `&mut`.
pub struct ScrollbarWidget {
    pub state: ratatui::widgets::ScrollbarState,
}

impl ratatui::widgets::WidgetRef for ScrollbarWidget {
    fn render_ref(&self, area: ratatui::layout::Rect, buf: &mut ratatui::buffer::Buffer) {
        use ratatui::widgets::{Scrollbar, ScrollbarOrientation, StatefulWidget as _};
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .render(area, buf, &mut self.state.clone());
    }
}

/// A named, positioned widget in the render list.
pub struct WidgetEntry {
    pub name: &'static str,
    pub widget: Box<dyn ratatui::widgets::WidgetRef>,
    pub area: ratatui::layout::Rect,
}

/// Log lines, scroll state, and selection state.
///
/// Selection is stored in **content coordinates** (absolute wrapped-line row),
/// not viewport coordinates. This means selection survives scrolling —
/// it stays on the same content even when the viewport moves.
pub struct TuiState {
    pub log_lines: Vec<String>,
    pub scroll_up: u16,
    /// Selection in content (absolute) coordinates.
    /// (start_row, start_col, end_row, end_col). None = no selection.
    pub selection: Option<(usize, usize, usize, usize)>,
    /// Whether the selection is rectangular (Ctrl+drag block select).
    pub selection_rect: bool,
    /// Command history (entered lines), for Ctrl+Up/Ctrl+Down recall.
    pub history: Vec<String>,
    /// Current position in `history` during recall; `None` = not recalling.
    pub history_idx: Option<usize>,
}

impl Default for TuiState {
    fn default() -> Self {
        Self::new()
    }
}

impl TuiState {
    pub fn new() -> Self {
        Self {
            log_lines: vec![INTERACTIVE_HINT.into()],
            scroll_up: 0,
            selection: None,
            selection_rect: false,
            history: Vec::new(),
            history_idx: None,
        }
    }
}

/// Selection mode based on click count.
#[derive(Clone, Copy, PartialEq)]
enum ClickMode {
    Char,
    Word,
    Line,
}

/// Tracks mouse interaction state across frames.
///
/// Public for the fuzz harnesses (construct via [`MouseState::default`] and
/// drive it with [`handle_mouse_event`]); the fields stay private.
/// Not stable API.
pub struct MouseState {
    selecting: bool,
    scrollbar_drag: bool,
    click_count: u32,
    last_click_time: Instant,
    last_click_pos: (u16, u16),
    click_mode: ClickMode,
    /// Anchor position in content coordinates (where the drag started).
    anchor: Option<(usize, usize)>,
    /// Auto-scroll direction during drag past viewport edge.
    /// None = no auto-scroll, Some(true) = scroll up, Some(false) = scroll down.
    auto_scroll: Option<bool>,
}

impl Default for MouseState {
    fn default() -> Self {
        Self {
            selecting: false,
            scrollbar_drag: false,
            click_count: 0,
            last_click_time: Instant::now() - Duration::from_secs(CLICK_GUARD_EPOCH_AGO_SECS),
            last_click_pos: SCREEN_ORIGIN,
            click_mode: ClickMode::Char,
            anchor: None,
            auto_scroll: None,
        }
    }
}

/// Characters that are part of a "word" (matching VTE/gnome-terminal defaults).
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || WORD_EXTRA_CHARS.contains(c)
}

/// Find word boundaries around col in the given line.
/// If col points at a non-word character, selects just that character.
fn word_boundaries(line: &str, col: usize) -> (usize, usize) {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() || col >= chars.len() {
        return (col, col);
    }
    // Non-word char: select just this character
    if !is_word_char(chars[col]) {
        return (col, col + 1);
    }
    let mut start = col;
    let mut end = col;
    while start > 0 && is_word_char(chars[start - 1]) {
        start -= 1;
    }
    while end < chars.len() && is_word_char(chars[end]) {
        end += 1;
    }
    (start, end)
}

/// Read terminal size from COLUMNS and LINES environment variables.
/// Returns None if either is missing, invalid, or zero.
/// Inside nested containers (podman inside toolbox), ioctl(TIOCGWINSZ)
/// returns the intermediate PTY's size. The shell updates $COLUMNS/$LINES
/// on SIGWINCH, and these propagate correctly through container boundaries.
fn terminal_size_from_env() -> Option<(u16, u16)> {
    let cols = std::env::var(COLUMNS_ENV_VAR).ok()?;
    let lines = std::env::var(LINES_ENV_VAR).ok()?;
    parse_terminal_size(&cols, &lines)
}

/// Parse COLUMNS and LINES strings into a size. Returns None if invalid or zero.
fn parse_terminal_size(cols: &str, lines: &str) -> Option<(u16, u16)> {
    let w: u16 = cols.parse().ok()?;
    let h: u16 = lines.parse().ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    Some((w, h))
}

/// Query the terminal emulator directly with `CSI 18 t`. The reply
/// (`CSI 8 ; cols ; rows t`) carries the *true* window size from the outermost
/// emulator, bypassing a frozen kernel PTY (e.g. podman-in-toolbox where
/// `ioctl(TIOCGWINSZ)` never updates after start). Returns `None` if the
/// terminal doesn't answer within ~15 ms. Done while crossterm is idle (top of
/// the render loop, before its `event::read`), so it can't swallow the reply.
#[cfg(unix)]
fn query_csi_18t() -> Option<(u16, u16)> {
    use std::io::{Read, Write};
    use std::os::unix::io::AsRawFd;

    let mut tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(TTY_PATH)
        .ok()?;
    tty.write_all(SIZE_QUERY).ok()?;
    let _ = tty.flush();

    // Wait briefly for the reply (terminals answer in a few ms).
    let mut pfd = libc::pollfd {
        fd: tty.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let nfds = POLL_FDS_COUNT;
    let timeout_ms = INPUT_POLL_INTERVAL_MS;
    // SAFETY: `pfd` refers to the open tty file descriptor and is only
    // accessed by this single poll call.
    if unsafe { libc::poll(&mut pfd, nfds, timeout_ms) } <= 0 {
        return None;
    }

    let mut buf = [READ_FILL; READ_BUFFER_SIZE];
    let n = tty.read(&mut buf).ok()?;
    let resp = std::str::from_utf8(&buf[..n]).ok()?;

    // Reply: CSI 8 ; <rows> ; <cols> t  (xterm reports height before width).
    let inner = resp.strip_prefix(SIZE_RESP_PREFIX)?.strip_suffix(SIZE_RESP_SUFFIX)?;
    let mut it = inner.split(SIZE_FIELD_SEPARATOR);
    let rows: u16 = it.next()?.parse().ok()?;
    let cols: u16 = it.next()?.parse().ok()?;
    Some((cols, rows))
}

/// Throttled `CSI 18 t` result — re-queries at most every 500 ms so the render
/// loop isn't stalled each frame by the synchronous terminal round-trip.
#[cfg(unix)]
fn csi_size_cached() -> Option<(u16, u16)> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    type CsiCache = Option<(Instant, Option<(u16, u16)>)>;
    static CACHE: Mutex<CsiCache> = Mutex::new(None);
    // into_inner is sound: query_csi_18t runs under the lock but only
    // replaces the cache entry WHOLE — a panic inside it cannot leave the
    // Option half-written, so the worst case is a stale entry (one extra
    // terminal probe next call).
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let stale =
        matches!(*guard, Some((t, _)) if now.duration_since(t) >= Duration::from_millis(DOUBLE_CLICK_WINDOW_MS));
    if stale || guard.is_none() {
        *guard = Some((now, query_csi_18t()));
    }
    (*guard).and_then(|(_, s)| s)
}

/// Detect terminal size. Prefers a direct `CSI 18 t` query of the terminal
/// emulator (which reflects live resizes even when the kernel PTY is frozen in
/// nested containers), then falls back to the ioctl via crossterm, then env.
fn detect_terminal_size() -> (u16, u16) {
    #[cfg(unix)]
    if let Some(size) = csi_size_cached() {
        return size;
    }
    crossterm::terminal::size()
        .ok()
        .filter(|&(w, h)| w > 0 && h > 0)
        .or_else(terminal_size_from_env)
        .unwrap_or(FALLBACK_TERMINAL_SIZE)
}

/// A ratatui backend wrapper that reports [`detect_terminal_size`] from its
/// `size()`. ratatui's per-draw `autoresize()` reads the backend size to size
/// its buffer — so by reporting the `CSI 18 t` size here (instead of the
/// crossterm `ioctl`, which is frozen in nested containers), the whole frame
/// resizes correctly. Every other call delegates to the inner backend.
#[cfg(feature = "tui")]
struct SizeOverrideBackend<B> {
    inner: B,
}

#[cfg(feature = "tui")]
impl<B: ratatui::backend::Backend> ratatui::backend::Backend for SizeOverrideBackend<B> {
    fn draw<'a, I>(&mut self, content: I) -> std::io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.inner.draw(content)
    }
    fn append_lines(&mut self, n: u16) -> std::io::Result<()> {
        self.inner.append_lines(n)
    }
    fn hide_cursor(&mut self) -> std::io::Result<()> {
        self.inner.hide_cursor()
    }
    fn show_cursor(&mut self) -> std::io::Result<()> {
        self.inner.show_cursor()
    }
    fn get_cursor_position(&mut self) -> std::io::Result<ratatui::layout::Position> {
        self.inner.get_cursor_position()
    }
    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        pos: P,
    ) -> std::io::Result<()> {
        self.inner.set_cursor_position(pos)
    }
    fn clear(&mut self) -> std::io::Result<()> {
        self.inner.clear()
    }
    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> std::io::Result<()> {
        self.inner.clear_region(clear_type)
    }
    fn size(&self) -> std::io::Result<ratatui::layout::Size> {
        let (w, h) = detect_terminal_size();
        Ok(ratatui::layout::Size::new(w, h))
    }
    fn window_size(&mut self) -> std::io::Result<ratatui::backend::WindowSize> {
        self.inner.window_size()
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Copy text to clipboard via OSC 52 escape sequence.
/// No-op when stdout is not a terminal (e.g. piped output, test harnesses).
fn osc52_copy(text: &str) {
    use base64::{engine::general_purpose, Engine};
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return;
    }
    let encoded = general_purpose::STANDARD.encode(text);
    let _ = write!(std::io::stdout(), "\x1b]52;c;{}\x1b\\", encoded);
    let _ = std::io::stdout().flush();
}

/// Paste from clipboard via OSC 52 read request.
/// The terminal responds with the clipboard content, which arrives as terminal
/// input. This sends the request; the response needs to be handled separately.
/// No-op when stdout is not a terminal.
fn osc52_paste() {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return;
    }
    let _ = write!(std::io::stdout(), "\x1b]52;c;?\x1b\\");
    let _ = std::io::stdout().flush();
}

/// Extract selected text from all wrapped lines (content coordinates).
/// Returns `(content, indent_len)`: the row with any "↪ " continuation indent
/// stripped, plus the number of display columns that indent occupied.
/// Selection columns are display coordinates (they include the indent), so
/// callers must subtract `indent_len` to index into `content`.
fn row_content(row: &str) -> (&str, usize) {
    const INDENT: &str = "↪ ";
    match row.strip_prefix(INDENT) {
        Some(content) => (content, INDENT.chars().count()),
        None => (row, COLUMN_START as usize),
    }
}

/// Wrap `line` to `width` columns, prefixing continuation rows with `indent`,
/// returning `(display_row, offset)` pairs where `offset` is the character
/// position within `line` at which the row's content begins.
///
/// Runs the same public textwrap pipeline `textwrap::wrap` uses
/// (`find_words` → `split_words` → `break_words` → wrap algorithm), so the
/// rows are byte-identical to `wrap`'s output; the word slices carry exact
/// source positions, which `wrap`'s returned strings do not.
#[cfg(feature = "tui")]
fn wrap_with_offsets(line: &str, width: usize, indent: &str) -> Vec<(String, usize)> {
    use textwrap::core::{break_words, display_width};
    use textwrap::word_splitters::split_words;
    use textwrap::{WordSeparator, WordSplitter, WrapAlgorithm};

    let line_widths = [width, width.saturating_sub(display_width(indent))];
    let separator = WordSeparator::new();
    let splitter = WordSplitter::HyphenSplitter;
    let words = split_words(separator.find_words(line), &splitter);
    let broken = break_words(words, line_widths[INPUT_CHUNK_INDEX]);
    let groups = WrapAlgorithm::new().wrap(&broken, &line_widths);

    let base = line.as_ptr() as usize;
    let mut rows = Vec::new();
    for (i, group) in groups.iter().enumerate() {
        let (start, end) = match (group.first(), group.last()) {
            (Some(f), Some(l)) => (
                f.word.as_ptr() as usize - base,
                l.word.as_ptr() as usize - base + l.word.len(),
            ),
            _ => {
                // Empty group (e.g. leading-whitespace lines): an empty row.
                rows.push((String::new(), WRAP_OFFSET_START));
                continue;
            }
        };
        let content = &line[start..end];
        let offset = line[..start].chars().count();
        let display = if i == 0 {
            content.to_string()
        } else {
            format!("{indent}{content}")
        };
        rows.push((display, offset));
    }
    if rows.is_empty() {
        rows.push((String::new(), WRAP_OFFSET_START));
    }
    rows
}

/// Original-line character column for a display `(row, col)` position: the
/// row's content offset plus the column within the row's content (the "↪ "
/// indent is not part of the content). Rectangular selection columns live in
/// these original-line coordinates.
fn orig_col(wrapped: &[String], offsets: &[usize], row: usize, display_col: usize) -> usize {
    let indent = wrapped.get(row).map(|w| row_content(w).1).unwrap_or(0);
    offsets.get(row).copied().unwrap_or(0) + display_col.saturating_sub(indent)
}

/// Strips ↪ prefixes and reinserts the space consumed at each wrap, so the
/// copied text matches the original line. Continuation rows (same original
/// line) are joined with a single space; different original lines are
/// separated by a newline.
pub fn extract_selection(
    wrapped: &[String],
    offsets: &[usize],
    sr: usize,
    sc: usize,
    er: usize,
    ec: usize,
    rect: bool,
) -> String {
    let (sr, sc, er, ec) = if (sr, sc) > (er, ec) {
        (er, ec, sr, sc)
    } else {
        (sr, sc, er, ec)
    };
    let mut result = String::new();

    if rect {
        // Rectangular selection is content-based: the columns are positions in
        // the ORIGINAL logical line, not screen columns. Each row in the span
        // contributes the characters whose original position falls in
        // [cmin, cmax); rows that don't reach the column contribute a blank
        // line, preserving the box's shape.
        let (cmin, cmax) = (sc.min(ec), sc.max(ec));
        for row in sr..=er {
            if row >= wrapped.len() {
                break;
            }
            let (content, _) = row_content(&wrapped[row]);
            let chars: Vec<char> = content.chars().collect();
            let off = offsets.get(row).copied().unwrap_or(0);
            let start = cmin.max(off);
            let end = cmax.min(off + chars.len());
            if start < end {
                result.extend(&chars[start - off..end - off]);
            }
            if row < er {
                result.push(NEWLINE);
            }
        }
    } else {
        for row in sr..=er {
            if row >= wrapped.len() {
                break;
            }
            let (content, indent) = row_content(&wrapped[row]);
            let chars: Vec<char> = content.chars().collect();
            let col_start = if row == sr {
                sc.saturating_sub(indent).min(chars.len())
            } else {
                LINE_LEN_FLOOR
            };
            let col_end = if row == er {
                ec.saturating_sub(indent).min(chars.len())
            } else {
                chars.len()
            };
            if col_start < col_end {
                result.extend(&chars[col_start..col_end]);
            }
            if row < er {
                // A continuation row is the same original line, wrapped: reinsert
                // the space textwrap consumed at the break. A non-continuation row
                // is a different original line → newline.
                let next_cont = wrapped
                    .get(row + 1)
                    .map(|l| l.starts_with(CONTINUATION_MARKER))
                    .unwrap_or(false);
                result.push(if next_cont { CONT_FILL } else { NEWLINE });
            }
        }
    }
    result
}

/// A widget that renders pre-wrapped log lines with optional selection highlight.
///
/// Public (with public fields) for the fuzz harnesses; not stable API.
pub struct LogWidget {
    pub lines: Vec<String>,
    /// Selection in content coordinates.
    pub selection: Option<(usize, usize, usize, usize)>,
    /// Content row of the first visible line (viewport offset).
    pub viewport_start: usize,
    /// Whether selection is rectangular.
    pub rect: bool,
    /// Per content row: char offset into its original line (content coords).
    pub offsets: Vec<usize>,
    /// Border title (includes the scroll indicator).
    pub title: String,
}

impl ratatui::widgets::WidgetRef for LogWidget {
    fn render_ref(&self, area: ratatui::layout::Rect, buf: &mut ratatui::buffer::Buffer) {
        use ratatui::style::{Color, Modifier, Style};
        use ratatui::widgets::{Block, Borders, Clear, Widget as _};

        let gray = Style::default().fg(Color::DarkGray);

        // The log owns its whole chrome — clear + bordered block — so the
        // complete box participates in widget stacking: raising the builtin
        // layer redraws border and content over lower layers.
        Clear.render(area, buf);
        Block::default()
            .borders(Borders::ALL)
            .title(self.title.as_str())
            .render(area, buf);

        let inner = area.inner(ratatui::layout::Margin {
            horizontal: INNER_MARGIN,
            vertical: INNER_MARGIN,
        });

        // Selection in ordered form (top-left to bottom-right)
        let sel = self.selection.map(|(sr, sc, er, ec)| {
            if (sr, sc) > (er, ec) {
                (er, ec, sr, sc)
            } else {
                (sr, sc, er, ec)
            }
        });

        for (row, line) in self.lines.iter().enumerate() {
            if row >= inner.height as usize {
                break;
            }
            let content_row = self.viewport_start + row;
            let is_cont = line.starts_with(CONTINUATION_MARKER);
            let y = inner.y + row as u16;
            let chars: Vec<char> = line.chars().collect();

            for (col, ch) in chars.iter().enumerate() {
                if col >= inner.width as usize {
                    break;
                }
                let x = inner.x + col as u16;

                // Check selection using content_row directly (no viewport translation needed)
                let is_selected = match sel {
                    Some((sr, sc, er, ec)) if self.rect => {
                        // Content-based rectangle: highlight chars whose
                        // ORIGINAL-line position is in [cmin, cmax). The "↪ "
                        // indent is a marker, never part of the content.
                        let (cmin, cmax) = (sc.min(ec), sc.max(ec));
                        if content_row >= sr && content_row <= er {
                            let indent = row_content(line).1;
                            if col >= indent {
                                let o = self.offsets.get(content_row).copied().unwrap_or(0)
                                    + (col - indent);
                                o >= cmin && o < cmax
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    }
                    Some((sr, sc, er, ec)) => {
                        if content_row > sr && content_row < er {
                            true
                        } else if content_row == sr && content_row == er {
                            col >= sc && col < ec
                        } else if content_row == sr {
                            col >= sc
                        } else if content_row == er {
                            col < ec
                        } else {
                            false
                        }
                    }
                    None => false,
                };

                if let Some(cell) = buf.cell_mut((x, y)) {
                    let _cell = cell.set_char(*ch);
                    if is_selected {
                        let _cell =
                            cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
                    } else if is_cont && col < CONTINUATION_WIDTH {
                        let _cell = cell.set_style(gray);
                    }
                }
            }
        }
    }
}

/// Run the TUI client without an overlay callback.
///
/// # Deprecated
///
/// To be removed after **October 26**. Use [`run_tui_with_events`] — or the
/// `servatui-display` crate's `Display::run`, which builds on it — instead.
#[deprecated(
    since = "0.7.1",
    note = "replaced by run_tui_with_events (or the servatui-display crate); removal scheduled after October 26"
)]
#[cfg(feature = "tui")]
pub fn run_tui(socket: &Path, protocols: &[Protocol]) -> Result<(), String> {
    run_tui_with_overlay(socket, protocols, |_| {})
}

/// Run the TUI over any connection the connector opens — the
/// embedder that speaks something other than a socket path.
#[cfg(feature = "tui")]
pub fn run_tui_with_connector(
    connect: Connector<'_>,
    protocols: &[Protocol],
) -> Result<(), String> {
    let builtin = BuiltinTui::with_connector(connect, protocols);
    run_tui_managed(
        std::rc::Rc::new(std::cell::RefCell::new(builtin)),
        |_| {},
        |_| false,
    )
}

/// Run the TUI client with an overlay callback.
#[cfg(feature = "tui")]
pub fn run_tui_with_overlay<F>(
    socket: &Path,
    protocols: &[Protocol],
    on_overlay: F,
) -> Result<(), String>
where
    F: FnMut(&mut Vec<WidgetEntry>),
{
    run_tui_with_events(socket, protocols, on_overlay, |_| false)
}

/// Run the TUI client with an overlay callback and an event hook.
///
/// The event hook is consulted for every terminal event BEFORE the builtin
/// handling (input line, log selection, scrollbar). Returning `true`
/// swallows the event: the builtin handling is skipped entirely. This is
/// the integration point for event-routing layers on top of servatui
/// (see the `servatui-display` crate); unhandled events fall through so a
/// plain embedder behaves exactly like [`run_tui_with_overlay`].
#[cfg(feature = "tui")]
pub fn run_tui_with_events<F, G>(
    socket: &Path,
    protocols: &[Protocol],
    on_overlay: F,
    on_event: G,
) -> Result<(), String>
where
    F: FnMut(&mut Vec<WidgetEntry>),
    G: FnMut(&crossterm::event::Event) -> bool,
{
    let builtin = BuiltinTui::new(socket, protocols);
    run_tui_managed(
        std::rc::Rc::new(std::cell::RefCell::new(builtin)),
        on_overlay,
        on_event,
    )
}

/// Like [`run_tui_with_events`], but the caller supplies the (shared)
/// builtin TUI — this is how the `servatui-display` crate routes the
/// builtin's events through its builtin DisplayLayer while the very same
/// state keeps rendering the log/input/scrollbar.
pub fn run_tui_managed<F, G>(
    builtin: std::rc::Rc<std::cell::RefCell<BuiltinTui<'_>>>,
    mut on_overlay: F,
    mut on_event: G,
) -> Result<(), String>
where
    F: FnMut(&mut Vec<WidgetEntry>),
    G: FnMut(&crossterm::event::Event) -> bool,
{
    use crossterm::event::EnableMouseCapture;
    use crossterm::execute;
    use crossterm::terminal::{enable_raw_mode, EnterAlternateScreen};
    use ratatui::{backend::CrosstermBackend, Terminal};

    // Restore on every abnormal path (signals, panics) — not just the
    // normal-exit one below. Installed before the modes are enabled so
    // a failure halfway through setup is also covered.
    let _guard = crate::terminal_restore::TerminalGuard::install();

    enable_raw_mode().map_err(|e| e.to_string())?;
    execute!(std::io::stdout(), EnterAlternateScreen, EnableMouseCapture)
        .map_err(|e| e.to_string())?;
    let _flushed = std::io::stdout().flush().ok();

    let backend = SizeOverrideBackend {
        inner: CrosstermBackend::new(std::io::stdout()),
    };
    let mut terminal = Terminal::new(backend).map_err(|e| e.to_string())?;

    let result = tui_loop(
        &mut terminal,
        builtin.as_ref(),
        &mut TuiHooks {
            on_overlay: &mut on_overlay,
            on_event: &mut on_event,
        },
    );

    // The guard's Drop also restores (idempotent) — this explicit call
    // just ensures the farewell lands on the main screen.
    crate::terminal_restore::restore_terminal();
    println!("Goodbye.");
    result
}

/// Cached viewport info for mouse coordinate translation.
///
/// Public (with public fields) for the fuzz harnesses; not stable API.
pub struct ViewportCache {
    pub log_area: ratatui::layout::Rect,
    pub log_inner: ratatui::layout::Rect,
    pub viewport_start: usize,
    pub total_wrapped: usize,
    pub wrapped: Vec<String>,
    /// Per wrapped row: char offset into its original line (content coords).
    pub offsets: Vec<usize>,
}

/// The two embedder hooks `tui_loop` consults: the per-frame overlay
/// callback and the per-event swallow callback.
struct TuiHooks<'a> {
    on_overlay: &'a mut dyn FnMut(&mut Vec<WidgetEntry>),
    on_event: &'a mut dyn FnMut(&crossterm::event::Event) -> bool,
}

#[cfg(feature = "tui")]
/// The builtin TUI (log + input line + scrollbar + their behavior) as one
/// object, so the same code can run either directly inside `tui_loop` or
/// inside a display layer (the `servatui-display` crate wraps a shared
/// instance as its builtin `servatui_display` layer — the builtin is then
/// an ordinary layer, not a special case in the router).
///
/// Shared via `Rc<RefCell<BuiltinTui>>` when a display drives it.
/// How the TUI opens the connection a command runs on: one
/// connection per command, whatever transport the embedder speaks —
/// a socket path, a TCP address, anything that answers the wire.
pub type Connector<'a> = Box<dyn FnMut() -> Result<Box<dyn RawConnection>, String> + 'a>;

pub struct BuiltinTui<'a> {
    /// Log lines, scroll state, selection, and command history.
    pub state: TuiState,
    input: tui_input::Input,
    completion: CompletionState,
    mouse: MouseState,
    connect: Connector<'a>,
    protocols: &'a [Protocol],
    vp: Option<ViewportCache>,
    exit_requested: bool,
}

impl<'a> BuiltinTui<'a> {
    /// The TUI over a socket path: one Unix connection per command,
    /// as the framework serves it.
    pub fn new(socket: &'a Path, protocols: &'a [Protocol]) -> Self {
        Self::with_connector(
            Box::new(move || {
                SocketConnection::connect(socket)
                    .map(|conn| Box::new(conn) as Box<dyn RawConnection>)
            }),
            protocols,
        )
    }

    /// The TUI over any connection the connector opens — one per
    /// command, whatever transport the embedder speaks.
    pub fn with_connector(connect: Connector<'a>, protocols: &'a [Protocol]) -> Self {
        Self {
            state: TuiState::new(),
            input: tui_input::Input::default(),
            completion: CompletionState::default(),
            mouse: MouseState::default(),
            connect,
            protocols,
            vp: None,
            exit_requested: false,
        }
    }

    /// The current input-line text.
    pub fn input_value(&self) -> &str {
        self.input.value()
    }

    /// Whether a handled event asked to leave the TUI (exit/quit/Ctrl+D).
    pub fn exit_requested(&self) -> bool {
        self.exit_requested
    }

    /// Poll interval for the event loop: shorter while auto-scrolling.
    pub fn poll_ms(&self) -> u64 {
        if self.mouse.auto_scroll.is_some() {
            AUTO_SCROLL_POLL_MS
        } else {
            IDLE_POLL_MS
        }
    }

    /// The builtin event handling (input line, completion, history, log
    /// scrolling/selection, command execution). Returns `true` when the
    /// event was consumed — key presses and mouse events always are;
    /// everything else (non-press keys, resize, focus) is left for others.
    ///
    /// # Panics
    ///
    /// Panics on internal invariant violation while navigating history.
    pub fn handle_event(&mut self, ev: &crossterm::event::Event) -> bool {
        use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
        use tui_input::backend::crossterm::EventHandler;

        let Event::Key(key) = ev else {
            let Event::Mouse(m) = ev else { return false };
            if let Some(vp) = &self.vp {
                handle_mouse_event(*m, &mut self.state, &mut self.mouse, vp);
            }
            return true;
        };
        if key.kind != KeyEventKind::Press {
            return false;
        }

        let state = &mut self.state;
        let input = &mut self.input;
        let completion = &mut self.completion;

        // Any key other than Tab confirms the whole input line (including
        // a flashing, unconfirmed suggestion tail). Esc is the other
        // exception: it DELETES the tail instead of confirming it, so it
        // must not pass the gate first.
        if key.code != KeyCode::Tab && key.code != KeyCode::Esc {
            confirm_all(input, completion);
        }
        match key.code {
            KeyCode::PageUp => {
                state.scroll_up = state.scroll_up.saturating_add(SCROLL_STEP_JUMP);
            }
            KeyCode::PageDown => {
                state.scroll_up = state.scroll_up.saturating_sub(SCROLL_STEP_JUMP);
            }
            KeyCode::Home => {
                state.scroll_up = u16::MAX;
            }
            KeyCode::End => {
                state.scroll_up = SCROLL_TOP;
            }
            KeyCode::Up if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                state.scroll_up = state.scroll_up.saturating_add(1);
            }
            KeyCode::Down if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                state.scroll_up = state.scroll_up.saturating_sub(1);
            }
            KeyCode::Char('d')
                if key.modifiers.contains(KeyModifiers::CONTROL) && input.value().is_empty() =>
            {
                self.exit_requested = true;
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                input.reset();
                state.history_idx = None;
                confirm_all(input, completion);
            }
            KeyCode::Esc => {
                esc_unconfirmed(input, completion);
            }
            KeyCode::Tab => {
                tab_complete(input, completion, self.protocols);
            }
            KeyCode::Enter => {
                let line = input.value().to_string();
                input.reset();
                confirm_all(input, completion);
                state.history_idx = None;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return true;
                }
                if trimmed == COMMAND_EXIT || trimmed == COMMAND_QUIT {
                    self.exit_requested = true;
                    return true;
                }
                if trimmed == COMMAND_HELP {
                    state.log_lines.push(HELP_ECHO.into());
                    state.log_lines.push(COMMANDS_HEADING.into());
                    for p in self.protocols {
                        state.log_lines.push(format!("  {:<12} {}", p.name, p.help));
                    }
                    state.scroll_up = SCROLL_TOP;
                    state.selection = None; // Clear on new output
                    return true;
                }

                state.history.push(line.clone());
                state.log_lines.push(format!("> {trimmed}"));
                state.scroll_up = SCROLL_TOP;
                state.selection = None; // Clear on new output

                let (cmd_name, args) = match trimmed.split_once(ARG_SEPARATOR) {
                    Some((n, r)) => (n, r),
                    None => (trimmed, ""),
                };

                let proto = match self.protocols.iter().find(|p| p.name == cmd_name) {
                    Some(p) => p,
                    None => {
                        state.log_lines.push(format!("Unknown: '{cmd_name}'"));
                        return true;
                    }
                };

                match execute_command(proto, args, &mut self.connect) {
                    Ok(output_lines) => state.log_lines.extend(output_lines),
                    Err(e) => state.log_lines.push(format!("Error: {e}")),
                }
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if !state.history.is_empty() {
                    state.history_idx = Some(match state.history_idx {
                        Some(HISTORY_START) => HISTORY_START,
                        Some(i) => i - 1,
                        None => state.history.len() - 1,
                    });
                    *input = tui_input::Input::new(
                        state.history[state.history_idx.expect("set in this branch")].clone(),
                    );
                    confirm_all(input, completion);
                }
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::CONTROL) => {
                match state.history_idx {
                    Some(i) if i + 1 < state.history.len() => {
                        let new_idx = i + 1;
                        state.history_idx = Some(new_idx);
                        *input = tui_input::Input::new(state.history[new_idx].clone());
                        confirm_all(input, completion);
                    }
                    _ => {
                        state.history_idx = None;
                        input.reset();
                    }
                }
            }
            _ => {
                let _ = input.handle_event(&crossterm::event::Event::Key(*key));
                // The just-inserted edit is confirmed too: the boundary
                // must never lag the last typed char.
                confirm_all(input, completion);
            }
        }
        true
    }

    /// Poll-timeout work: auto-scroll the log while a drag is held past
    /// the viewport edge, extending the selection.
    pub fn on_poll_timeout(&mut self) {
        let Some(ref vp) = self.vp else { return };
        let Some(scroll_up_dir) = self.mouse.auto_scroll else {
            return;
        };
        if !self.mouse.selecting {
            return;
        }
        let state = &mut self.state;
        let mouse = &mut self.mouse;
        let max_scroll = vp
            .total_wrapped
            .saturating_sub(vp.log_inner.height as usize);
        if scroll_up_dir {
            // Auto-scroll up (towards older content)
            if (state.scroll_up as usize) < max_scroll {
                state.scroll_up += 1;
            }
            // Extend selection to top of viewport
            let new_start = max_scroll.saturating_sub(state.scroll_up as usize);
            if let Some(anchor) = mouse.anchor {
                update_selection(
                    state,
                    mouse,
                    anchor,
                    (new_start, COLUMN_START as usize),
                    &vp.wrapped,
                    &vp.offsets,
                );
            }
        } else {
            // Auto-scroll down (towards newer content)
            if state.scroll_up > 0 {
                state.scroll_up -= 1;
            }
            // Extend selection to bottom of viewport
            let new_start = max_scroll.saturating_sub(state.scroll_up as usize);
            let bottom_row = new_start + vp.log_inner.height as usize;
            if let Some(anchor) = mouse.anchor {
                update_selection(
                    state,
                    mouse,
                    anchor,
                    (bottom_row, usize::MAX),
                    &vp.wrapped,
                    &vp.offsets,
                );
            }
        }
    }

    /// Build this frame's builtin widgets (log, scrollbar, input line) and
    /// return the cursor position. Also refreshes the viewport cache used
    /// by mouse handling.
    pub fn push_widgets(
        &mut self,
        widgets: &mut Vec<WidgetEntry>,
        area: ratatui::layout::Rect,
        blink_on: bool,
    ) -> (u16, u16) {
        use ratatui::{
            layout::{Constraint, Direction, Layout},
            text::{Line, Span},
            widgets::{Block, Borders, Paragraph, ScrollbarState},
        };

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(LOG_MIN_ROWS),
                Constraint::Length(INPUT_ROWS),
            ])
            .split(area);

        let log_area = chunks[LOG_CHUNK_INDEX];
        let log_inner = log_area.inner(ratatui::layout::Margin {
            horizontal: INNER_MARGIN,
            vertical: INNER_MARGIN,
        });
        let log_height = log_inner.height as usize;
        let inner_width = log_inner.width as usize;

        // Pre-wrap log lines, remembering each row's offset into its
        // original line (content coordinates for rectangular selection).
        let mut wrapped: Vec<String> = Vec::with_capacity(self.state.log_lines.len());
        let mut offsets: Vec<usize> = Vec::with_capacity(self.state.log_lines.len());
        for s in &self.state.log_lines {
            let clean = s
                .rsplit_once(CARRIAGE_RETURN)
                .map(|(_, last)| last)
                .unwrap_or(s);
            // Flatten stray control characters (newlines in gate/command
            // output, BEL, escape bytes, ...) to spaces: a log entry must
            // render as one ordinary wrapped line, never as broken glyphs.
            let clean: String = clean
                .chars()
                .map(|c| {
                    if c.is_control() && c != TAB {
                        CONTROL_FILL
                    } else {
                        c
                    }
                })
                .collect();
            let clean = clean.replace(TAB, TAB_EXPANSION);
            for (row, off) in wrap_with_offsets(&clean, inner_width, CONTINUATION_MARKER) {
                wrapped.push(row);
                offsets.push(off);
            }
        }

        let total_rows = wrapped.len();
        let max_scroll = total_rows.saturating_sub(log_height);
        self.state.scroll_up = (self.state.scroll_up as usize).min(max_scroll) as u16;

        let title = if self.state.scroll_up > 0 {
            format!("Log (\u{2191}{} rows)", self.state.scroll_up)
        } else {
            LOG_TITLE.to_string()
        };

        let start = total_rows
            .saturating_sub(log_height)
            .saturating_sub(self.state.scroll_up as usize);
        let visible: Vec<String> = if total_rows > 0 {
            wrapped[start..].to_vec()
        } else {
            vec![]
        };

        self.vp = Some(ViewportCache {
            log_area,
            log_inner,
            viewport_start: start,
            total_wrapped: total_rows,
            wrapped: wrapped.clone(),
            offsets: offsets.clone(),
        });

        widgets.push(WidgetEntry {
            name: WIDGET_LOG,
            widget: Box::new(LogWidget {
                lines: visible,
                selection: self.state.selection,
                viewport_start: start,
                rect: self.state.selection_rect,
                offsets: offsets.clone(),
                title: title.clone(),
            }),
            // The whole log box (border included) participates in
            // stacking; LogWidget renders its own chrome.
            area: log_area,
        });

        // The scrollbar is part of the builtin layer's widget stack — it
        // rises with the log instead of always drawing on top.
        let sb_scroll = max_scroll.saturating_sub(self.state.scroll_up as usize);
        widgets.push(WidgetEntry {
            name: WIDGET_SCROLLBAR,
            widget: Box::new(ScrollbarWidget {
                state: ScrollbarState::new(max_scroll + 1)
                    .position(sb_scroll)
                    .viewport_content_length(log_height),
            }),
            // Only the column the scrollbar actually paints, so the
            // builtin group's backdrops do not erase the log content.
            area: ratatui::layout::Rect::new(
                log_area.right().saturating_sub(1),
                log_area.y + SB_RIGHT_PAD,
                SB_BUTTON_H,
                log_area.height.saturating_sub(SB_HEIGHT_PAD),
            ),
        });

        let prompt = INPUT_PROMPT;
        let input_area = chunks[INPUT_CHUNK_INDEX];
        let (confirmed_part, ghost) =
            split_confirmed(self.input.value(), self.completion.confirmed);
        let input_line = if ghost.is_empty() {
            Line::from(format!("{prompt}{confirmed_part}"))
        } else {
            // The unconfirmed tail flashes: alternating between hidden and
            // emphasized, toggled by the blink driver in the loop.
            let ghost_style = if blink_on {
                ratatui::style::Style::new().add_modifier(ratatui::style::Modifier::HIDDEN)
            } else {
                ratatui::style::Style::new().add_modifier(ratatui::style::Modifier::REVERSED)
            };
            Line::from(vec![
                Span::raw(format!("{prompt}{confirmed_part}")),
                Span::styled(ghost.to_string(), ghost_style),
            ])
        };
        widgets.push(WidgetEntry {
            name: WIDGET_INPUT,
            widget: Box::new(
                Paragraph::new(input_line)
                    .block(Block::default().borders(Borders::ALL).title(INPUT_TITLE)),
            ),
            area: input_area,
        });

        (
            input_area.x + 1 + prompt.len() as u16 + self.input.visual_cursor() as u16,
            input_area.y + 1,
        )
    }
}

fn tui_loop<B>(
    terminal: &mut ratatui::Terminal<B>,
    builtin: &std::cell::RefCell<BuiltinTui<'_>>,
    hooks: &mut TuiHooks<'_>,
) -> Result<(), String>
where
    B: ratatui::backend::Backend,
{
    use crossterm::event::{self};

    let mut blink_on = true;
    let mut last_blink = Instant::now();

    loop {
        // Slow flash of the unconfirmed suggestion tail (~600ms phase).
        if last_blink.elapsed() >= Duration::from_millis(CURSOR_BLINK_INTERVAL_MS) {
            last_blink = Instant::now();
            blink_on = !blink_on;
        }
        let _frame = terminal
            .draw(|f| {
                let mut widgets: Vec<WidgetEntry> = Vec::new();
                let cursor = builtin
                    .borrow_mut()
                    .push_widgets(&mut widgets, f.area(), blink_on);
                (hooks.on_overlay)(&mut widgets);
                for entry in &widgets {
                    entry.widget.render_ref(entry.area, f.buffer_mut());
                }
                f.set_cursor_position(cursor);
            })
            .map_err(|e| e.to_string())?;

        let poll_ms = builtin.borrow().poll_ms();

        if event::poll(Duration::from_millis(poll_ms)).map_err(|e| e.to_string())? {
            let ev = event::read().map_err(|e| e.to_string())?;

            // Event hook: swallowing an event skips the builtin handling.
            if (hooks.on_event)(&ev) {
                if builtin.borrow().exit_requested() {
                    return Ok(());
                }
                continue;
            }

            if builtin.borrow_mut().handle_event(&ev) && builtin.borrow().exit_requested() {
                return Ok(());
            }
        } else {
            // Poll timeout: handle auto-scroll during drag
            builtin.borrow_mut().on_poll_timeout();
        }
    }
}

/// Input-shell completion state: the input line is split into a CONFIRMED
/// prefix and an unconfirmed tail (e.g. a tab-completion suggestion).
/// Everything past `confirmed` flashes; ESC deletes it; any key other than
/// Tab confirms it; Tab cycles suggestions without confirming them.
#[derive(Default)]
pub(crate) struct CompletionState {
    /// Number of CHARS of `input` that are confirmed.
    pub confirmed: usize,
    /// Index of the currently shown suggestion (None = none shown yet).
    pub index: Option<usize>,
    /// The suggestions `index` refers to, as of the last Tab. When the
    /// list changes between Tabs (live plugin data), rotation
    /// re-anchors on the currently shown suggestion instead of blindly
    /// continuing the index — otherwise the modulo can land on the same
    /// string and the visible suggestion never changes.
    pub suggestions: Vec<String>,
}

/// Split `value` at the `confirmed`-th char (char-boundary safe).
fn split_confirmed(value: &str, confirmed: usize) -> (&str, &str) {
    let byte = value
        .char_indices()
        .nth(confirmed)
        .map(|(b, _)| b)
        .unwrap_or(value.len());
    value.split_at(byte)
}

/// Confirm the whole input line (any key except Tab does this first).
fn confirm_all(input: &mut Input, comp: &mut CompletionState) {
    comp.confirmed = input.value().chars().count();
    comp.index = None;
    comp.suggestions.clear();
}

/// ESC: delete the unconfirmed tail, reset the suggestion cycle.
fn esc_unconfirmed(input: &mut Input, comp: &mut CompletionState) {
    let confirmed: String = input.value().chars().take(comp.confirmed).collect();
    *input = Input::new(confirmed);
    comp.confirmed = input.value().chars().count();
    comp.index = None;
    comp.suggestions.clear();
}

/// Suggestions for the confirmed string, as one flat list the rotation
/// cycles over: the shell's command list (the protocol commands plus the
/// builtin `help`) while the first word is still being typed; the current
/// command's completer once arguments have started.
fn suggestions_for(protocols: &[Protocol], confirmed: &str) -> Vec<String> {
    let first = confirmed.split_whitespace().next().unwrap_or("");
    if confirmed.chars().any(char::is_whitespace) {
        protocols
            .iter()
            .find(|p| p.name == first)
            .and_then(|p| p.completer.as_ref())
            .map(|c| c(confirmed))
            .unwrap_or_default()
    } else if first.is_empty() {
        Vec::new()
    } else {
        let mut names: Vec<String> = protocols
            .iter()
            .filter(|p| p.name.starts_with(first))
            .map(|p| p.name.to_string())
            .collect();
        if COMMAND_HELP.starts_with(first) && !names.iter().any(|n| n == COMMAND_HELP) {
            names.push(COMMAND_HELP.to_string());
        }
        names
    }
}

/// Tab: apply the next suggestion as an UNCONFIRMED tail (flashing).
/// The completer only ever sees the confirmed string, so repeated Tabs cycle
/// through suggestions computed from the same base.
fn tab_complete(input: &mut Input, comp: &mut CompletionState, protocols: &[Protocol]) {
    let confirmed: String = input.value().chars().take(comp.confirmed).collect();
    let options = suggestions_for(protocols, &confirmed);
    let n = options.len();
    if n == 0 {
        comp.index = None;
        comp.suggestions.clear();
        return;
    }
    // One rotation for every source (shell commands incl. help, plugin
    // data): with an UNCHANGED list the index advances cyclically. With
    // a CHANGED list (live plugin data), re-anchor on the currently
    // shown suggestion — modulo the new length — and advance from there,
    // so the visible suggestion always moves.
    let idx = match comp.index {
        None => HISTORY_START,
        Some(i) if comp.suggestions == options => (i + 1) % n,
        Some(i) => {
            let current = comp.suggestions.get(i).cloned();
            let anchor = current
                .and_then(|c| options.iter().position(|s| *s == c))
                .unwrap_or_else(|| i.min(n - 1));
            (anchor + 1) % n
        }
    };
    comp.index = Some(idx);
    comp.suggestions = options;
    let suggestion = comp.suggestions[idx].clone();
    // Apply the suggestion with the cursor at its end (ready to keep
    // typing); the tail before the cursor stays unconfirmed/flashing and
    // repeated Tabs keep cycling from the same confirmed base.
    *input = Input::new(suggestion);
}

/// Update selection based on anchor + current position.
/// The selection always includes BOTH the anchor character and the character
/// under the current position.
fn update_selection(
    state: &mut TuiState,
    mouse: &mut MouseState,
    anchor: (usize, usize),
    current: (usize, usize),
    wrapped: &[String],
    offsets: &[usize],
) {
    // Clamp current col to line width
    let cur_row = current.0.min(wrapped.len().saturating_sub(1));
    // Display length (includes the "↪ " indent): the drag column is a display
    // column, so clamping to the content-only length would clip the last char(s)
    // of a continuation row.
    let line_len = if cur_row < wrapped.len() {
        wrapped[cur_row].chars().count()
    } else {
        LINE_LEN_FLOOR
    };
    let cur_col = current.1.min(line_len);

    match mouse.click_mode {
        ClickMode::Char => {
            // Both anchor and current positions should be included.
            // Use inclusive start + exclusive end, adjusting based on direction.
            if state.selection_rect {
                // Rectangular selection stores ORIGINAL-line columns: the box's
                // x-range must mean the same content position on every row.
                let a_col = orig_col(wrapped, offsets, anchor.0, anchor.1);
                let c_col = orig_col(wrapped, offsets, cur_row, cur_col);
                if (anchor.0, a_col) <= (cur_row, c_col) {
                    state.selection = Some((anchor.0, a_col, cur_row, c_col + 1));
                } else {
                    state.selection = Some((cur_row, c_col, anchor.0, a_col + 1));
                }
            } else if (anchor.0, anchor.1) <= (cur_row, cur_col) {
                // Dragging right/down: anchor is start (inclusive), current is end (inclusive → +1)
                state.selection = Some((anchor.0, anchor.1, cur_row, cur_col + 1));
            } else {
                // Dragging left/up: current is start (inclusive), anchor is end (inclusive → +1)
                state.selection = Some((cur_row, cur_col, anchor.0, anchor.1 + 1));
            }
        }
        ClickMode::Word => {
            if cur_row < wrapped.len() {
                let (_, we) = word_boundaries(&wrapped[cur_row], cur_col);
                state.selection = Some((anchor.0, anchor.1, cur_row, we));
            }
        }
        ClickMode::Line => {
            state.selection = Some((anchor.0, COLUMN_START as usize, cur_row, line_len));
        }
    }
}

/// Process one mouse event against the TUI/selection state.
///
/// Public for the fuzz harnesses; not stable API.
pub fn handle_mouse_event(
    m: crossterm::event::MouseEvent,
    state: &mut TuiState,
    mouse: &mut MouseState,
    vp: &ViewportCache,
) {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};

    let inner = vp.log_inner;
    let area = vp.log_area;

    // Check position zones
    let in_log = m.column >= inner.x
        && m.column < inner.x + inner.width
        && m.row >= inner.y
        && m.row < inner.y + inner.height;

    let scrollbar_col = area.x + area.width - 1;
    let on_scrollbar =
        m.column == scrollbar_col && m.row > area.y && m.row < area.y + area.height - 1;

    // Translate screen to content coordinates
    let content_row = |mouse_row: u16| -> usize {
        let vp_row = mouse_row.saturating_sub(inner.y) as usize;
        vp.viewport_start + vp_row
    };
    let content_col = |mouse_col: u16| -> usize { mouse_col.saturating_sub(inner.x) as usize };

    match m.kind {
        MouseEventKind::ScrollUp if in_log || on_scrollbar => {
            state.scroll_up = state.scroll_up.saturating_add(SCROLL_STEP_FAST);
        }
        MouseEventKind::ScrollDown if in_log || on_scrollbar => {
            state.scroll_up = state.scroll_up.saturating_sub(SCROLL_STEP_FAST);
        }

        MouseEventKind::Down(MouseButton::Left) => {
            if on_scrollbar {
                mouse.scrollbar_drag = true;
                // Fix: top of scrollbar = top of content = high scroll_up
                let track_h = (area.height.saturating_sub(SB_HEIGHT_PAD)) as usize;
                let click_y = (m.row - area.y - 1) as usize;
                let max_scroll = vp.total_wrapped.saturating_sub(inner.height as usize);
                state.scroll_up = max_scroll
                    .saturating_sub(click_y * max_scroll / track_h.max(SCROLL_TRACK_MIN_H))
                    as u16;
                return;
            }

            if !in_log {
                mouse.selecting = false;
                mouse.auto_scroll = None;
                state.selection = None;
                return;
            }

            // Click counting for double/triple click
            let now = Instant::now();
            let same_pos = mouse.last_click_pos == (m.column, m.row);
            let fast = now.duration_since(mouse.last_click_time)
                < Duration::from_millis(DOUBLE_CLICK_WINDOW_MS);

            if same_pos && fast {
                mouse.click_count += 1;
            } else {
                mouse.click_count = CLICK_SINGLE;
            }
            mouse.last_click_time = now;
            mouse.last_click_pos = (m.column, m.row);

            mouse.click_mode = match mouse.click_count {
                1 => ClickMode::Char,
                2 => ClickMode::Word,
                _ => ClickMode::Line,
            };

            mouse.selecting = true;
            mouse.auto_scroll = None;

            let crow = content_row(m.row);
            let ccol = content_col(m.column);

            // Set anchor
            // Rectangular (column) selection is Alt+drag, like VS Code. Decided
            // at mouse-down from the event modifiers (not a sticky flag), so it
            // can't get stuck on after a stray key press.
            let alt = m.modifiers.contains(KeyModifiers::ALT);
            match mouse.click_mode {
                ClickMode::Char => {
                    mouse.anchor = Some((crow, ccol));
                    state.selection_rect = alt;
                    // Rectangular selection anchors in ORIGINAL-line columns.
                    let col = if alt {
                        orig_col(&vp.wrapped, &vp.offsets, crow, ccol)
                    } else {
                        ccol
                    };
                    state.selection = Some((crow, col, crow, col + 1));
                }
                ClickMode::Word => {
                    state.selection_rect = false;
                    if crow < vp.wrapped.len() {
                        // Pass the full wrapped row (with "↪ " indent): the column
                        // is a display column, so the word boundaries must be too.
                        let (ws, we) = word_boundaries(&vp.wrapped[crow], ccol);
                        mouse.anchor = Some((crow, ws));
                        state.selection = Some((crow, ws, crow, we));
                    }
                }
                ClickMode::Line => {
                    state.selection_rect = false;
                    let line_len = if crow < vp.wrapped.len() {
                        vp.wrapped[crow].chars().count()
                    } else {
                        LINE_LEN_FLOOR
                    };
                    mouse.anchor = Some((crow, COLUMN_START_USIZE));
                    state.selection = Some((crow, COLUMN_START as usize, crow, line_len));
                }
            }
        }

        MouseEventKind::Drag(MouseButton::Left) => {
            if mouse.scrollbar_drag {
                if on_scrollbar || m.column == scrollbar_col {
                    let track_h = (area.height.saturating_sub(SB_HEIGHT_PAD)) as usize;
                    // Clamp at the top of the track: the drag may report a
                    // row on (or above) the top border row.
                    let click_y = m.row.saturating_sub(area.y + 1) as usize;
                    let max_scroll = vp.total_wrapped.saturating_sub(inner.height as usize);
                    state.scroll_up = max_scroll
                        .saturating_sub(click_y * max_scroll / track_h.max(SCROLL_TRACK_MIN_H))
                        as u16;
                }
                return;
            }

            if !mouse.selecting {
                return;
            }

            // Check for auto-scroll: mouse above or below viewport
            if m.row < inner.y {
                // Auto-scroll up (toward older content) immediately
                let max_scroll = vp.total_wrapped.saturating_sub(inner.height as usize);
                if (state.scroll_up as usize) < max_scroll {
                    state.scroll_up += 1;
                }
                let new_start = vp
                    .total_wrapped
                    .saturating_sub(inner.height as usize)
                    .saturating_sub(state.scroll_up as usize);
                if let Some(anchor) = mouse.anchor {
                    update_selection(
                        state,
                        mouse,
                        anchor,
                        (new_start, COLUMN_START as usize),
                        &vp.wrapped,
                        &vp.offsets,
                    );
                }
                mouse.auto_scroll = Some(true);
                return;
            } else if m.row >= inner.y + inner.height {
                // Auto-scroll down (toward newer content) immediately
                if state.scroll_up > 0 {
                    state.scroll_up -= 1;
                }
                let new_start = vp
                    .total_wrapped
                    .saturating_sub(inner.height as usize)
                    .saturating_sub(state.scroll_up as usize);
                let bottom_row = new_start + inner.height as usize;
                if let Some(anchor) = mouse.anchor {
                    update_selection(
                        state,
                        mouse,
                        anchor,
                        (bottom_row, usize::MAX),
                        &vp.wrapped,
                        &vp.offsets,
                    );
                }
                mouse.auto_scroll = Some(false);
                return;
            } else {
                mouse.auto_scroll = None;
            }

            // Normal drag within viewport
            let crow = content_row(m.row);
            let ccol = content_col(m.column);
            if let Some(anchor) = mouse.anchor {
                update_selection(state, mouse, anchor, (crow, ccol), &vp.wrapped, &vp.offsets);
            }
        }

        MouseEventKind::Up(MouseButton::Left) => {
            if mouse.scrollbar_drag {
                mouse.scrollbar_drag = false;
                return;
            }

            if mouse.selecting {
                mouse.selecting = false;
                mouse.auto_scroll = None;

                // Copy selection to clipboard
                if let Some((sr, sc, er, ec)) = state.selection {
                    let text = extract_selection(
                        &vp.wrapped,
                        &vp.offsets,
                        sr,
                        sc,
                        er,
                        ec,
                        state.selection_rect,
                    );
                    if !text.is_empty() {
                        osc52_copy(&text);
                    }
                }
            }
        }

        MouseEventKind::Down(MouseButton::Right) => {
            // Right click: extend selection to clicked position
            if in_log && state.selection.is_some() {
                let crow = content_row(m.row);
                let ccol = content_col(m.column);
                if let Some(anchor) = mouse.anchor {
                    update_selection(state, mouse, anchor, (crow, ccol), &vp.wrapped, &vp.offsets);
                    // Copy on extend
                    if let Some((sr, sc, er, ec)) = state.selection {
                        let text = extract_selection(
                            &vp.wrapped,
                            &vp.offsets,
                            sr,
                            sc,
                            er,
                            ec,
                            state.selection_rect,
                        );
                        if !text.is_empty() {
                            osc52_copy(&text);
                        }
                    }
                }
            } else {
                state.selection = None;
            }
        }

        MouseEventKind::Down(MouseButton::Middle) => {
            // Middle click: paste from clipboard
            osc52_paste();
        }

        _ => {}
    }
}

fn execute_command(
    proto: &Protocol,
    args: &str,
    connect: &mut Connector<'_>,
) -> Result<Vec<String>, String> {
    let mut console = TuiBufferConsole::new();
    let mut input_src = crate::console::NoInput;

    let mut conn = match connect() {
        Ok(c) => c,
        Err(e) => {
            if let Some(offline) = &proto.offline {
                offline(args, &mut console)?;
                return Ok(console.lines);
            }
            return Err(e);
        }
    };
    conn.send_typed(&proto.name.to_string())?;
    let _lines = proto.run_client(args, conn.as_mut(), &mut console, &mut input_src)?;
    Ok(console.lines)
}

struct TuiBufferConsole {
    lines: Vec<String>,
}

impl TuiBufferConsole {
    fn new() -> Self {
        Self { lines: Vec::new() }
    }
}

impl Console for TuiBufferConsole {
    fn print_line(&mut self, text: &str) {
        self.lines.push(text.to_string());
    }
    fn print_error(&mut self, text: &str) {
        self.lines.push(format!("Error: {text}"));
    }
}

// ═══════════════════════════════════════════════════════════════
// Tests for mouse selection behavior
// ═══════════════════════════════════════════════════════════════

#[cfg(test)]
#[allow(unknown_lints)] // plain clippy does not know the driver's lints
#[allow(inline_literal)] // scenario content: the literals ARE the test data
mod tests {
    use super::*;

    fn completion_protocol(name: &'static str) -> Protocol {
        crate::Plugin::new(name, "test cmd")
            .parse(|_: &str| Ok(()))
            .client(|_: (), _: &mut dyn crate::Console, _: &mut dyn crate::InputSource| Ok(()))
            .server(|_: ()| Ok(()))
            .client(|_: (), _: &mut dyn crate::Console, _: &mut dyn crate::InputSource| Ok(()))
            .finalize(|| Ok(crate::ShellAction::Continue))
    }

    // ── tab completion: ghost + confirm model ─────────────────────

    fn completing_protocol(name: &'static str, suggestions: Vec<String>) -> Protocol {
        crate::Plugin::new(name, "test cmd")
            .parse(|_: &str| Ok(()))
            .client(|_: (), _: &mut dyn crate::Console, _: &mut dyn crate::InputSource| Ok(()))
            .server(|_: ()| Ok(()))
            .client(|_: (), _: &mut dyn crate::Console, _: &mut dyn crate::InputSource| Ok(()))
            .finalize(|| Ok(crate::ShellAction::Continue))
            .complete(move |confirmed: &str| {
                suggestions
                    .iter()
                    .filter(|s| s.starts_with(confirmed))
                    .cloned()
                    .collect()
            })
    }

    /// The builtin `help` command must be tab-completable like any
    /// protocol command.
    #[test]
    fn tab_suggests_the_builtin_help_command() {
        let protocols = [completion_protocol("status")];
        let mut input = tui_input::Input::new("he".into());
        let mut comp = CompletionState {
            confirmed: 2,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(
            input.value(),
            "help",
            "the builtin help command is completable"
        );
    }

    /// Plugin suggestions rotate on repeated Tabs and wrap around.
    #[test]
    fn tab_rotates_plugin_suggestions_and_wraps() {
        let protocols = [completing_protocol(
            "grant",
            vec!["grant 5".into(), "grant 51".into()],
        )];
        let mut input = tui_input::Input::new("grant ".into());
        let mut comp = CompletionState {
            confirmed: 6,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "grant 5");
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(
            input.value(),
            "grant 51",
            "second Tab rotates to the next suggestion"
        );
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "grant 5", "wraps around");
    }

    /// When the plugin's suggestion list changes between Tabs (live data,
    /// e.g. a poller), the index is taken modulo the new length and
    /// rotation continues in the new list.
    #[test]
    fn tab_keeps_rotating_when_plugin_suggestions_change() {
        let list = std::sync::Arc::new(std::sync::Mutex::new(vec![
            "grant 5".to_string(),
            "grant 51".to_string(),
        ]));
        let l2 = list.clone();
        let protocols = [crate::Plugin::new("grant", "test cmd")
            .parse(|_: &str| Ok(()))
            .client(|_: (), _: &mut dyn crate::Console, _: &mut dyn crate::InputSource| Ok(()))
            .server(|_: ()| Ok(()))
            .client(|_: (), _: &mut dyn crate::Console, _: &mut dyn crate::InputSource| Ok(()))
            .finalize(|| Ok(crate::ShellAction::Continue))
            .complete(move |confirmed: &str| {
                l2.lock()
                    .unwrap()
                    .iter()
                    .filter(|s| s.starts_with(confirmed))
                    .cloned()
                    .collect()
            })];
        let mut input = tui_input::Input::new("grant ".into());
        let mut comp = CompletionState {
            confirmed: 6,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "grant 5");
        // The live list changes underneath: 2 -> 3 suggestions.
        *list.lock().unwrap() = vec![
            "grant 3".to_string(),
            "grant 5".to_string(),
            "grant 7".to_string(),
        ];
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(
            input.value(),
            "grant 7",
            "index modulo the new length, rotation continues (1 -> 2)"
        );
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "grant 3", "wraps in the new list");
    }

    /// Independent rotation check: a THREE-entry plugin list, no live
    /// change — four Tabs must walk 1st -> 2nd -> 3rd -> wrap.
    #[test]
    fn tab_rotates_three_plugin_suggestions_no_live_change() {
        let protocols = [completing_protocol(
            "grant",
            vec!["grant 5".into(), "grant 51".into(), "grant 7".into()],
        )];
        let mut input = tui_input::Input::new("grant ".into());
        let mut comp = CompletionState {
            confirmed: 6,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "grant 5");
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "grant 51");
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "grant 7");
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "grant 5", "wraps");
    }

    /// The same three-entry rotation through the REAL event path
    /// (BuiltinTui::handle_event with actual Tab key presses).
    #[test]
    fn handle_event_rotates_three_plugin_suggestions() {
        let protocols = [completing_protocol(
            "grant",
            vec!["grant 5".into(), "grant 51".into(), "grant 7".into()],
        )];
        let mut tui = BuiltinTui::new(
            std::path::Path::new("/nonexistent-completion-test.sock"),
            &protocols,
        );
        for ch in "grant ".chars() {
            let ev = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(ch),
                crossterm::event::KeyModifiers::NONE,
            ));
            assert!(tui.handle_event(&ev), "typing is consumed");
        }
        let tab = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(tui.handle_event(&tab));
        assert_eq!(tui.input_value(), "grant 5");
        assert!(tui.handle_event(&tab));
        assert_eq!(tui.input_value(), "grant 51");
        assert!(tui.handle_event(&tab));
        assert_eq!(tui.input_value(), "grant 7");
        assert!(tui.handle_event(&tab));
        assert_eq!(tui.input_value(), "grant 5", "wraps");
    }

    #[test]
    fn tab_completes_command_names_as_ghost() {
        let protocols = [completion_protocol("lorem"), completion_protocol("status")];
        let mut input = tui_input::Input::new("lo".into());
        let mut comp = CompletionState {
            confirmed: 2,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "lorem");
        assert_eq!(comp.confirmed, 2, "a suggestion must NOT be confirmed");
        assert_eq!(
            input.cursor(),
            5,
            "cursor moves to the end of the inserted string"
        );
    }

    #[test]
    fn tab_cycles_through_suggestions() {
        let protocols = [
            completion_protocol("lorem"),
            completion_protocol("logout"),
            completion_protocol("low"),
        ];
        let mut input = tui_input::Input::new("lo".into());
        let mut comp = CompletionState {
            confirmed: 2,
            ..Default::default()
        };
        for expected in ["lorem", "logout", "low", "lorem"] {
            tab_complete(&mut input, &mut comp, &protocols);
            assert_eq!(input.value(), expected);
            assert_eq!(comp.confirmed, 2);
        }
    }

    #[test]
    fn plugin_completer_receives_confirmed_string_only() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_c = seen.clone();
        let protocols = [completion_protocol("lorem").complete(move |s: &str| {
            seen_c.lock().unwrap().push(s.to_string());
            vec![format!("{s}alpha"), format!("{s}beta")]
        })];
        let mut input = tui_input::Input::new("lorem a".into());
        let mut comp = CompletionState {
            confirmed: 7,
            ..Default::default()
        };

        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "lorem aalpha", "first suggestion applied");
        assert_eq!(comp.confirmed, 7, "applied suggestion stays unconfirmed");

        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "lorem abeta", "second suggestion cycled in");
        // The completer must have seen the CONFIRMED string both times —
        // never the ghost text from the first suggestion.
        assert_eq!(*seen.lock().unwrap(), vec!["lorem a", "lorem a"]);
    }

    #[test]
    fn esc_trims_to_confirmed() {
        let protocols = [completion_protocol("lorem").complete(|s: &str| vec![format!("{s}xyz")])];
        let mut input = tui_input::Input::new("lorem a".into());
        let mut comp = CompletionState {
            confirmed: 7,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "lorem axyz");

        esc_unconfirmed(&mut input, &mut comp);
        assert_eq!(input.value(), "lorem a", "ESC deletes the unconfirmed part");
        assert_eq!(comp.confirmed, 7);
        assert_eq!(comp.index, None, "cycle resets after ESC");
    }

    #[test]
    fn any_key_confirms_everything() {
        let protocols = [completion_protocol("lorem").complete(|s: &str| vec![format!("{s}xyz")])];
        let mut input = tui_input::Input::new("lorem a".into());
        let mut comp = CompletionState {
            confirmed: 7,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert!(input.value().len() > comp.confirmed);

        confirm_all(&mut input, &mut comp);
        assert_eq!(comp.confirmed, input.value().chars().count());
        assert_eq!(comp.index, None, "cycle resets on confirm");

        // A subsequent tab re-completes from the now-longer confirmed base.
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "lorem axyzxyz");
    }

    #[test]
    fn split_confirmed_is_char_safe() {
        let (a, b) = split_confirmed("aé你bc", 3);
        assert_eq!((a, b), ("aé你", "bc"));
        let (a, b) = split_confirmed("aé你bc", 5);
        assert_eq!((a, b), ("aé你bc", ""));
        let (a, b) = split_confirmed("aé你bc", 0);
        assert_eq!((a, b), ("", "aé你bc"));
    }

    #[test]
    fn tab_without_matches_is_noop() {
        let protocols = [completion_protocol("lorem")];
        let mut input = tui_input::Input::new("zz".into());
        let mut comp = CompletionState {
            confirmed: 2,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "zz");
        assert_eq!(comp.index, None);
    }

    #[test]
    fn args_position_without_completer_is_noop() {
        let protocols = [completion_protocol("lorem")];
        let mut input = tui_input::Input::new("lorem x".into());
        let mut comp = CompletionState {
            confirmed: 8,
            ..Default::default()
        };
        tab_complete(&mut input, &mut comp, &protocols);
        assert_eq!(input.value(), "lorem x");
        assert_eq!(comp.index, None);
    }

    #[test]
    fn completer_defaults_to_none() {
        assert!(completion_protocol("x").completer.is_none());
    }

    fn make_mouse_state() -> MouseState {
        MouseState::default()
    }

    fn make_state(lines: Vec<&str>) -> TuiState {
        TuiState {
            log_lines: lines.into_iter().map(String::from).collect(),
            ..TuiState::new()
        }
    }

    // ── Bug 3 test: leftward drag must include char under mouse ──────

    #[test]
    fn test_leftward_drag_includes_anchor_char() {
        // Drag from col 5 to col 2 on the same row.
        // The selection should include cols 2..=5 (inclusive both ends).
        let mut state = make_state(vec!["ABCDEFGH"]);
        let mut mouse = make_mouse_state();
        mouse.selecting = true;
        mouse.click_mode = ClickMode::Char;
        mouse.anchor = Some((0, 5));

        // Drag to col 2 (leftward)
        let wrapped = state.log_lines.clone();
        update_selection(&mut state, &mut mouse, (0, 5), (0, 2), &wrapped, &[]);

        let (sr, sc, er, ec) = state.selection.unwrap();
        // After ordering: start should be (0, 2), end should be (0, 6)
        // So the selection covers cols 2,3,4,5 — both the anchor (5) and current (2)
        assert_eq!(
            (sr, sc),
            (0, 2),
            "leftward: start should be at current position"
        );
        assert_eq!(
            (er, ec),
            (0, 6),
            "leftward: end should be anchor+1 (inclusive)"
        );
    }

    #[test]
    fn test_rightward_drag_includes_current_char() {
        // Drag from col 2 to col 5 on the same row.
        let mut state = make_state(vec!["ABCDEFGH"]);
        let mut mouse = make_mouse_state();
        mouse.selecting = true;
        mouse.click_mode = ClickMode::Char;
        mouse.anchor = Some((0, 2));

        let wrapped = state.log_lines.clone();
        update_selection(&mut state, &mut mouse, (0, 2), (0, 5), &wrapped, &[]);

        let (sr, sc, er, ec) = state.selection.unwrap();
        assert_eq!((sr, sc), (0, 2), "rightward: start should be at anchor");
        assert_eq!(
            (er, ec),
            (0, 6),
            "rightward: end should be current+1 (inclusive)"
        );
    }

    #[test]
    fn test_extract_leftward_drag_text() {
        // Verify the extracted text includes both endpoints
        let wrapped = vec!["ABCDEFGH".to_string()];
        // Selection: cols 2..6 (CDEF)
        let text = extract_selection(&wrapped, &[], 0, 2, 0, 6, false);
        assert_eq!(text, "CDEF", "should include both endpoints");
    }

    #[test]
    fn test_extract_continuation_row_not_shifted_by_indent() {
        // Logical line "ABCDEFGH" wrapped into two display rows:
        //   row 0 "ABCD"      (no indent)
        //   row 1 "↪ EFGH"    (continuation; content "EFGH" at display cols 2..=5)
        // Selection columns are display coords (they include the "↪ " indent), so
        // "EFGH" is cols 2..6 on row 1. Extraction must NOT be shifted by the
        // indent and must yield "EFGH".
        let wrapped = vec!["ABCD".to_string(), "↪ EFGH".to_string()];
        assert_eq!(extract_selection(&wrapped, &[0], 1, 2, 1, 6, false), "EFGH");
    }

    #[test]
    fn test_extract_across_wrap_keeps_break_space() {
        // "hello world" wrapped at the space → ["hello", "↪ world"].
        // Copying the whole line must reinsert the space consumed at the wrap.
        let wrapped = vec!["hello".to_string(), "↪ world".to_string()];
        let end = "↪ world".chars().count(); // display length of the last row
        assert_eq!(
            extract_selection(&wrapped, &[0, 6], 0, 0, 1, end, false),
            "hello world"
        );
    }

    #[test]
    fn test_extract_partial_across_wrap_keeps_break_space() {
        // Select from the middle of the first row into its continuation row.
        let wrapped = vec!["he-llo".to_string(), "↪ world".to_string()];
        let end = "↪ world".chars().count();
        // cols 3..end on row 0, then all of the continuation → "llo world"
        assert_eq!(
            extract_selection(&wrapped, &[0, 3], 0, 3, 1, end, false),
            "llo world"
        );
    }

    #[test]
    fn test_select_through_last_char_of_continuation_row() {
        // Continuation row "↪ def": content "def" is at display cols 2,3,4.
        // Drag from 'd' (col 2) to 'f' (col 4) — must include the last char 'f'.
        // (Previously the drag column was clamped to the *content* length 3,
        //  clipping 'f'.)
        let wrapped = vec!["↪ def".to_string()];
        let mut state = make_state(vec!["irrelevant"]);
        let mut mouse = make_mouse_state();
        mouse.selecting = true;
        mouse.click_mode = ClickMode::Char;
        mouse.anchor = Some((0, 2));
        update_selection(&mut state, &mut mouse, (0, 2), (0, 4), &wrapped, &[0]);
        let (sr, sc, er, ec) = state.selection.unwrap();
        assert_eq!(
            extract_selection(&wrapped, &[0], sr, sc, er, ec, false),
            "def"
        );
    }

    #[test]
    fn test_line_select_continuation_row_includes_all_content() {
        // Line (triple-click) on a continuation row "↪ def" must select all of
        // "def", not just the first character.
        let wrapped = vec!["↪ def".to_string()];
        let mut state = make_state(vec!["irrelevant"]);
        let mut mouse = make_mouse_state();
        mouse.selecting = true;
        mouse.click_mode = ClickMode::Line;
        mouse.anchor = Some((0, 0));
        update_selection(&mut state, &mut mouse, (0, 0), (0, 4), &wrapped, &[0]);
        let (sr, sc, er, ec) = state.selection.unwrap();
        assert_eq!(
            extract_selection(&wrapped, &[0], sr, sc, er, ec, false),
            "def"
        );
    }

    fn click_vp() -> ViewportCache {
        ViewportCache {
            log_area: ratatui::layout::Rect::new(0, 0, 80, 10),
            log_inner: ratatui::layout::Rect::new(0, 0, 80, 10),
            viewport_start: 0,
            total_wrapped: 1,
            wrapped: vec!["hello".to_string()],
            offsets: vec![0],
        }
    }

    #[test]
    fn test_alt_click_starts_rectangular_selection() {
        // Alt+drag = rectangular (column) selection, VS Code-style.
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let vp = click_vp();
        let mut state = make_state(vec!["hello"]);
        let mut mouse = make_mouse_state();
        let ev = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 0,
            modifiers: KeyModifiers::ALT,
        };
        handle_mouse_event(ev, &mut state, &mut mouse, &vp);
        assert!(
            state.selection_rect,
            "Alt+click must start a rectangular selection"
        );
    }

    #[test]
    fn test_plain_click_is_not_rectangular() {
        // A plain click (no modifiers) must NOT be rectangular — regression
        // guard against the old sticky-Ctrl behavior that flipped rect on.
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let vp = click_vp();
        let mut state = make_state(vec!["hello"]);
        let mut mouse = make_mouse_state();
        let ev = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        handle_mouse_event(ev, &mut state, &mut mouse, &vp);
        assert!(!state.selection_rect, "plain click must not be rectangular");
    }

    #[cfg(feature = "tui")]
    #[test]
    fn test_wrap_with_offsets_matches_textwrap() {
        let cases = [
            "short",
            "the quick brown fox jumps over the lazy dog",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "hello   world  multiple   spaces",
            "trailing spaces   ",
            "  leading",
            "",
        ];
        for &text in &cases {
            for width in [3usize, 5, 8, 20] {
                let opts = textwrap::Options::new(width)
                    .subsequent_indent("↪ ")
                    .break_words(true);
                let expected: Vec<String> = textwrap::wrap(text, opts)
                    .into_iter()
                    .map(|c| c.into_owned())
                    .collect();
                let got: Vec<String> = wrap_with_offsets(text, width, "↪ ")
                    .into_iter()
                    .map(|(r, _)| r)
                    .collect();
                assert_eq!(got, expected, "text={text:?} width={width}");
            }
        }
    }

    #[cfg(feature = "tui")]
    #[test]
    fn test_wrap_offsets_are_content_positions() {
        // "hello world" at width 8: the break consumes the space at char 5,
        // so the continuation row's content starts at char 6.
        let rows = wrap_with_offsets("hello world", 8, "↪ ");
        assert_eq!(rows[0], ("hello".to_string(), 0));
        assert_eq!(rows[1], ("↪ world".to_string(), 6));

        // Mid-word breaks (break_words) advance by the chunk size.
        let rows = wrap_with_offsets("abcdef", 2, "");
        assert_eq!(
            rows,
            vec![
                ("ab".to_string(), 0),
                ("cd".to_string(), 2),
                ("ef".to_string(), 4),
            ]
        );
    }

    /// Three logical lines wrapped at width 8:
    ///   "hello world" → ["hello", "↪ world"]  offsets [0, 6]
    ///   "short"       → ["short"]             offsets [0]
    ///   "firmi xyz"   → ["firmi", "↪ xyz"]    offsets [0, 6]
    fn rect_fixture() -> (Vec<String>, Vec<usize>) {
        (
            vec![
                "hello".to_string(),
                "↪ world".to_string(),
                "short".to_string(),
                "firmi".to_string(),
                "↪ xyz".to_string(),
            ],
            vec![0, 6, 0, 0, 6],
        )
    }

    #[test]
    fn test_rect_extract_selects_by_original_column() {
        // Box anchored at the START of a continuation (orig col 6) through
        // col 11: only continuation rows reach those columns; the first rows
        // ("hello", "short", "firmi" — all < 6 chars past 0... "hello" is 5,
        // "firmi" is 5, "short" is 5) contribute blank lines (box shape).
        let (wrapped, offsets) = rect_fixture();
        let text = extract_selection(&wrapped, &offsets, 1, 6, 4, 11, true);
        assert_eq!(text, "world\n\n\nxyz");
    }

    #[test]
    fn test_rect_extract_mid_continuation_only_same_depth() {
        // Columns inside the continuations' content: rows that don't reach the
        // original column contribute blank lines; "↪ xyz" is partially in.
        let (wrapped, offsets) = rect_fixture();
        let text = extract_selection(&wrapped, &offsets, 0, 7, 4, 10, true);
        assert_eq!(text, "\norl\n\n\nyz");
    }

    #[test]
    fn test_rect_extract_unwrapped_rows_behaves_like_display_columns() {
        // With no wrapping (offsets 0, no indent), content columns equal
        // display columns — same result as a display-based rectangle.
        let wrapped = vec!["abcde".to_string(), "fghij".to_string()];
        let text = extract_selection(&wrapped, &[0, 0], 0, 1, 1, 4, true);
        assert_eq!(text, "bcd\nghi");
    }

    #[test]
    fn test_rect_drag_stores_original_columns() {
        // Alt-drag from the first content char of row 1's continuation
        // (display col 2 → orig col 6) to display col 4 on row 4 (orig 8).
        let (wrapped, offsets) = rect_fixture();
        let mut state = make_state(vec!["irrelevant"]);
        let mut mouse = make_mouse_state();
        mouse.selecting = true;
        mouse.click_mode = ClickMode::Char;
        state.selection_rect = true;
        mouse.anchor = Some((1, 2));
        update_selection(&mut state, &mut mouse, (1, 2), (4, 4), &wrapped, &offsets);
        let (sr, sc, er, ec) = state.selection.unwrap();
        assert_eq!((sr, sc, er, ec), (1, 6, 4, 9));
        assert_eq!(
            extract_selection(&wrapped, &offsets, sr, sc, er, ec, true),
            "wor\n\n\nxyz"
        );
    }

    #[test]
    fn test_rect_render_highlights_by_original_column() {
        use ratatui::widgets::WidgetRef;
        let (wrapped, offsets) = rect_fixture();
        let widget = LogWidget {
            lines: wrapped,
            selection: Some((1, 6, 4, 9)),
            viewport_start: 0,
            rect: true,
            offsets,
            title: String::new(),
        };
        // LogWidget draws its own border, so content starts at (+1, +1).
        let area = ratatui::layout::Rect::new(0, 0, 20, 7);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        widget.render_ref(area, &mut buf);
        let rev = |x: u16, y: u16| {
            buf.cell((x, y))
                .unwrap()
                .style()
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
        };
        // Row 1 "↪ world": orig 6..9 → display cols 2,3,4 highlighted only.
        assert!(rev(3, 2) && rev(5, 2));
        assert!(!rev(6, 2) && !rev(7, 2));
        // Row 4 "↪ xyz": orig 6..9 covers all of "xyz" → cols 2,3,4.
        assert!(rev(3, 5) && rev(5, 5));
        // Rows that don't reach orig col 6 ("hello", "short", "firmi").
        assert!(!rev(1, 1) && !rev(1, 3) && !rev(1, 4));
    }

    // ── Bug 2 test: content fits within bordered area ─────────────

    #[test]
    fn test_log_inner_area_excludes_borders() {
        // The LogWidget must be given an area that excludes the top/bottom borders.
        // With Margin { horizontal: INNER_MARGIN, vertical: 1 }, a 10-row area gives 8 content rows.
        let area = ratatui::layout::Rect::new(0, 0, 80, 10);
        let inner = area.inner(ratatui::layout::Margin {
            horizontal: INNER_MARGIN,
            vertical: INNER_MARGIN,
        });
        assert_eq!(inner.y, 1, "inner should start below top border");
        assert_eq!(inner.height, 8, "inner height should exclude both borders");
        assert_eq!(inner.x, 1, "inner should start right of left border");
        assert_eq!(inner.width, 78, "inner width should exclude both borders");
    }

    // ── Bug 1 test: auto-scroll up during upward drag ─────────────

    #[test]
    fn test_auto_scroll_up_on_upward_drag() {
        // When dragging above the viewport, scroll_up should increase.
        // This tests the core logic: given a viewport and drag above,
        // scroll_up should change and selection should extend upward.
        let mut state = make_state(vec!["line1"; 100]);
        state.scroll_up = 5;

        let vp = ViewportCache {
            log_area: ratatui::layout::Rect::new(0, 0, 80, 10),
            log_inner: ratatui::layout::Rect::new(1, 1, 78, 8),
            viewport_start: 87, // 100 - 8 - 5
            total_wrapped: 100,
            wrapped: (0..100).map(|i| format!("line{i}")).collect(),
            offsets: vec![0; 100],
        };

        let mut mouse = make_mouse_state();
        mouse.selecting = true;
        mouse.click_mode = ClickMode::Char;
        mouse.anchor = Some((90, 3)); // Anchor somewhere in the middle

        // Simulate drag to row 0 (above inner.y=1)
        let scroll_before = state.scroll_up;
        let m = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: 10,
            row: 0, // Above viewport
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        handle_mouse_event(m, &mut state, &mut mouse, &vp);

        assert!(
            state.scroll_up > scroll_before,
            "auto-scroll up: scroll_up should increase (was {}, now {})",
            scroll_before,
            state.scroll_up
        );
        assert!(
            state.selection.is_some(),
            "selection should be extended upward"
        );
    }

    #[test]
    fn test_auto_scroll_down_on_downward_drag() {
        // When dragging below the viewport, scroll_up should decrease.
        let mut state = make_state(vec!["line1"; 100]);
        state.scroll_up = 5;

        let vp = ViewportCache {
            log_area: ratatui::layout::Rect::new(0, 0, 80, 10),
            log_inner: ratatui::layout::Rect::new(1, 1, 78, 8),
            viewport_start: 87,
            total_wrapped: 100,
            wrapped: (0..100).map(|i| format!("line{i}")).collect(),
            offsets: vec![0; 100],
        };

        let mut mouse = make_mouse_state();
        mouse.selecting = true;
        mouse.click_mode = ClickMode::Char;
        mouse.anchor = Some((90, 3));

        let scroll_before = state.scroll_up;
        let m = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: 10,
            row: 10, // Below viewport (inner ends at row 8)
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        handle_mouse_event(m, &mut state, &mut mouse, &vp);

        assert!(
            state.scroll_up < scroll_before,
            "auto-scroll down: scroll_up should decrease (was {}, now {})",
            scroll_before,
            state.scroll_up
        );
        assert!(
            state.selection.is_some(),
            "selection should be extended downward"
        );
    }

    // ── Bug: scrollbar drag above track underflows ────────────────

    #[test]
    fn test_scrollbar_drag_above_track_does_not_underflow() {
        // Press the scrollbar, then drag up along the scrollbar column past
        // the top of the track (row == area.y, the top border). The drag's
        // click_y computation (m.row - area.y - 1) must not underflow.
        // Found by the mouse_selection fuzz target.
        let mut state = make_state(vec!["line"; 100]);

        let vp = ViewportCache {
            log_area: ratatui::layout::Rect::new(0, 0, 80, 10),
            log_inner: ratatui::layout::Rect::new(1, 1, 78, 8),
            viewport_start: 92,
            total_wrapped: 100,
            wrapped: (0..100).map(|i| format!("line{i}")).collect(),
            offsets: vec![0; 100],
        };

        let mut mouse = make_mouse_state();
        let scrollbar_col = 79; // area.x + area.width - 1

        // Press on the scrollbar track.
        let press = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: scrollbar_col,
            row: 5,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        handle_mouse_event(press, &mut state, &mut mouse, &vp);
        assert!(
            mouse.scrollbar_drag,
            "press on scrollbar must start a scrollbar drag"
        );

        // Drag along the scrollbar column up to the top border row.
        // Previously panicked: attempt to subtract with overflow.
        let drag = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            column: scrollbar_col,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        handle_mouse_event(drag, &mut state, &mut mouse, &vp);

        // Dragging to the very top of the track shows the oldest content.
        let max_scroll = vp
            .total_wrapped
            .saturating_sub(vp.log_inner.height as usize);
        assert_eq!(
            state.scroll_up as usize, max_scroll,
            "dragging the scrollbar to the top must scroll to the oldest content"
        );
    }

    // ── Word boundary tests ───────────────────────────────────────

    #[test]
    fn test_word_boundaries_middle() {
        let line = "hello world foo";
        // Click on 'o' in 'world' (col 7)
        let (start, end) = word_boundaries(line, 7);
        assert_eq!(start, 6, "word start");
        assert_eq!(end, 11, "word end (exclusive)");
    }

    #[test]
    fn test_word_boundaries_at_space() {
        let line = "hello world";
        // Click on the space (col 5)
        let (start, end) = word_boundaries(line, 5);
        assert_eq!(start, 5, "space is its own word");
        assert_eq!(end, 6, "single char");
    }

    // ── Selection extraction tests ───────────────────────────────

    #[test]
    fn test_extract_multiline_no_continuation_newlines() {
        let wrapped = vec![
            "Hello World".to_string(),
            "↪ continuation".to_string(),
            "Next line".to_string(),
        ];
        // Select from row 0 col 0 to row 2 end
        let text = extract_selection(&wrapped, &[0, 12, 0], 0, 0, 2, 9, false);
        // Row 0 + continuation row 1 are the same original line: joined with the
        // space consumed at the wrap (no newline).
        // Row 2 is a new line → newline before it.
        assert_eq!(text, "Hello World continuation\nNext line");
    }

    #[test]
    fn test_extract_single_line() {
        let wrapped = vec!["Hello World".to_string()];
        let text = extract_selection(&wrapped, &[0], 0, 0, 0, 11, false);
        assert_eq!(text, "Hello World");
    }

    // ── Terminal size reactivity tests ───────────────────────────
    //
    // The layout must fill the entire terminal window and adapt to
    // different sizes. These tests verify the layout computation
    // produces the correct dimensions for small and large terminals.

    #[test]
    fn test_layout_fills_small_terminal() {
        let area = ratatui::layout::Rect::new(0, 0, 40, 10);
        let chunks = ratatui::layout::Layout::default()
            .direction(ratatui::layout::Direction::Vertical)
            .constraints([
                ratatui::layout::Constraint::Min(3),
                ratatui::layout::Constraint::Length(3),
            ])
            .split(area);

        let log_area = chunks[LOG_CHUNK_INDEX];
        let log_inner = log_area.inner(ratatui::layout::Margin {
            horizontal: INNER_MARGIN,
            vertical: INNER_MARGIN,
        });

        assert_eq!(log_area.height, 7, "log area should be height-3");
        assert_eq!(log_area.width, 40, "log area should be full width");
        assert_eq!(log_inner.width, 38, "inner width = area - 2 borders");
        assert_eq!(log_inner.height, 5, "inner height = log_area - 2 borders");
    }

    #[test]
    fn test_layout_fills_large_terminal() {
        let area = ratatui::layout::Rect::new(0, 0, 200, 50);
        let chunks = ratatui::layout::Layout::default()
            .direction(ratatui::layout::Direction::Vertical)
            .constraints([
                ratatui::layout::Constraint::Min(3),
                ratatui::layout::Constraint::Length(3),
            ])
            .split(area);

        let log_area = chunks[LOG_CHUNK_INDEX];
        let log_inner = log_area.inner(ratatui::layout::Margin {
            horizontal: INNER_MARGIN,
            vertical: INNER_MARGIN,
        });

        assert_eq!(log_area.height, 47, "log area should be height-3");
        assert_eq!(log_area.width, 200, "log area should be full width");
        assert_eq!(log_inner.width, 198);
        assert_eq!(log_inner.height, 45);
    }

    #[test]
    fn test_layout_adapts_between_sizes() {
        let compute = |w: u16, h: u16| {
            let area = ratatui::layout::Rect::new(0, 0, w, h);
            let chunks = ratatui::layout::Layout::default()
                .direction(ratatui::layout::Direction::Vertical)
                .constraints([
                    ratatui::layout::Constraint::Min(3),
                    ratatui::layout::Constraint::Length(3),
                ])
                .split(area);
            let log_inner = chunks[0].inner(ratatui::layout::Margin {
                horizontal: INNER_MARGIN,
                vertical: INNER_MARGIN,
            });
            (log_inner.width, log_inner.height)
        };

        let small = compute(40, 10);
        let large = compute(200, 50);

        assert_ne!(
            small, large,
            "layout must differ for different terminal sizes"
        );
        assert_eq!(small, (38, 5));
        assert_eq!(large, (198, 45));
    }

    // ── Terminal size detection tests ────────────────────────────
    //
    // Inside nested containers (podman inside toolbox), ioctl(TIOCGWINSZ)
    // returns the intermediate PTY's size, not the real terminal size.
    // $COLUMNS and $LINES env vars propagate correctly through containers.

    #[test]
    fn test_size_from_env_vars() {
        assert_eq!(parse_terminal_size("200", "50"), Some((200, 50)));
    }

    #[test]
    fn test_size_from_env_missing() {
        // Empty strings simulate missing env vars (var().ok() returns None before this)
        assert_eq!(parse_terminal_size("", "50"), None);
        assert_eq!(parse_terminal_size("100", ""), None);
    }

    #[test]
    fn test_size_from_env_partial() {
        assert_eq!(parse_terminal_size("100", ""), None);
    }

    #[test]
    fn test_size_from_env_invalid() {
        assert_eq!(parse_terminal_size("not_a_number", "50"), None);
        assert_eq!(parse_terminal_size("100", "abc"), None);
    }

    #[test]
    fn test_size_from_env_zero() {
        assert_eq!(parse_terminal_size("0", "50"), None);
        assert_eq!(parse_terminal_size("100", "0"), None);
        assert_eq!(parse_terminal_size("0", "0"), None);
    }
    #[test]
    fn log_widget_owns_its_chrome() {
        use ratatui::widgets::WidgetRef as _;

        let widget = LogWidget {
            lines: vec!["hello".to_string()],
            selection: None,
            viewport_start: 0,
            rect: false,
            offsets: vec![0],
            title: " Log ".to_string(),
        };
        let area = ratatui::layout::Rect::new(0, 0, 20, 5);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        widget.render_ref(area, &mut buf);
        // Border ring around the whole area …
        assert_eq!(buf[(0, 0)].symbol(), "\u{250c}");
        assert_eq!(buf[(10, 0)].symbol(), "\u{2500}");
        assert_eq!(buf[(0, 2)].symbol(), "\u{2502}");
        // … with the title on the top border and content offset inside.
        assert!(
            buf[(2, 0)].symbol() == "L",
            "title must render on the border"
        );
        assert_eq!(buf[(1, 1)].symbol(), "h");
        assert_eq!(buf[(2, 1)].symbol(), "e");
    }

    #[test]
    fn scrollbar_widget_paints_its_column() {
        use ratatui::widgets::{ScrollbarState, WidgetRef as _};

        let widget = ScrollbarWidget {
            state: ScrollbarState::new(100)
                .position(50)
                .viewport_content_length(10),
        };
        let area = ratatui::layout::Rect::new(0, 0, 1, 10);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        widget.render_ref(area, &mut buf);
        // The track/thumb glyphs occupy the single column.
        assert!(
            (0..area.height).all(|y| buf[(0, y)].symbol() != " "),
            "scrollbar must paint its whole column, got {:?}",
            (0..area.height)
                .map(|y| buf[(0, y)].symbol())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn builtin_log_flattens_control_characters() {
        // Error messages (gate output, command output) can carry embedded
        // newlines and other control characters; a log entry must render as
        // ordinary text, never as broken control glyphs.
        let mut builtin = BuiltinTui::new(std::path::Path::new("/nonexistent"), &[]);
        builtin.state.log_lines.push("good line".into());
        builtin
            .state
            .log_lines
            .push("bad\nline\u{7}\u{1b}[0m".into());

        let mut widgets = Vec::new();
        let _extent =
            builtin.push_widgets(&mut widgets, ratatui::layout::Rect::new(0, 0, 40, 10), true);
        let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 10));
        for w in &widgets {
            w.widget.render_ref(w.area, &mut buf);
        }
        let bad = (0..buf.area.height)
            .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
            .filter(|&(x, y)| buf[(x, y)].symbol().chars().any(|c| c.is_control()))
            .count();
        assert_eq!(bad, 0, "control characters must never reach the buffer");
    }
}

#[cfg(test)]
mod connector_tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    /// The loopback the test connects at.
    const LOCALHOST: &str = "127.0.0.1";
    /// The terminator of one frame, as the wire speaks it.
    const LINE_END: &[u8] = b"\n";
    /// The echo protocol's command name.
    const ECHO_COMMAND: &str = "echo";
    /// The echo protocol's help line.
    const ECHO_HELP: &str = "echo the args";
    /// The port that asks the OS for a free one.
    const EPHEMERAL_PORT: u16 = 0;
    /// The first protocol of the array the test serves.
    const FIRST_PROTOCOL: usize = 0;
    /// The one argument the test's command carries.
    const THE_ARGS: &str = "over tcp";

    /// A connection over a TCP stream: the same newline-framed wire,
    /// a transport the framework's own socket connection does not
    /// speak.
    struct StreamConn {
        stream: TcpStream,
        reader: std::io::BufReader<TcpStream>,
    }

    impl StreamConn {
        fn connect(addr: (&str, u16)) -> Result<Self, String> {
            let stream = TcpStream::connect(addr).map_err(|e| e.to_string())?;
            let reader = std::io::BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
            Ok(Self { stream, reader })
        }
    }

    impl RawConnection for StreamConn {
        fn send_bytes(&mut self, data: &[u8]) -> Result<(), String> {
            use std::io::Write as _;
            self.stream.write_all(data).map_err(|e| e.to_string())?;
            self.stream.write_all(LINE_END).map_err(|e| e.to_string())?;
            self.stream.flush().map_err(|e| e.to_string())
        }

        fn recv_bytes(&mut self) -> Result<Vec<u8>, String> {
            use std::io::BufRead as _;
            let mut line = String::new();
            let read = self
                .reader
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            if read == 0 {
                return Err("connection closed".to_string());
            }
            Ok(line.into_bytes())
        }
    }

    /// A protocol that echoes its args back as the command's lines.
    fn echo_protocol() -> Protocol {
        crate::Plugin::new(ECHO_COMMAND, ECHO_HELP)
            .parse(|args: &str| Ok(args.to_string()))
            .client(
                |args: String, _: &mut dyn crate::Console, _: &mut dyn crate::InputSource| Ok(args),
            )
            .server(|args: String| Ok(args))
            .client(
                |args: String, out: &mut dyn crate::Console, _: &mut dyn crate::InputSource| {
                    out.print_line(&args);
                    Ok(())
                },
            )
            .finalize(|| Ok(crate::ShellAction::Continue))
    }

    /// One command runs through the connector the embedder gave — a
    /// TCP connection, not a socket path — and its answer lines land
    /// in the log.
    #[test]
    fn a_command_runs_over_the_embedders_connector() {
        let listener = TcpListener::bind((LOCALHOST, EPHEMERAL_PORT)).expect("a local port");
        let port = listener.local_addr().expect("the address").port();
        let served = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.expect("the connection");
                let reader =
                    std::io::BufReader::new(stream.try_clone().expect("the stream splits"));
                let mut conn = StreamConn { stream, reader };
                let _ = crate::ServerHandle::handle_connection(&[echo_protocol()], &mut conn, &());
            }
        });
        let connect: Connector<'_> = Box::new(move || {
            StreamConn::connect((LOCALHOST, port))
                .map(|conn| Box::new(conn) as Box<dyn RawConnection>)
        });
        let protocols = [echo_protocol()];
        let mut tui = BuiltinTui::with_connector(connect, &protocols);
        let lines =
            execute_command(&protocols[FIRST_PROTOCOL], THE_ARGS, &mut tui.connect).expect("the command runs");
        assert_eq!(lines, vec![THE_ARGS.to_string()]);
        drop(tui);
        drop(served);
    }
}
