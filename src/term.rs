use libghostty_vt::style::{StyleColor, Underline};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Once;

use libghostty_vt::{
    Terminal,
    color::{PaletteIndex, Rgb as VtRgb},
    effect,
    error::Error as VtError,
    fmt::{Format, Formatter},
    focus,
    grid_ref::TrackedGridRef,
    key,
    kitty::graphics::ImageFormat,
    mode::Mode,
    mouse,
    point::{Coordinate, Point, Space},
    render::{
        CellIterator, Dirty, ImageIterator, ImageLayer, ImageProtocol, RenderState, RowIterator,
    },
    report::{ColorScheme, SizeReportSize},
    screen::CellWide,
    search::{MatchBuffer, Search},
    sys,
    terminal::{CursorStyle, ScrollViewport},
};

use crate::config::{ColorConfig, CursorShape, KeyMods, Rgb};

static INIT_SYS: Once = Once::new();

fn ensure_sys_initialized() {
    INIT_SYS.call_once(|| {
        // Install libghostty-vt's built-in panic-safe PNG decoder for Kitty graphics.
        let _ = sys::PNG_DECODER.install_with(|| Box::leak(Box::new(sys::RustPngDecoder::new())));
    });
}

/// OSC 9;4 progress bar state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressKind {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressInfo {
    pub kind: ProgressKind,
    pub percent: Option<u8>,
}

/// Highlight span on a single visible row for scrollback search matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchHighlight {
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct SearchSummary {
    pub query: String,
    pub selected_index: Option<usize>,
    pub total_matches: usize,
}

/// Side effects raised synchronously during `Terminal::vt_write`, queued for the
/// main Wayland/calloop event loop to process safely.
#[derive(Debug, Clone)]
pub enum TermEffect {
    PtyWrite(Vec<u8>),
    TitleChanged(String),
    PwdChanged(String),
    Bell,
    ClipboardWrite(String),
    Progress(ProgressInfo),
    Notification { title: String, body: String },
}

/// Output format for `Term::screen_text` (matches `hexe`'s `screen_text` verb).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenFormat {
    Vt,
    Plain,
}

#[derive(Debug, Clone, Copy)]
struct SharedTermInfo {
    cols: u16,
    rows: u16,
    cell_w: u32,
    cell_h: u32,
    is_dark: bool,
}

struct EffectCollector {
    queue: Rc<RefCell<Vec<TermEffect>>>,
    info: Rc<Cell<SharedTermInfo>>,
}

impl effect::OnPtyWrite for EffectCollector {
    fn on_pty_write(&mut self, _terminal: &Terminal<'_>, data: &[u8]) {
        self.queue
            .borrow_mut()
            .push(TermEffect::PtyWrite(data.to_vec()));
    }
}

impl effect::OnBell for EffectCollector {
    fn on_bell(&mut self, _terminal: &Terminal<'_>) {
        self.queue.borrow_mut().push(TermEffect::Bell);
    }
}

impl effect::OnTitleChanged for EffectCollector {
    fn on_title_changed(&mut self, terminal: &Terminal<'_>) {
        if let Ok(bytes) = terminal.title() {
            let title = String::from_utf8_lossy(bytes).into_owned();
            self.queue
                .borrow_mut()
                .push(TermEffect::TitleChanged(title));
        }
    }
}

impl effect::OnPwdChanged for EffectCollector {
    fn on_pwd_changed(&mut self, terminal: &Terminal<'_>) {
        if let Ok(bytes) = terminal.pwd() {
            let pwd = String::from_utf8_lossy(bytes).into_owned();
            self.queue.borrow_mut().push(TermEffect::PwdChanged(pwd));
        }
    }
}

impl effect::OnSize for EffectCollector {
    fn on_size(&mut self, _terminal: &Terminal<'_>) -> Option<SizeReportSize> {
        let info = self.info.get();
        Some(SizeReportSize {
            rows: info.rows,
            columns: info.cols,
            cell_width: info.cell_w,
            cell_height: info.cell_h,
        })
    }
}

impl effect::OnColorScheme for EffectCollector {
    fn on_color_scheme(&mut self, _terminal: &Terminal<'_>) -> Option<ColorScheme> {
        if self.info.get().is_dark {
            Some(ColorScheme::Dark)
        } else {
            Some(ColorScheme::Light)
        }
    }
}

impl effect::OnDeviceAttributes for EffectCollector {
    fn on_device_attributes(
        &mut self,
        _terminal: &Terminal<'_>,
    ) -> Option<effect::DeviceAttributes> {
        const FEATURES: [effect::DeviceAttributeFeature; 2] = [
            effect::DeviceAttributeFeature::ANSI_COLOR,
            effect::DeviceAttributeFeature::CLIPBOARD,
        ];
        Some(effect::DeviceAttributes {
            primary: effect::PrimaryDeviceAttributes::new(
                effect::ConformanceLevel::VT220,
                &FEATURES,
            ),
            secondary: effect::SecondaryDeviceAttributes {
                device_type: effect::DeviceType::VT220,
                firmware_version: 0,
                rom_cartridge: 0,
            },
            tertiary: effect::TertiaryDeviceAttributes::default(),
        })
    }
}

impl effect::OnXtversion for EffectCollector {
    fn on_xtversion<'t>(&mut self, _terminal: &'t Terminal<'_>) -> Option<&'t [u8]> {
        Some(concat!("forn ", env!("CARGO_PKG_VERSION")).as_bytes())
    }
}

impl effect::OnProgressReport for EffectCollector {
    fn on_progress_report(&mut self, _terminal: &Terminal<'_>, report: effect::ProgressReport<'_>) {
        let kind = match report.state() {
            Ok(effect::ProgressState::Set) => ProgressKind::Set,
            Ok(effect::ProgressState::Error) => ProgressKind::Error,
            Ok(effect::ProgressState::Indeterminate) => ProgressKind::Indeterminate,
            Ok(effect::ProgressState::Pause) => ProgressKind::Pause,
            _ => ProgressKind::Remove,
        };
        self.queue
            .borrow_mut()
            .push(TermEffect::Progress(ProgressInfo {
                kind,
                percent: report.progress(),
            }));
    }
}

impl effect::OnDesktopNotification for EffectCollector {
    fn on_desktop_notification(
        &mut self,
        _terminal: &Terminal<'_>,
        notif: effect::DesktopNotification<'_>,
    ) {
        let title = String::from_utf8_lossy(notif.title()).into_owned();
        let body = String::from_utf8_lossy(notif.body()).into_owned();
        self.queue
            .borrow_mut()
            .push(TermEffect::Notification { title, body });
    }
}

impl effect::OnClipboardWrite for EffectCollector {
    fn on_clipboard_write<'t>(
        &mut self,
        _terminal: &'t Terminal<'_>,
        write: effect::ClipboardWrite<'t>,
    ) -> effect::Replied {
        for item in write.contents() {
            if item.mime.is_empty()
                || item.mime == b"text/plain"
                || item.mime == b"text/plain;charset=utf-8"
            {
                let text = String::from_utf8_lossy(item.data).into_owned();
                self.queue
                    .borrow_mut()
                    .push(TermEffect::ClipboardWrite(text));
                break;
            }
        }
        write.reply(Ok(())).finish()
    }
}

/// A Kitty graphics placement ready for GPU rendering.
#[derive(Debug, Clone)]
pub struct KittyPlacement {
    pub image_id: u32,
    pub layer: KittyLayer,
    pub z: i32,
    pub viewport_col: i32,
    pub viewport_row: i32,
    pub cell_offset_x: u32,
    pub cell_offset_y: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KittyLayer {
    BelowBg,
    BelowText,
    AboveText,
}

/// Decoded RGBA8 image pixels fetched from libghostty-vt Kitty storage.
#[derive(Debug, Clone)]
pub struct KittyImagePixels {
    pub image_id: u32,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Cell style flags extracted for the GPU renderer.
#[derive(Debug, Clone, Copy, Default)]
pub struct CellFlags {
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub underline: Option<Underline>,
    pub underline_color: Option<Rgb>,
    pub strikethrough: bool,
    pub wide_spacer: bool,
}

/// Zero-allocation cell text payload:
/// - `Empty`: blank, invisible, or Kitty placeholder cell
/// - `Char(char)`: single Unicode scalar (99.9% of cells, zero heap allocation)
/// - `Cluster(u32, u16)`: `(byte_offset, byte_len)` slice into `FrameData::cluster_buf`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellText {
    Empty,
    Char(char),
    Cluster(u32, u16),
}

impl CellText {
    #[inline]
    pub fn is_empty(self) -> bool {
        matches!(self, Self::Empty)
    }
}

/// Single renderable cell extracted from `RenderState`.
#[derive(Debug, Clone, Copy)]
pub struct RenderCell {
    pub col: u16,
    pub row: u16,
    pub text: CellText,
    pub fg: Rgb,
    pub bg: Option<Rgb>,
    pub flags: CellFlags,
    pub selected: bool,
    pub width_cells: u8,
}

/// Cursor geometry & style for the current frame.
#[derive(Debug, Clone, Copy)]
pub struct RenderCursor {
    pub col: u16,
    pub row: u16,
    pub shape: CursorShape,
    pub hollow: bool,
    /// Blink requested by the config default or the running program (DECSCUSR / mode 12).
    pub blinking: bool,
}

/// Extracted frame snapshot ready for the wgpu renderer (reused across frames).
#[derive(Debug, Clone, Default)]
pub struct FrameData {
    pub default_bg: Rgb,
    pub cells: Vec<RenderCell>,
    pub cluster_buf: String,
    pub cursor: Option<RenderCursor>,
    pub images: Vec<KittyPlacement>,
    pub new_image_pixels: Vec<KittyImagePixels>,
    pub search_highlights: Vec<SearchHighlight>,
}

impl FrameData {
    #[inline]
    pub fn cell_str<'a>(&'a self, text: CellText, ch_buf: &'a mut [u8; 4]) -> &'a str {
        match text {
            CellText::Empty => "",
            CellText::Char(c) => c.encode_utf8(ch_buf),
            CellText::Cluster(off, len) => {
                let s = off as usize;
                let e = s + len as usize;
                self.cluster_buf.get(s..e).unwrap_or("")
            }
        }
    }

    #[inline]
    pub fn first_char(&self, text: CellText) -> Option<char> {
        match text {
            CellText::Empty => None,
            CellText::Char(c) => Some(c),
            CellText::Cluster(off, len) => {
                let s = off as usize;
                let e = s + len as usize;
                self.cluster_buf
                    .get(s..e)
                    .and_then(|str_s| str_s.chars().next())
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CachedRow {
    cells: Vec<RenderCell>,
    cluster_buf: String,
}

/// Geometry and event payload for encoding a pointer event into VT mouse sequences.
#[derive(Debug, Clone, Copy)]
pub struct MouseInput {
    pub action: mouse::Action,
    pub button: Option<mouse::Button>,
    pub mods: KeyMods,
    pub x_px: f32,
    pub y_px: f32,
    pub screen_w: u32,
    pub screen_h: u32,
    pub pad_x: u32,
    pub pad_y: u32,
    pub any_button_pressed: bool,
}

/// Wrapper around `libghostty-vt` owning the VT state machine, render state,
/// key/mouse encoders, selection state, and effect queue.
pub struct Term {
    // Declared before `terminal` so any tracked selection pin drops while `terminal` is alive.
    selection_anchor: Option<TrackedGridRef<'static>>,
    terminal: Terminal<'static>,
    render_state: RenderState<'static>,
    row_iter: RowIterator<'static>,
    cell_iter: CellIterator<'static>,
    image_iter: ImageIterator<'static>,
    key_encoder: key::Encoder<'static>,
    mouse_encoder: mouse::Encoder<'static>,
    effects: Rc<RefCell<Vec<TermEffect>>>,
    shared_info: Rc<Cell<SharedTermInfo>>,
    cols: u16,
    rows: u16,
    cell_w: u32,
    cell_h: u32,
    default_cursor: CursorShape,
    selection_rectangle: bool,
    had_selection: bool,
    uploaded_images: std::collections::HashMap<u32, u64>,
    cached_placements: Vec<KittyPlacement>,
    cached_rows: Vec<CachedRow>,
    last_image_gen: u64,
    have_image_list: bool,
    dirty_force: bool,
    search: Option<Search<'static>>,
    search_buf: MatchBuffer,
    search_query: String,
    search_selected: Option<usize>,
    search_total: usize,
}

impl Term {
    pub fn new(
        cols: u16,
        rows: u16,
        cell_w: u32,
        cell_h: u32,
        colors: &ColorConfig,
        default_cursor: CursorShape,
        kitty_limit: usize,
    ) -> Result<Self, VtError> {
        ensure_sys_initialized();

        let mut terminal = Terminal::new(cols, rows)?;
        terminal.resize(cols, rows, cell_w, cell_h)?;
        terminal.set_kitty_image_storage_limit(Some(kitty_limit as u64))?;
        terminal.set_kitty_image_from_shared_mem_allowed(false)?;
        terminal.set_kitty_image_from_file_allowed(false)?;
        terminal.set_kitty_image_temp_file_dir(None)?;

        let effects = Rc::new(RefCell::new(Vec::new()));
        let shared_info = Rc::new(Cell::new(SharedTermInfo {
            cols,
            rows,
            cell_w: cell_w.max(1),
            cell_h: cell_h.max(1),
            is_dark: bg_is_dark(colors.background),
        }));
        let collector = EffectCollector {
            queue: Rc::clone(&effects),
            info: Rc::clone(&shared_info),
        };
        terminal
            .register_effects(collector)?
            .with_on_pty_write()?
            .with_on_bell()?
            .with_on_title_changed()?
            .with_on_pwd_changed()?
            .with_on_size()?
            .with_on_color_scheme()?
            .with_on_device_attributes()?
            .with_on_xtversion()?
            .with_on_progress_report()?
            .with_on_desktop_notification()?
            .with_on_clipboard_write()?;

        let mut mouse_encoder = mouse::Encoder::new()?;
        mouse_encoder.set_track_last_cell(true);

        let mut term = Self {
            terminal,
            render_state: RenderState::new()?,
            row_iter: RowIterator::new()?,
            cell_iter: CellIterator::new()?,
            image_iter: ImageIterator::new()?,
            key_encoder: key::Encoder::new()?,
            mouse_encoder,
            effects,
            shared_info,
            cols,
            rows,
            cell_w,
            cell_h,
            default_cursor,
            selection_anchor: None,
            selection_rectangle: false,
            had_selection: false,
            uploaded_images: std::collections::HashMap::new(),
            cached_placements: Vec::new(),
            cached_rows: Vec::new(),
            last_image_gen: 0,
            have_image_list: false,
            dirty_force: true,
            search: None,
            search_buf: MatchBuffer::new(),
            search_query: String::new(),
            search_selected: None,
            search_total: 0,
        };
        term.apply_colors(colors)?;
        term.set_default_cursor(default_cursor, false);
        Ok(term)
    }

    pub fn set_image_sources(&mut self, file: bool, shm: bool) -> Result<(), VtError> {
        self.terminal.set_kitty_image_from_file_allowed(file)?;
        self.terminal.set_kitty_image_from_shared_mem_allowed(shm)?;
        Ok(())
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    /// Set the cursor used until a program picks its own via DECSCUSR (and after `CSI 0 q`).
    pub fn set_default_cursor(&mut self, shape: CursorShape, blink: bool) {
        self.default_cursor = shape;
        let style = match shape {
            CursorShape::Block => CursorStyle::Block,
            CursorShape::Bar => CursorStyle::Bar,
            CursorShape::Underline => CursorStyle::Underline,
        };
        let _ = self.terminal.set_default_cursor_style(Some(style));
        let _ = self.terminal.set_default_cursor_blink(Some(blink));
        self.dirty_force = true;
    }

    /// Limit scrollback history to about `lines` rows (`0` disables it).
    pub fn set_scrollback(&mut self, lines: usize) -> Result<(), VtError> {
        // The engine also has a byte limit, only ~10 KB by default, and whichever limit is
        // hit first wins. Lift it so the configured line count is what counts.
        let max_bytes = if lines == 0 { 0 } else { usize::MAX };
        self.terminal
            .set_scrollback_max_lines(Some(lines))?
            .set_scrollback_max_bytes(Some(max_bytes))?;
        self.dirty_force = true;
        Ok(())
    }

    /// Advance playing Kitty image animations. Returns when the next frame is due, on the
    /// same millisecond clock as `now_ms`, or `None` when nothing is playing.
    pub fn tick_image_animations(&mut self, now_ms: u64) -> Option<u64> {
        self.terminal
            .kitty_graphics()
            .ok()?
            .tick_animation(now_ms)
            .ok()
            .flatten()
    }

    pub fn apply_colors(&mut self, colors: &ColorConfig) -> Result<(), VtError> {
        self.terminal
            .set_default_fg_color(Some(to_vt_rgb(colors.foreground)))?
            .set_default_bg_color(Some(to_vt_rgb(colors.background)))?
            .set_default_cursor_color(Some(to_vt_rgb(colors.cursor)))?;

        let mut palette = self.terminal.color_palette()?;
        for (i, c) in colors.palette.iter().enumerate() {
            palette.set(PaletteIndex(i as u8), to_vt_rgb(*c));
        }
        self.terminal.set_default_color_palette(Some(palette))?;
        let mut info = self.shared_info.get();
        info.is_dark = bg_is_dark(colors.background);
        self.shared_info.set(info);
        self.dirty_force = true;
        Ok(())
    }

    pub fn write_vt(&mut self, bytes: &[u8]) {
        self.terminal.vt_write(bytes);
    }

    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_w: u32,
        cell_h: u32,
    ) -> Result<(), VtError> {
        self.cols = cols.max(2);
        self.rows = rows.max(1);
        self.cell_w = cell_w.max(1);
        self.cell_h = cell_h.max(1);
        self.terminal
            .resize(self.cols, self.rows, self.cell_w, self.cell_h)?;
        let mut info = self.shared_info.get();
        info.cols = self.cols;
        info.rows = self.rows;
        info.cell_w = self.cell_w;
        info.cell_h = self.cell_h;
        self.shared_info.set(info);
        self.dirty_force = true;
        Ok(())
    }

    pub fn scroll_delta(&mut self, delta: isize) {
        let _ = self.terminal.scroll_viewport(ScrollViewport::Delta(delta));
        self.dirty_force = true;
    }

    pub fn scroll_bottom(&mut self) {
        if self.scroll_offset_lines() > 0 {
            let _ = self.terminal.scroll_viewport(ScrollViewport::Bottom);
            self.dirty_force = true;
        }
    }

    /// Returns `true` while the running application holds DEC mode 2026 (Synchronized Output).
    pub fn is_sync_output_active(&self) -> bool {
        self.terminal.mode(Mode::SYNC_OUTPUT).unwrap_or(false)
    }

    /// Returns `true` when the terminal is currently displaying the alternate screen buffer
    /// (e.g. a full-screen TUI like `fex`, `nvim`, or `hexe`).
    pub fn is_alt_screen(&self) -> bool {
        self.terminal.mode(Mode::ALT_SCREEN_SAVE).unwrap_or(false)
            || self.terminal.mode(Mode::ALT_SCREEN).unwrap_or(false)
            || self.terminal.mode(Mode::ALT_SCREEN_LEGACY).unwrap_or(false)
    }

    /// Jump to previous (`delta < 0`) or next (`delta > 0`) OSC 133 semantic prompt.
    pub fn jump_prompt(&mut self, delta: isize) {
        let _ = self
            .terminal
            .scroll_viewport(ScrollViewport::DeltaPrompt(delta));
        self.dirty_force = true;
    }

    /// Lines scrolled up from the live bottom (0 when at bottom).
    pub fn scroll_offset_lines(&self) -> usize {
        let Ok(sb) = self.terminal.scrollbar() else {
            return 0;
        };
        let bottom_offset = sb.total.saturating_sub(sb.len);
        bottom_offset.saturating_sub(sb.offset) as usize
    }

    /// Returns `true` if there is older scrollback above the current viewport.
    pub fn can_scroll_up(&self) -> bool {
        self.terminal.scrollbar().is_ok_and(|sb| sb.offset > 0)
    }

    /// Returns `true` if the viewport is scrolled up and can scroll back down toward live bottom.
    pub fn can_scroll_down(&self) -> bool {
        self.scroll_offset_lines() > 0
    }

    /// Extract the most recent OSC 133 command output using `Terminal::select_output`.
    pub fn last_command_output(&self) -> Option<String> {
        let start_y = self
            .terminal
            .cursor_y()
            .unwrap_or(self.rows.saturating_sub(1)) as u32;
        for y in (0..=start_y).rev() {
            let Ok(gr) = self
                .terminal
                .grid_ref(Point::Active(Coordinate { x: 0, y }))
            else {
                continue;
            };
            if let Ok(Some(sel)) = self.terminal.select_output(gr) {
                let mut formatter = Formatter::new(&self.terminal).ok()?;
                formatter
                    .set_format(Format::Plain)
                    .ok()?
                    .set_trim(true)
                    .ok()?
                    .set_selection(Some(sel))
                    .ok()?;
                let bytes = formatter.format_alloc(None).ok()?;
                let text = String::from_utf8_lossy(&bytes).trim().to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
        None
    }

    /// Dump the entire scrollback + active screen as plain text (for opening in `$EDITOR`).
    pub fn full_scrollback_text(&self) -> Result<String, VtError> {
        let mut formatter = Formatter::new(&self.terminal)?;
        formatter.set_format(Format::Plain)?.set_trim(true)?;
        let bytes = formatter.format_alloc(None)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Query OSC 8 hyperlink URI at viewport cell `(col, row)`, if any.
    pub fn hyperlink_at(&self, col: u16, row: u32) -> Option<String> {
        let gr = self
            .terminal
            .grid_ref(Point::Viewport(Coordinate { x: col, y: row }))
            .ok()?;
        let mut buf = [0u8; 2048];
        let len = gr.hyperlink_uri(&mut buf).ok()?;
        if len == 0 {
            None
        } else {
            Some(String::from_utf8_lossy(&buf[..len]).into_owned())
        }
    }

    /// Extract plain visible viewport rows (used by keyboard hint mode).
    pub fn viewport_lines(&self) -> Vec<String> {
        let Ok(plain) = self.screen_text(ScreenFormat::Plain, 512 * 1024) else {
            return Vec::new();
        };
        plain.lines().map(|l| l.to_string()).collect()
    }

    // ------------------------------------------------------ scrollback search

    pub fn search_open(&mut self) {
        if self.search.is_none()
            && let Ok(s) = Search::new(&self.terminal)
        {
            self.search = Some(s);
        }
        self.dirty_force = true;
    }

    pub fn search_close(&mut self) {
        self.search = None;
        self.search_query.clear();
        self.search_selected = None;
        self.search_total = 0;
        self.dirty_force = true;
    }

    pub fn search_active(&self) -> bool {
        self.search.is_some()
    }

    pub fn search_set_query(&mut self, query: &str) {
        self.search_query = query.to_string();
        if self.search.is_none() {
            self.search_open();
        }
        let Some(ref mut s) = self.search else { return };
        if query.is_empty() {
            let _ = s.set_needle(&mut self.terminal, b"");
            self.search_total = 0;
            self.search_selected = None;
        } else if s.set_needle(&mut self.terminal, query.as_bytes()).is_ok() {
            let _ = s.run(&self.terminal);
            self.search_total = s.total_matches().unwrap_or(0);
            self.search_selected = if self.search_total > 0 {
                s.select_next(&self.terminal)
                    .ok()
                    .flatten()
                    .and_then(|m| m.index().ok())
            } else {
                None
            };
        }
        self.dirty_force = true;
    }

    pub fn search_next(&mut self) {
        let Some(ref mut s) = self.search else { return };
        let _ = s.feed(&self.terminal);
        self.search_total = s.total_matches().unwrap_or(0);
        if let Ok(Some(m)) = s.select_next(&self.terminal) {
            self.search_selected = m.index().ok();
        }
        self.dirty_force = true;
    }

    pub fn search_prev(&mut self) {
        let Some(ref mut s) = self.search else { return };
        let _ = s.feed(&self.terminal);
        self.search_total = s.total_matches().unwrap_or(0);
        if let Ok(Some(m)) = s.select_prev(&self.terminal) {
            self.search_selected = m.index().ok();
        }
        self.dirty_force = true;
    }

    pub fn search_summary(&self) -> Option<SearchSummary> {
        self.search.as_ref().map(|_| SearchSummary {
            query: self.search_query.clone(),
            selected_index: self.search_selected,
            total_matches: self.search_total,
        })
    }

    pub fn drain_effects(&mut self) -> Vec<TermEffect> {
        std::mem::take(&mut *self.effects.borrow_mut())
    }

    pub fn mark_dirty(&mut self) {
        self.dirty_force = true;
    }

    /// Encode a keyboard event using `libghostty-vt`'s key encoder synced to the terminal's
    /// live modes (Kitty keyboard protocol, DECCKM, modifyOtherKeys, etc.).
    pub fn encode_key(
        &mut self,
        vt_key: key::Key,
        mods: KeyMods,
        utf8: Option<&str>,
        unshifted_cp: Option<char>,
        action: key::Action,
    ) -> Vec<u8> {
        self.key_encoder.set_options_from_terminal(&self.terminal);
        let Ok(mut ev) = key::Event::new() else {
            return Vec::new();
        };
        ev.set_action(action)
            .set_key(vt_key)
            .set_mods(to_vt_mods(mods));
        if let Some(t) = utf8
            && !t.is_empty()
            && !t.chars().all(|c| c.is_control())
        {
            ev.set_utf8(Some(t));
            // When Shift produced printable text (e.g. 'A', '!') without Ctrl/Alt/Super,
            // mark Shift as consumed so libghostty-vt emits the text cleanly.
            if mods.shift && !mods.ctrl && !mods.alt && !mods.super_key {
                ev.set_consumed_mods(key::Mods::SHIFT);
            }
        }
        if let Some(cp) = unshifted_cp {
            ev.set_unshifted_codepoint(cp);
        }
        let mut out = Vec::with_capacity(32);
        if self.key_encoder.encode_to_vec(&ev, &mut out).is_ok() {
            out
        } else {
            Vec::new()
        }
    }

    /// Returns whether the running program has enabled mouse tracking.
    pub fn mouse_tracking_enabled(&self) -> bool {
        self.terminal.is_mouse_tracking().unwrap_or(false)
    }

    /// Encode a pointer event if mouse tracking is active.
    pub fn encode_mouse(&mut self, input: MouseInput) -> Vec<u8> {
        if !self.mouse_tracking_enabled() {
            return Vec::new();
        }
        self.mouse_encoder
            .set_options_from_terminal(&self.terminal)
            .set_track_last_cell(true)
            .set_any_button_pressed(input.any_button_pressed);
        let _ = self.mouse_encoder.set_size(mouse::EncoderSize {
            screen_width: input.screen_w,
            screen_height: input.screen_h,
            cell_width: self.cell_w,
            cell_height: self.cell_h,
            padding_top: input.pad_y,
            padding_bottom: input.pad_y,
            padding_left: input.pad_x,
            padding_right: input.pad_x,
        });

        let Ok(mut ev) = mouse::Event::new() else {
            return Vec::new();
        };
        ev.set_action(input.action)
            .set_button(input.button)
            .set_mods(to_vt_mods(input.mods))
            .set_position(mouse::Position {
                x: input.x_px,
                y: input.y_px,
            });

        let mut out = Vec::with_capacity(32);
        if self.mouse_encoder.encode_to_vec(&ev, &mut out).is_ok() {
            out
        } else {
            Vec::new()
        }
    }

    /// Encode pasted text honoring bracketed paste mode (mode 2004).
    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        let bracketed = self.terminal.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
        // Normalize CRLF/LF to CR for terminal input and strip any embedded bracketed-paste end sequence.
        let sanitized = text
            .replace("\x1b[201~", "")
            .replace("\r\n", "\r")
            .replace('\n', "\r");
        if bracketed {
            let mut out = Vec::with_capacity(sanitized.len() + 12);
            out.extend_from_slice(b"\x1b[200~");
            out.extend_from_slice(sanitized.as_bytes());
            out.extend_from_slice(b"\x1b[201~");
            out
        } else {
            sanitized.into_bytes()
        }
    }

    /// Encode focus gained/lost if the running program requested mode 1004.
    pub fn encode_focus(&self, focused: bool) -> Vec<u8> {
        if !self.terminal.mode(Mode::FOCUS_EVENT).unwrap_or(false) {
            return Vec::new();
        }
        let ev = if focused {
            focus::Event::Gained
        } else {
            focus::Event::Lost
        };
        let mut buf = [0u8; 8];
        match ev.encode(&mut buf) {
            Ok(n) => buf[..n].to_vec(),
            Err(_) => Vec::new(),
        }
    }

    // -------------------------------------------------------------- selection

    pub fn has_selection_anchor(&self) -> bool {
        self.selection_anchor.is_some()
    }

    pub fn begin_selection(&mut self, col: u16, row: u32, rectangle: bool) {
        self.selection_anchor = self
            .terminal
            .track_grid_ref(Point::Viewport(Coordinate { x: col, y: row }))
            .ok();
        self.selection_rectangle = rectangle;
        let _ = self.terminal.set_selection(None);
        self.dirty_force = true;
    }

    pub fn update_selection(&mut self, col: u16, row: u32) {
        let Some(ref anchor) = self.selection_anchor else {
            return;
        };
        if let (Ok(Some(start)), Ok(end)) = (
            anchor.snapshot(&self.terminal),
            self.terminal
                .grid_ref(Point::Viewport(Coordinate { x: col, y: row })),
        ) {
            let sel = self.terminal.select(start, end, self.selection_rectangle);
            let _ = self.terminal.set_selection(Some(sel));
            self.dirty_force = true;
        }
    }

    /// Release the tracked drag anchor once the pointer button is released
    /// (the committed selection remains owned by `libghostty-vt`).
    pub fn end_selection_drag(&mut self) {
        self.selection_anchor = None;
    }

    pub fn select_word_at(&mut self, col: u16, row: u32) {
        self.selection_anchor = None;
        if let Ok(gr) = self
            .terminal
            .grid_ref(Point::Viewport(Coordinate { x: col, y: row }))
            && let Ok(Some(sel)) = self.terminal.select_word(gr).finish()
        {
            let _ = self.terminal.set_selection(Some(sel));
            self.dirty_force = true;
        }
    }

    pub fn select_line_at(&mut self, col: u16, row: u32) {
        self.selection_anchor = None;
        if let Ok(gr) = self
            .terminal
            .grid_ref(Point::Viewport(Coordinate { x: col, y: row }))
            && let Ok(Some(sel)) = self
                .terminal
                .select_line(gr)
                .with_semantic_prompt_boundary(true)
                .finish()
        {
            let _ = self.terminal.set_selection(Some(sel));
            self.dirty_force = true;
        }
    }

    pub fn clear_selection(&mut self) {
        let had_selection = self.selection_anchor.take().is_some()
            || self.terminal.selection().ok().flatten().is_some();
        if had_selection {
            let _ = self.terminal.set_selection(None);
            self.dirty_force = true;
        }
    }

    /// Extract currently selected text as plain UTF-8 (for clipboard copy).
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.terminal.selection().ok()??;
        let mut formatter = Formatter::new(&self.terminal).ok()?;
        formatter
            .set_format(Format::Plain)
            .ok()?
            .set_unwrap(true)
            .ok()?
            .set_trim(true)
            .ok()?
            .set_selection(Some(sel))
            .ok()?;
        let bytes = formatter.format_alloc(None).ok()?;
        if bytes.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
    }

    /// Capture the currently visible viewport as VT escape sequences or plain text
    /// (used by `forn.live.screen_text` and cross-process clients like `buff`).
    pub fn screen_text(&self, format: ScreenFormat, max_bytes: usize) -> Result<String, VtError> {
        let mut formatter = Formatter::new(&self.terminal)?;
        let vt_fmt = match format {
            ScreenFormat::Vt => Format::Vt,
            ScreenFormat::Plain => Format::Plain,
        };
        formatter.set_format(vt_fmt)?.set_trim(false)?;

        if self.cols > 0
            && self.rows > 0
            && let (Ok(start), Ok(end)) = (
                self.terminal
                    .grid_ref(Point::Viewport(Coordinate { x: 0, y: 0 })),
                self.terminal.grid_ref(Point::Viewport(Coordinate {
                    x: self.cols - 1,
                    y: (self.rows - 1) as u32,
                })),
            )
        {
            let sel = self.terminal.select(start, end, false);
            formatter.set_selection(Some(sel))?;
        }

        let bytes = formatter.format_alloc(None)?;
        let capped = if max_bytes > 0 && bytes.len() > max_bytes {
            &bytes[..max_bytes]
        } else {
            &bytes[..]
        };
        Ok(String::from_utf8_lossy(capped).into_owned())
    }

    // -------------------------------------------------------------- rendering

    /// Update `RenderState` from the VT terminal and extract a render frame into `out` if dirty.
    /// Reuses `out` buffers and only re-extracts dirty rows on `Dirty::Partial`, avoiding per-frame
    /// heap allocations. Returns `Ok(true)` if `out` was updated, or `Ok(false)` when clean.
    pub fn extract_frame_into(
        &mut self,
        focused: bool,
        out: &mut FrameData,
    ) -> Result<bool, VtError> {
        let snapshot = self.render_state.update(&self.terminal)?;
        let dirty = snapshot.dirty()?;
        let img_gen = snapshot.image_placements_generation().unwrap_or(0);
        let mut images_changed = !self.have_image_list || img_gen != self.last_image_gen;
        if !images_changed
            && !self.cached_placements.is_empty()
            && let Ok(graphics) = self.terminal.kitty_graphics()
        {
            images_changed = self.cached_placements.iter().any(|p| {
                graphics.image(p.image_id).is_some_and(|stored| {
                    self.uploaded_images.get(&p.image_id).copied()
                        != Some(stored.generation().unwrap_or(0))
                })
            });
        }

        if !self.dirty_force && matches!(dirty, Dirty::Clean) && !images_changed {
            return Ok(false);
        }

        let vt_colors = snapshot.colors()?;
        let default_fg = from_vt_rgb(vt_colors.foreground);
        let default_bg = from_vt_rgb(vt_colors.background);

        let has_selection = self.terminal.selection().ok().flatten().is_some();
        let selection_changed = has_selection != self.had_selection;
        let rows_count = self.rows as usize;
        let full_rebuild = self.dirty_force
            || selection_changed
            || matches!(dirty, Dirty::Full)
            || self.cached_rows.len() != rows_count;
        self.had_selection = has_selection;
        if self.cached_rows.len() != rows_count {
            self.cached_rows.resize_with(rows_count, CachedRow::default);
        }

        let mut row_it = self.row_iter.update(&snapshot)?;
        let mut y: u16 = 0;
        let mut single_char = ['\0'; 1];

        while let Some(row) = row_it.next() {
            let y_idx = y as usize;
            if y_idx >= self.cached_rows.len() {
                break;
            }
            let row_dirty = full_rebuild || row.dirty().unwrap_or(true);
            if row_dirty {
                let row_cache = &mut self.cached_rows[y_idx];
                row_cache.cells.clear();
                row_cache.cluster_buf.clear();

                let sel_range = row.selection().ok().flatten();
                let mut cell_it = self.cell_iter.update(row)?;
                let mut x: u16 = 0;

                while let Some(cell) = cell_it.next() {
                    let selected = sel_range
                        .map(|r| x >= r.start_x && x <= r.end_x)
                        .unwrap_or(false);
                    let glen = cell.graphemes_len().unwrap_or(0);

                    // Fast skip for blank, unstyled, unselected cells (no FFI style/color queries).
                    if glen == 0 && !selected && !cell.has_styling().unwrap_or(true) {
                        x = x.saturating_add(1);
                        continue;
                    }

                    let style = cell.style()?;
                    let raw_fg = cell.fg_color()?.map(from_vt_rgb).unwrap_or(default_fg);
                    let raw_bg = cell.bg_color()?.map(from_vt_rgb);

                    let (fg, bg) = if style.inverse {
                        (raw_bg.unwrap_or(default_bg), Some(raw_fg))
                    } else {
                        (raw_fg, raw_bg)
                    };

                    let mut is_kitty_placeholder = false;
                    let text = if style.invisible || glen == 0 {
                        CellText::Empty
                    } else if glen == 1 {
                        if cell.graphemes_buf(&mut single_char).is_ok() {
                            let ch = single_char[0];
                            if ch == '\u{10EEEE}' {
                                is_kitty_placeholder = true;
                                CellText::Empty
                            } else if ch == ' ' {
                                CellText::Empty
                            } else {
                                CellText::Char(ch)
                            }
                        } else {
                            CellText::Empty
                        }
                    } else {
                        let start = row_cache.cluster_buf.len();
                        if cell.graphemes_utf8(&mut row_cache.cluster_buf).is_ok() {
                            let added = &row_cache.cluster_buf[start..];
                            if added.starts_with('\u{10EEEE}') {
                                is_kitty_placeholder = true;
                                row_cache.cluster_buf.truncate(start);
                                CellText::Empty
                            } else {
                                let len = row_cache.cluster_buf.len() - start;
                                if let (Ok(off), Ok(l)) = (u32::try_from(start), u16::try_from(len))
                                {
                                    CellText::Cluster(off, l)
                                } else {
                                    row_cache.cluster_buf.truncate(start);
                                    CellText::Empty
                                }
                            }
                        } else {
                            CellText::Empty
                        }
                    };

                    let wide = cell
                        .raw_cell()
                        .and_then(|c| c.wide())
                        .unwrap_or(CellWide::Narrow);
                    let width_cells = if wide == CellWide::Wide { 2 } else { 1 };
                    let wide_spacer = matches!(wide, CellWide::SpacerTail | CellWide::SpacerHead);

                    let flags = CellFlags {
                        bold: style.bold,
                        italic: style.italic,
                        faint: style.faint,
                        underline: (!is_kitty_placeholder
                            && !style.invisible
                            && style.underline != Underline::None)
                            .then_some(style.underline),
                        underline_color: match style.underline_color {
                            StyleColor::None => None,
                            StyleColor::Rgb(c) => Some(from_vt_rgb(c)),
                            StyleColor::Palette(i) => {
                                Some(from_vt_rgb(vt_colors.palette[i.0 as usize]))
                            }
                        },
                        strikethrough: !is_kitty_placeholder && style.strikethrough,
                        wide_spacer,
                    };

                    if !text.is_empty()
                        || bg.is_some()
                        || selected
                        || flags.underline.is_some()
                        || flags.strikethrough
                    {
                        row_cache.cells.push(RenderCell {
                            col: x,
                            row: y,
                            text,
                            fg,
                            bg,
                            flags,
                            selected,
                            width_cells,
                        });
                    }
                    x = x.saturating_add(1);
                }
            }
            y = y.saturating_add(1);
        }

        // Flatten cached rows into reusable `out` buffers (zero per-cell heap allocations).
        out.default_bg = default_bg;
        out.cells.clear();
        out.cluster_buf.clear();
        for rc in &self.cached_rows {
            if rc.cluster_buf.is_empty() {
                out.cells.extend_from_slice(&rc.cells);
            } else {
                let base_off = out.cluster_buf.len() as u32;
                out.cluster_buf.push_str(&rc.cluster_buf);
                for &(mut cell) in &rc.cells {
                    if let CellText::Cluster(off, len) = cell.text {
                        cell.text = CellText::Cluster(base_off + off, len);
                    }
                    out.cells.push(cell);
                }
            }
        }

        // Cursor state
        let vt_cursor = snapshot.cursor()?;
        out.cursor = if vt_cursor.visible {
            vt_cursor.viewport.map(|vp| {
                let (shape, hollow) = match vt_cursor.visual_style {
                    CursorStyle::Bar => (CursorShape::Bar, false),
                    CursorStyle::Underline => (CursorShape::Underline, false),
                    CursorStyle::BlockHollow => (CursorShape::Block, true),
                    CursorStyle::Block => (CursorShape::Block, !focused),
                    _ => (self.default_cursor, !focused),
                };
                RenderCursor {
                    col: vp.x,
                    row: vp.y,
                    shape,
                    hollow,
                    blinking: vt_cursor.blinking,
                }
            })
        } else {
            None
        };

        // Kitty graphics placements + newly-changed pixel uploads
        out.new_image_pixels.clear();
        if images_changed {
            self.cached_placements.clear();
            if let Ok(graphics) = self.terminal.kitty_graphics()
                && let Ok(mut img_it) = self.image_iter.update(&snapshot)
            {
                while let Some(img) = img_it.next() {
                    if !matches!(img.protocol(), Ok(ImageProtocol::Kitty)) {
                        continue;
                    }
                    let Ok(image_id) = img.image_id() else {
                        continue;
                    };
                    let Some(stored) = graphics.image(image_id) else {
                        continue;
                    };
                    let generation = stored.generation().unwrap_or(0);
                    let layer = match img.layer().unwrap_or(ImageLayer::AboveText) {
                        ImageLayer::BelowBackground => KittyLayer::BelowBg,
                        ImageLayer::BelowText => KittyLayer::BelowText,
                        ImageLayer::AboveText => KittyLayer::AboveText,
                    };

                    if self.uploaded_images.get(&image_id).copied() != Some(generation)
                        && let Some(pixels) = extract_rgba_pixels(image_id, &stored)
                    {
                        self.uploaded_images.insert(image_id, generation);
                        out.new_image_pixels.push(pixels);
                    }

                    self.cached_placements.push(KittyPlacement {
                        image_id,
                        layer,
                        z: img.z().unwrap_or(0),
                        viewport_col: img.viewport_col().unwrap_or(0),
                        viewport_row: img.viewport_row().unwrap_or(0),
                        cell_offset_x: img.cell_offset_x().unwrap_or(0),
                        cell_offset_y: img.cell_offset_y().unwrap_or(0),
                        pixel_width: img.pixel_width().unwrap_or(0),
                        pixel_height: img.pixel_height().unwrap_or(0),
                        source_x: img.source_x().unwrap_or(0),
                        source_y: img.source_y().unwrap_or(0),
                        source_width: img.source_width().unwrap_or(0),
                        source_height: img.source_height().unwrap_or(0),
                    });
                }
            }
            self.cached_placements.sort_by_key(|p| (p.layer, p.z));
            self.last_image_gen = img_gen;
            self.have_image_list = true;
        }
        out.images.clear();
        out.images.extend_from_slice(&self.cached_placements);

        // Collect active viewport search highlights (if search bar is open).
        out.search_highlights.clear();
        if let Some(ref mut s) = self.search
            && !self.search_query.is_empty()
        {
            let _ = s.feed(&self.terminal);
            self.search_total = s.total_matches().unwrap_or(0);
            if let Ok(matches) = s.viewport_matches(&self.terminal, &mut self.search_buf) {
                for (idx, m) in matches.into_iter().enumerate() {
                    let Ok(Some(start)) = self
                        .terminal
                        .point_from_grid_ref(m.start(), Space::Viewport)
                    else {
                        continue;
                    };
                    let Ok(Some(end)) = self.terminal.point_from_grid_ref(m.end(), Space::Viewport)
                    else {
                        continue;
                    };
                    let selected = self.search_selected == Some(idx);
                    for row in start.y..=end.y {
                        if row >= self.rows as u32 {
                            continue;
                        }
                        let sc = if row == start.y { start.x } else { 0 };
                        let ec = if row == end.y {
                            end.x
                        } else {
                            self.cols.saturating_sub(1)
                        };
                        out.search_highlights.push(SearchHighlight {
                            row: row as u16,
                            start_col: sc,
                            end_col: ec,
                            selected,
                        });
                    }
                }
            }
        }

        let _ = snapshot.clean();
        self.dirty_force = false;

        Ok(true)
    }

    /// Convenience wrapper that allocates and returns a `FrameData` snapshot (used by tests).
    #[cfg(test)]
    pub fn extract_frame(&mut self, focused: bool) -> Result<Option<FrameData>, VtError> {
        let mut frame = FrameData::default();
        if self.extract_frame_into(focused, &mut frame)? {
            Ok(Some(frame))
        } else {
            Ok(None)
        }
    }
}

fn extract_rgba_pixels(
    image_id: u32,
    img: &libghostty_vt::kitty::graphics::Image<'_>,
) -> Option<KittyImagePixels> {
    let width = img.width().ok()?;
    let height = img.height().ok()?;
    let data = img.data().ok()??;
    if width == 0 || height == 0 {
        return None;
    }

    let rgba = match img.format().ok()? {
        ImageFormat::Rgba => data.to_vec(),
        ImageFormat::Rgb => {
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for &[r, g, b] in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        ImageFormat::GrayAlpha => {
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for &[g, a] in data.as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        ImageFormat::Gray => {
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for &g in data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };

    if rgba.len() < (width as usize * height as usize * 4) {
        return None;
    }

    Some(KittyImagePixels {
        image_id,
        width,
        height,
        rgba,
    })
}

fn bg_is_dark(bg: Rgb) -> bool {
    // Perceived luminance (Rec. 709) < 0.5 => dark theme.
    (0.2126 * bg.r as f32 + 0.7152 * bg.g as f32 + 0.0722 * bg.b as f32) < 128.0
}

fn to_vt_rgb(c: Rgb) -> VtRgb {
    VtRgb {
        r: c.r,
        g: c.g,
        b: c.b,
    }
}

fn from_vt_rgb(c: VtRgb) -> Rgb {
    Rgb::new(c.r, c.g, c.b)
}

fn to_vt_mods(m: KeyMods) -> key::Mods {
    let mut out = key::Mods::empty();
    if m.ctrl {
        out |= key::Mods::CTRL;
    }
    if m.alt {
        out |= key::Mods::ALT;
    }
    if m.shift {
        out |= key::Mods::SHIFT;
    }
    if m.super_key {
        out |= key::Mods::SUPER;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_vt_text_colors_effects_and_kitty_graphics() {
        let colors = ColorConfig::default();
        let mut term = Term::new(80, 24, 8, 16, &colors, CursorShape::Block, 16 * 1024 * 1024)
            .expect("terminal init");

        // OSC 2 title + BEL + colored text + 1x1 Kitty RGBA image
        term.write_vt(b"\x1b]2;forn-test\x07\x07Hello \x1b[1;32mforn\x1b[0m");
        term.write_vt(b"\x1b_Ga=T,f=32,i=7,s=1,v=1,q=2;/wAA/w==\x1b\\");

        let effects = term.drain_effects();
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, TermEffect::TitleChanged(t) if t == "forn-test"))
        );
        assert!(effects.iter().any(|e| matches!(e, TermEffect::Bell)));

        let frame = term
            .extract_frame(true)
            .unwrap()
            .expect("frame should be dirty");
        assert!(frame.cells.iter().any(|c| c.text == CellText::Char('H')));
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.text == CellText::Char('f') && c.flags.bold)
        );
        assert_eq!(frame.images.len(), 1);
        assert_eq!(frame.images[0].image_id, 7);
        assert_eq!(frame.new_image_pixels.len(), 1);
        assert_eq!(frame.new_image_pixels[0].rgba, vec![255, 0, 0, 255]);

        // Second frame with no changes returns None (dirty tracking works).
        assert!(term.extract_frame(true).unwrap().is_none());

        // No-op clear_selection / scroll_bottom must not force a redundant redraw.
        term.clear_selection();
        term.scroll_bottom();
        assert!(term.extract_frame(true).unwrap().is_none());

        // Synchronized output (DEC mode 2026) toggles cleanly.
        assert!(!term.is_sync_output_active());
        term.write_vt(b"\x1b[?2026h");
        assert!(term.is_sync_output_active());
        term.write_vt(b"\x1b[?2026l");
        assert!(!term.is_sync_output_active());
    }

    #[test]
    fn decodes_kitty_png_selection_paste_focus_and_keys() {
        let colors = ColorConfig::default();
        let mut term = Term::new(80, 24, 8, 16, &colors, CursorShape::Block, 16 * 1024 * 1024)
            .expect("terminal init");

        // Real 1x1 PNG transmitted over Kitty graphics protocol (f=100).
        term.write_vt(b"hello world\r\n");
        term.write_vt(
            b"\x1b_Ga=T,f=100,i=9,q=2;iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==\x1b\\",
        );

        let frame = term.extract_frame(true).unwrap().expect("frame dirty");
        assert_eq!(frame.images.len(), 1);
        assert_eq!(frame.images[0].image_id, 9);
        assert_eq!(frame.new_image_pixels.len(), 1);
        assert_eq!(frame.new_image_pixels[0].width, 1);
        assert_eq!(frame.new_image_pixels[0].height, 1);

        // Word selection and plain-text extraction.
        term.select_word_at(1, 0);
        assert_eq!(term.selected_text().as_deref(), Some("hello"));
        term.clear_selection();
        assert_eq!(term.selected_text(), None);

        // Bracketed paste mode 2004 + focus reporting mode 1004.
        term.write_vt(b"\x1b[?2004h\x1b[?1004h");
        assert_eq!(
            term.encode_paste("abc\x1b[201~def"),
            b"\x1b[200~abcdef\x1b[201~"
        );
        assert_eq!(term.encode_focus(true), b"\x1b[I");
        assert_eq!(term.encode_focus(false), b"\x1b[O");

        // Ctrl+C encodes to ETX (0x03) both with utf8=None and with xkbcommon's utf8="\x03".
        let encoded = term.encode_key(
            key::Key::C,
            KeyMods {
                ctrl: true,
                ..Default::default()
            },
            None,
            Some('c'),
            key::Action::Press,
        );
        assert_eq!(encoded, vec![0x03]);

        let encoded_with_ctrl_utf8 = term.encode_key(
            key::Key::C,
            KeyMods {
                ctrl: true,
                ..Default::default()
            },
            Some("\x03"),
            Some('c'),
            key::Action::Press,
        );
        assert_eq!(encoded_with_ctrl_utf8, vec![0x03]);

        // Ctrl+D, Enter, Backspace, Shift+A, Shift+1 (!) with xkbcommon-style utf8.
        assert_eq!(
            term.encode_key(
                key::Key::D,
                KeyMods {
                    ctrl: true,
                    ..Default::default()
                },
                Some("\x04"),
                Some('d'),
                key::Action::Press,
            ),
            vec![0x04]
        );
        assert_eq!(
            term.encode_key(
                key::Key::Enter,
                KeyMods::default(),
                Some("\r"),
                Some('\r'),
                key::Action::Press,
            ),
            b"\r"
        );
        assert_eq!(
            term.encode_key(
                key::Key::A,
                KeyMods {
                    shift: true,
                    ..Default::default()
                },
                Some("A"),
                Some('a'),
                key::Action::Press,
            ),
            b"A"
        );
        assert_eq!(
            term.encode_key(
                key::Key::Digit1,
                KeyMods {
                    shift: true,
                    ..Default::default()
                },
                Some("!"),
                Some('1'),
                key::Action::Press,
            ),
            b"!"
        );
    }

    #[test]
    fn answers_ratatui_image_queries_and_captures_screen_text() {
        let colors = ColorConfig::default();
        let mut term = Term::new(80, 24, 9, 18, &colors, CursorShape::Block, 16 * 1024 * 1024)
            .expect("terminal init");

        // Exactly what ratatui-image Picker::from_query_stdio() sends:
        // Kitty probe + CSI 16t (cell size) + CSI c (DA1) + CSI > q (XTVERSION) + CSI ? 996 n.
        term.write_vt(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[16t\x1b[c\x1b[>q\x1b[?996n");

        let replies: Vec<u8> = term
            .drain_effects()
            .into_iter()
            .filter_map(|e| match e {
                TermEffect::PtyWrite(b) => Some(b),
                _ => None,
            })
            .flatten()
            .collect();
        let reply_str = String::from_utf8_lossy(&replies);
        assert!(
            reply_str.contains("\x1b_Gi=31;OK\x1b\\"),
            "missing Kitty OK reply: {reply_str:?}"
        );
        assert!(
            reply_str.contains("\x1b[6;18;9t"),
            "missing CSI 16t cell size reply: {reply_str:?}"
        );
        assert!(
            reply_str.contains("\x1b[?62;"),
            "missing DA1 reply: {reply_str:?}"
        );
        assert!(
            reply_str.contains("forn "),
            "missing XTVERSION reply: {reply_str:?}"
        );
        assert!(
            reply_str.contains("\x1b[?997;1n"),
            "missing dark color-scheme reply: {reply_str:?}"
        );

        // Styled screen_text capture for buff.
        term.write_vt(b"\x1b[1;32mhello\x1b[0m world\r\n");
        let vt = term.screen_text(ScreenFormat::Vt, 1_048_576).unwrap();
        assert!(
            vt.contains("hello") && vt.contains("world"),
            "vt capture: {vt:?}"
        );
        assert!(
            vt.contains("\x1b["),
            "expected SGR escape sequences in vt capture: {vt:?}"
        );

        let plain = term.screen_text(ScreenFormat::Plain, 1_048_576).unwrap();
        assert!(plain.contains("hello world"));
        assert!(!plain.contains("\x1b["));
    }

    #[test]
    fn supports_scrollback_search_osc133_osc8_progress_and_notifications() {
        let colors = ColorConfig::default();
        let mut term = Term::new(80, 10, 8, 16, &colors, CursorShape::Block, 1024 * 1024)
            .expect("terminal init");

        // OSC 133 semantic prompt + output, OSC 8 hyperlink, OSC 9;4 progress, OSC 777 notification.
        term.write_vt(b"\x1b]133;A\x07$ \x1b]133;B\x07cargo test\x1b]133;C\x07\r\n");
        term.write_vt(b"all tests passed needle-one\r\n");
        term.write_vt(b"\x1b]8;;https://example.com\x07click-here\x1b]8;;\x07 needle-two\r\n");
        term.write_vt(b"\x1b]133;D;0\x07");
        term.write_vt(b"\x1b]9;4;1;42\x07");
        term.write_vt(b"\x1b]777;notify;Build Done;0 errors\x07");

        let effects = term.drain_effects();
        assert!(effects.iter().any(|e| matches!(
            e,
            TermEffect::Progress(ProgressInfo {
                kind: ProgressKind::Set,
                percent: Some(42)
            })
        )));
        assert!(effects.iter().any(|e| matches!(
            e,
            TermEffect::Notification { title, body } if title == "Build Done" && body == "0 errors"
        )));

        // OSC 133 last command output extraction.
        let out = term.last_command_output().expect("expected OSC 133 output");
        assert!(out.contains("needle-one"));

        // OSC 8 hyperlink lookup at row 2, col 2 ("click-here").
        assert_eq!(
            term.hyperlink_at(2, 2).as_deref(),
            Some("https://example.com")
        );

        // Built-in libghostty-vt scrollback search.
        term.search_open();
        term.search_set_query("needle");
        let summary = term.search_summary().unwrap();
        assert_eq!(summary.total_matches, 2);
        let frame = term.extract_frame(true).unwrap().expect("frame dirty");
        assert_eq!(frame.search_highlights.len(), 2);
        term.search_close();
        assert!(!term.search_active());
    }

    #[test]
    fn partial_row_dirty_caching_preserves_clean_rows_and_updates_dirty_row() {
        let colors = ColorConfig::default();
        let mut term = Term::new(80, 20, 8, 16, &colors, CursorShape::Block, 1024 * 1024)
            .expect("terminal init");
        let mut frame = FrameData::default();

        // Populate multiple rows and extract full initial frame.
        term.write_vt(b"\x1b[1;1HROW0-STATIC\x1b[6;1HROW5-BEFORE\x1b[15;1HROW14-STATIC");
        assert!(term.extract_frame_into(true, &mut frame).unwrap());
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.row == 0 && c.col == 0 && c.text == CellText::Char('R'))
        );
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.row == 5 && c.col == 5 && c.text == CellText::Char('B'))
        );
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.row == 14 && c.col == 0 && c.text == CellText::Char('R'))
        );

        // Update only row 5 (Partial dirty); row 0 & 14 must stay preserved via cached_rows.
        term.write_vt(b"\x1b[6;1HROW5-AFTER!");
        assert!(term.extract_frame_into(true, &mut frame).unwrap());
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.row == 0 && c.col == 0 && c.text == CellText::Char('R'))
        );
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.row == 5 && c.col == 5 && c.text == CellText::Char('A'))
        );
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.row == 14 && c.col == 0 && c.text == CellText::Char('R'))
        );

        // Clean again when no more VT writes occur.
        assert!(!term.extract_frame_into(true, &mut frame).unwrap());
    }

    #[test]
    fn encodes_sgr_mouse_drag_with_button_and_deduplicates_same_cell() {
        let colors = ColorConfig::default();
        let mut term = Term::new(80, 24, 10, 20, &colors, CursorShape::Block, 1024 * 1024)
            .expect("terminal init");

        // Button-event mouse tracking (1002) + SGR format (1006), as used by hexe/krax/tmux.
        term.write_vt(b"\x1b[?1002h\x1b[?1006h");
        assert!(term.mouse_tracking_enabled());

        // Press Left at cell (1, 1) -> pixel (15, 30) => 1-based (2, 2).
        let press = term.encode_mouse(MouseInput {
            action: mouse::Action::Press,
            button: Some(mouse::Button::Left),
            mods: KeyMods::default(),
            x_px: 15.0,
            y_px: 30.0,
            screen_w: 800,
            screen_h: 480,
            pad_x: 0,
            pad_y: 0,
            any_button_pressed: true,
        });
        assert_eq!(press, b"\x1b[<0;2;2M");

        // Sub-cell motion within cell (1, 1) is deduplicated by `track_last_cell`.
        let same_cell = term.encode_mouse(MouseInput {
            action: mouse::Action::Motion,
            button: Some(mouse::Button::Left),
            mods: KeyMods::default(),
            x_px: 18.0,
            y_px: 31.0,
            screen_w: 800,
            screen_h: 480,
            pad_x: 0,
            pad_y: 0,
            any_button_pressed: true,
        });
        assert!(
            same_cell.is_empty(),
            "same-cell drag should be deduplicated: {same_cell:?}"
        );

        // Dragging into cell (3, 1) with `button: Some(Left)` emits SGR drag code 32 (not hover 35).
        let drag = term.encode_mouse(MouseInput {
            action: mouse::Action::Motion,
            button: Some(mouse::Button::Left),
            mods: KeyMods::default(),
            x_px: 35.0,
            y_px: 30.0,
            screen_w: 800,
            screen_h: 480,
            pad_x: 0,
            pad_y: 0,
            any_button_pressed: true,
        });
        assert_eq!(drag, b"\x1b[<32;4;2M");

        let release = term.encode_mouse(MouseInput {
            action: mouse::Action::Release,
            button: Some(mouse::Button::Left),
            mods: KeyMods::default(),
            x_px: 35.0,
            y_px: 30.0,
            screen_w: 800,
            screen_h: 480,
            pad_x: 0,
            pad_y: 0,
            any_button_pressed: false,
        });
        assert_eq!(release, b"\x1b[<0;4;2m");
    }

    #[test]
    fn encodes_sgr_vertical_and_horizontal_scroll_buttons() {
        let colors = ColorConfig::default();
        let mut term = Term::new(80, 24, 10, 20, &colors, CursorShape::Block, 1024 * 1024)
            .expect("terminal init");

        // Normal mouse tracking (1000) + SGR format (1006), matching `fex` / crossterm.
        term.write_vt(b"\x1b[?1000h\x1b[?1006h");
        assert!(term.mouse_tracking_enabled());

        let encode_scroll = |term: &mut Term, button: mouse::Button, mods: KeyMods| {
            term.encode_mouse(MouseInput {
                action: mouse::Action::Press,
                button: Some(button),
                mods,
                x_px: 15.0,
                y_px: 30.0,
                screen_w: 800,
                screen_h: 480,
                pad_x: 0,
                pad_y: 0,
                any_button_pressed: false,
            })
        };

        assert_eq!(
            encode_scroll(&mut term, mouse::Button::Four, KeyMods::default()),
            b"\x1b[<64;2;2M"
        );
        assert_eq!(
            encode_scroll(&mut term, mouse::Button::Five, KeyMods::default()),
            b"\x1b[<65;2;2M"
        );
        assert_eq!(
            encode_scroll(&mut term, mouse::Button::Six, KeyMods::default()),
            b"\x1b[<66;2;2M"
        );
        // Repeated wheel press at the same cell must not be deduplicated by `track_last_cell`.
        assert_eq!(
            encode_scroll(&mut term, mouse::Button::Six, KeyMods::default()),
            b"\x1b[<66;2;2M"
        );
        assert_eq!(
            encode_scroll(&mut term, mouse::Button::Seven, KeyMods::default()),
            b"\x1b[<67;2;2M"
        );

        let ctrl = KeyMods {
            ctrl: true,
            ..KeyMods::default()
        };
        assert_eq!(
            encode_scroll(&mut term, mouse::Button::Six, ctrl),
            b"\x1b[<82;2;2M"
        );
    }

    #[test]
    fn selects_normal_and_rectangular_text_on_alt_screen() {
        let colors = ColorConfig::default();
        let mut term = Term::new(40, 10, 8, 16, &colors, CursorShape::Block, 1024 * 1024)
            .expect("terminal init");
        let mut frame = FrameData::default();

        // Enter alternate screen with a two-pane multiplexer layout separated by `│`.
        term.write_vt(
            b"\x1b[?1049h\x1b[1;1Hleft-1 \xe2\x94\x82 right-1\x1b[2;1Hleft-2 \xe2\x94\x82 right-2",
        );
        assert!(term.is_alt_screen());
        assert!(term.extract_frame_into(true, &mut frame).unwrap());

        // Rectangular selection over only the left pane (cols 0..=5, rows 0..=1).
        term.begin_selection(0, 0, true);
        term.update_selection(5, 1);
        let rect_text = term
            .selected_text()
            .expect("expected rectangular selection");
        assert!(rect_text.contains("left-1") && rect_text.contains("left-2"));
        assert!(
            !rect_text.contains("right-1"),
            "rect selection leaked across pane: {rect_text:?}"
        );

        assert!(term.extract_frame_into(true, &mut frame).unwrap());
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.row == 0 && c.col == 0 && c.selected)
        );
        assert!(
            !frame
                .cells
                .iter()
                .any(|c| c.row == 0 && c.col == 10 && c.selected)
        );

        // An unrelated row update (e.g. a multiplexer status bar tick) preserves the selection.
        term.write_vt(b"\x1b[5;1Htick");
        assert!(term.extract_frame_into(true, &mut frame).unwrap());
        assert!(
            frame
                .cells
                .iter()
                .any(|c| c.row == 0 && c.col == 0 && c.selected)
        );

        // Clearing the selection (or overwriting a selected row) clears highlights cleanly
        // with no stale `selected = true` cells remaining in `cached_rows`.
        term.write_vt(b"\x1b[1;1HOVERWRITTEN");
        if term.selected_text().is_some() {
            term.clear_selection();
        }
        assert!(term.extract_frame_into(true, &mut frame).unwrap());
        assert!(
            !frame.cells.iter().any(|c| c.selected),
            "stale selection highlight remained"
        );
    }

    #[test]
    fn selection_anchor_tracks_across_scrollback_drag() {
        let colors = ColorConfig::default();
        let mut term = Term::new(24, 10, 8, 16, &colors, CursorShape::Block, 1024 * 1024)
            .expect("terminal init");

        // Write 40 lines so lines 00..29 are in scrollback history and 30..39 are visible.
        let mut buf = String::new();
        for i in 0..40 {
            if i > 0 {
                buf.push_str("\r\n");
            }
            buf.push_str(&format!("line-{i:02}"));
        }
        term.write_vt(buf.as_bytes());

        assert!(term.can_scroll_up());
        assert!(!term.can_scroll_down());

        // Start dragging on visible row 8 ("line-38"), then scroll up 15 lines into history
        // and drag to the top visible row ("line-15").
        term.begin_selection(6, 8, false);
        assert!(term.has_selection_anchor());

        term.scroll_delta(-15);
        assert!(term.can_scroll_down());
        term.update_selection(0, 0);

        let text = term
            .selected_text()
            .expect("expected cross-scrollback selection");
        assert!(
            text.contains("line-15"),
            "missing top history line: {text:?}"
        );
        assert!(
            text.contains("line-30"),
            "missing mid boundary line: {text:?}"
        );
        assert!(
            text.contains("line-38"),
            "missing anchored bottom line: {text:?}"
        );
        assert!(
            !text.contains("line-39"),
            "over-selected past anchor: {text:?}"
        );

        // Releasing the drag keeps the committed selection intact while dropping the tracked pin.
        term.end_selection_drag();
        assert!(!term.has_selection_anchor());
        assert_eq!(term.selected_text().as_deref(), Some(text.as_str()));
    }

    #[test]
    fn zero_kitty_limit_disables_graphics() {
        let term = Term::new(
            20,
            10,
            8,
            16,
            &ColorConfig::default(),
            CursorShape::Block,
            0,
        )
        .unwrap();
        assert_eq!(term.terminal.kitty_image_storage_limit().unwrap(), 0);
    }

    #[test]
    fn kitty_shm_and_file_transfers_enabled_and_inplace_frame_updates_reupload() {
        let colors = ColorConfig::default();
        let mut term = Term::new(20, 10, 8, 16, &colors, CursorShape::Block, 64 * 1024 * 1024)
            .expect("terminal init");
        assert!(!term.terminal.is_kitty_image_from_file_allowed().unwrap());
        assert!(
            !term
                .terminal
                .is_kitty_image_from_shared_mem_allowed()
                .unwrap()
        );
        term.set_image_sources(true, true).unwrap();
        assert!(
            term.terminal
                .is_kitty_image_from_shared_mem_allowed()
                .unwrap()
        );
        assert!(term.terminal.is_kitty_image_from_file_allowed().unwrap());

        let mut frame = FrameData::default();
        // Frame 1: 1x1 red pixel at image id 1 (`\xff\x00\x00` -> "/wAA").
        term.write_vt(b"\x1b_Ga=T,f=24,s=1,v=1,i=1,q=2;/wAA\x1b\\");
        assert!(term.extract_frame_into(true, &mut frame).unwrap());
        assert_eq!(frame.new_image_pixels.len(), 1);
        assert_eq!(frame.new_image_pixels[0].image_id, 1);
        assert_eq!(frame.new_image_pixels[0].rgba, vec![255, 0, 0, 255]);

        // Frame 2: overwrite same image id 1 with 1x1 green pixel (`\x00\xff\x00` -> "AP8A").
        term.write_vt(b"\x1b_Ga=T,f=24,s=1,v=1,i=1,q=2;AP8A\x1b\\");
        assert!(term.extract_frame_into(true, &mut frame).unwrap());
        assert_eq!(frame.new_image_pixels.len(), 1);
        assert_eq!(frame.new_image_pixels[0].image_id, 1);
        assert_eq!(frame.new_image_pixels[0].rgba, vec![0, 255, 0, 255]);
    }

    fn test_term(cursor: CursorShape) -> Term {
        Term::new(40, 10, 9, 18, &ColorConfig::default(), cursor, 1 << 20).unwrap()
    }

    #[test]
    fn styled_underlines_preserve_rgb_palette_and_reset() {
        let mut term = test_term(CursorShape::Block);
        term.write_vt(
            b"\x1b[4:3;58:2::11:22:33mA\x1b[4:2;58:5:1mB\x1b[4:4;59mC\x1b[4:5mD\x1b[24mE",
        );
        let mut frame = FrameData::default();
        term.extract_frame_into(true, &mut frame).unwrap();
        let flags = |i: usize| frame.cells[i].flags;
        assert_eq!(flags(0).underline, Some(Underline::Curly));
        assert_eq!(flags(0).underline_color, Some(Rgb::new(11, 22, 33)));
        assert_eq!(flags(1).underline, Some(Underline::Double));
        assert_eq!(
            flags(1).underline_color,
            Some(ColorConfig::default().palette[1])
        );
        assert_eq!(flags(2).underline, Some(Underline::Dotted));
        assert_eq!(flags(2).underline_color, None);
        assert_eq!(flags(3).underline, Some(Underline::Dashed));
        assert_eq!(flags(4).underline, None);
    }

    #[test]
    fn scrollback_limit_follows_configured_line_count() {
        let mut term = test_term(CursorShape::Block);
        let fill = |term: &mut Term| {
            for i in 0..20_000 {
                term.write_vt(format!("line {i}\r\n").as_bytes());
            }
            term.terminal.scrollback_rows().unwrap()
        };
        term.set_scrollback(10_000).unwrap();
        let rows = fill(&mut term);
        // History is pruned a whole page (a few hundred rows) at a time.
        assert!((9_000..=11_000).contains(&rows), "kept {rows} rows");

        term.set_scrollback(0).unwrap();
        assert_eq!(fill(&mut term), 0);
    }

    #[test]
    fn program_cursor_style_overrides_configured_default() {
        let mut term = test_term(CursorShape::Bar);
        let cursor = |term: &mut Term| {
            term.mark_dirty();
            let c = term.extract_frame(true).unwrap().unwrap().cursor.unwrap();
            (c.shape, c.blinking)
        };
        assert_eq!(cursor(&mut term), (CursorShape::Bar, false));
        term.write_vt(b"\x1b[2 q");
        assert_eq!(cursor(&mut term), (CursorShape::Block, false));
        // A config reload must not override the program's choice.
        term.set_default_cursor(CursorShape::Underline, true);
        assert_eq!(cursor(&mut term), (CursorShape::Block, false));
        term.write_vt(b"\x1b[0 q");
        assert_eq!(cursor(&mut term), (CursorShape::Underline, true));
        // With no program override, a reload applies straight away.
        term.set_default_cursor(CursorShape::Bar, false);
        assert_eq!(cursor(&mut term), (CursorShape::Bar, false));
    }

    #[test]
    fn kitty_image_animation_advances_and_reuploads_frames() {
        let mut term = test_term(CursorShape::Block);
        // 1x1 RGBA: red root frame, blue second frame, 100 ms gaps, looping.
        term.write_vt(b"\x1b_Ga=T,i=5,f=32,s=1,v=1,q=2;/wAA/w==\x1b\\");
        term.write_vt(b"\x1b_Ga=f,i=5,f=32,s=1,v=1,z=100,q=2;AAD//w==\x1b\\");
        term.write_vt(b"\x1b_Ga=a,i=5,r=1,z=100,q=2\x1b\\");
        term.write_vt(b"\x1b_Ga=a,i=5,s=3,v=1,q=2\x1b\\");

        let due = term
            .tick_image_animations(1_000)
            .expect("animation is playing");
        let first = term.extract_frame(true).unwrap().unwrap();
        assert_eq!(first.new_image_pixels[0].rgba, [255, 0, 0, 255]);
        assert!(due > 1_000);

        assert!(term.tick_image_animations(due).is_some());
        let second = term
            .extract_frame(true)
            .unwrap()
            .expect("new frame is drawn");
        assert_eq!(second.new_image_pixels[0].rgba, [0, 0, 255, 255]);
    }

    #[test]
    fn unshifted_codepoint_only_changes_kitty_protocol_encoding() {
        let mut term = test_term(CursorShape::Block);
        let mods = KeyMods {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let encode = |term: &mut Term, cp| {
            term.encode_key(key::Key::A, mods, None, Some(cp), key::Action::Press)
        };
        assert_eq!(encode(&mut term, 'a'), encode(&mut term, 'A'));
        term.write_vt(b"\x1b[>1u");
        assert_eq!(encode(&mut term, 'a'), b"\x1b[97;6u");
    }
}
