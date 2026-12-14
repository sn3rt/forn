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
    kitty::graphics::ImageFormat,
    key,
    mode::Mode,
    mouse,
    point::{Coordinate, Point},
    render::{CellIterator, Dirty, ImageIterator, ImageLayer, ImageProtocol, RenderState, RowIterator},
    report::{ColorScheme, SizeReportSize},
    screen::CellWide,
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

/// Side effects raised synchronously during `Terminal::vt_write`, queued for the
/// main Wayland/calloop event loop to process safely.
#[derive(Debug, Clone)]
pub enum TermEffect {
    PtyWrite(Vec<u8>),
    TitleChanged(String),
    PwdChanged(String),
    Bell,
    ClipboardWrite(String),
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
            self.queue.borrow_mut().push(TermEffect::TitleChanged(title));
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

impl effect::OnClipboardWrite for EffectCollector {
    fn on_clipboard_write<'t>(
        &mut self,
        _terminal: &'t Terminal<'_>,
        write: effect::ClipboardWrite<'t>,
    ) -> effect::Replied {
        for item in write.contents() {
            if item.mime.is_empty() || item.mime == b"text/plain" || item.mime == b"text/plain;charset=utf-8" {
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
    pub underline: bool,
    pub strikethrough: bool,
    pub wide_spacer: bool,
}

/// Single renderable cell extracted from `RenderState`.
#[derive(Debug, Clone)]
pub struct RenderCell {
    pub col: u16,
    pub row: u16,
    pub text: String,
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
}

/// Extracted frame snapshot ready for the wgpu renderer.
#[derive(Debug, Clone)]
pub struct FrameData {
    pub default_bg: Rgb,
    pub cells: Vec<RenderCell>,
    pub cursor: Option<RenderCursor>,
    pub images: Vec<KittyPlacement>,
    pub new_image_pixels: Vec<KittyImagePixels>,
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
    selection_anchor: Option<(u16, u32)>,
    uploaded_images: std::collections::HashMap<u32, u64>,
    cached_placements: Vec<KittyPlacement>,
    last_image_gen: u64,
    have_image_list: bool,
    dirty_force: bool,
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
        if kitty_limit > 0 {
            terminal.set_kitty_image_storage_limit(Some(kitty_limit as u64))?;
        }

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
            .with_on_clipboard_write()?;

        let mut term = Self {
            terminal,
            render_state: RenderState::new()?,
            row_iter: RowIterator::new()?,
            cell_iter: CellIterator::new()?,
            image_iter: ImageIterator::new()?,
            key_encoder: key::Encoder::new()?,
            mouse_encoder: mouse::Encoder::new()?,
            effects,
            shared_info,
            cols,
            rows,
            cell_w,
            cell_h,
            default_cursor,
            selection_anchor: None,
            uploaded_images: std::collections::HashMap::new(),
            cached_placements: Vec::new(),
            last_image_gen: 0,
            have_image_list: false,
            dirty_force: true,
        };
        term.apply_colors(colors)?;
        Ok(term)
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn set_default_cursor(&mut self, shape: CursorShape) {
        self.default_cursor = shape;
        self.dirty_force = true;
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
        let _ = self.terminal.scroll_viewport(ScrollViewport::Bottom);
        self.dirty_force = true;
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
        self.terminal.mode(Mode::NORMAL_MOUSE).unwrap_or(false)
            || self.terminal.mode(Mode::BUTTON_MOUSE).unwrap_or(false)
            || self.terminal.mode(Mode::ANY_MOUSE).unwrap_or(false)
    }

    /// Encode a pointer event if mouse tracking is active.
    pub fn encode_mouse(&mut self, input: MouseInput) -> Vec<u8> {
        if !self.mouse_tracking_enabled() {
            return Vec::new();
        }
        self.mouse_encoder
            .set_options_from_terminal(&self.terminal)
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
        let bracketed = self
            .terminal
            .mode(Mode::BRACKETED_PASTE)
            .unwrap_or(false);
        // Normalize CRLF/LF to CR for terminal input and strip any embedded bracketed-paste end sequence.
        let sanitized = text.replace("\x1b[201~", "").replace("\r\n", "\r").replace('\n', "\r");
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
        if !self
            .terminal
            .mode(Mode::FOCUS_EVENT)
            .unwrap_or(false)
        {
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

    pub fn begin_selection(&mut self, col: u16, row: u32) {
        self.selection_anchor = Some((col, row));
        let _ = self.terminal.set_selection(None);
        self.dirty_force = true;
    }

    pub fn update_selection(&mut self, col: u16, row: u32) {
        let Some((ax, ay)) = self.selection_anchor else {
            return;
        };
        if let (Ok(start), Ok(end)) = (
            self.terminal
                .grid_ref(Point::Viewport(Coordinate { x: ax, y: ay })),
            self.terminal
                .grid_ref(Point::Viewport(Coordinate { x: col, y: row })),
        ) {
            let sel = self.terminal.select(start, end, false);
            let _ = self.terminal.set_selection(Some(sel));
            self.dirty_force = true;
        }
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
        self.selection_anchor = None;
        let _ = self.terminal.set_selection(None);
        self.dirty_force = true;
    }

    /// Extract currently selected text as plain UTF-8 (for clipboard copy).
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.terminal.selection().ok()??;
        let mut formatter = Formatter::new(&self.terminal).ok()?;
        formatter
            .set_format(Format::Plain)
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
                self.terminal.grid_ref(Point::Viewport(Coordinate { x: 0, y: 0 })),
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

    /// Update `RenderState` from the VT terminal and extract a render frame if dirty.
    /// Returns `Ok(None)` when nothing changed and `dirty_force` is false.
    pub fn extract_frame(&mut self, focused: bool) -> Result<Option<FrameData>, VtError> {
        let snapshot = self.render_state.update(&self.terminal)?;
        let dirty = snapshot.dirty()?;
        let img_gen = snapshot.image_placements_generation().unwrap_or(0);
        let images_changed = !self.have_image_list || img_gen != self.last_image_gen;

        if !self.dirty_force && matches!(dirty, Dirty::Clean) && !images_changed {
            return Ok(None);
        }

        let vt_colors = snapshot.colors()?;
        let default_fg = from_vt_rgb(vt_colors.foreground);
        let default_bg = from_vt_rgb(vt_colors.background);

        let mut cells = Vec::with_capacity(self.cols as usize * self.rows as usize);
        let mut row_it = self.row_iter.update(&snapshot)?;
        let mut y: u16 = 0;

        while let Some(row) = row_it.next() {
            let sel_range = row.selection().ok().flatten();
            let mut cell_it = self.cell_iter.update(row)?;
            let mut x: u16 = 0;

            while let Some(cell) = cell_it.next() {
                let selected = sel_range
                    .map(|r| x >= r.start_x && x <= r.end_x)
                    .unwrap_or(false);
                let style = cell.style()?;
                let raw_fg = cell.fg_color()?.map(from_vt_rgb).unwrap_or(default_fg);
                let raw_bg = cell.bg_color()?.map(from_vt_rgb);

                let (fg, bg) = if style.inverse {
                    (raw_bg.unwrap_or(default_bg), Some(raw_fg))
                } else {
                    (raw_fg, raw_bg)
                };

                let graphemes = cell.graphemes()?;
                // Kitty virtual image placeholder (U+10EEEE) carries image ID in fg/underline
                // metadata; never render it as visible text or decoration.
                let is_kitty_placeholder = graphemes.first() == Some(&'\u{10EEEE}');
                let text: String = if style.invisible || is_kitty_placeholder || graphemes.is_empty() {
                    String::new()
                } else {
                    graphemes.iter().copied().collect()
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
                    underline: !is_kitty_placeholder
                        && style.underline != libghostty_vt::style::Underline::None,
                    strikethrough: !is_kitty_placeholder && style.strikethrough,
                    wide_spacer,
                };

                if !text.is_empty() || bg.is_some() || selected || flags.underline || flags.strikethrough {
                    cells.push(RenderCell {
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
            y = y.saturating_add(1);
        }

        // Cursor state
        let vt_cursor = snapshot.cursor()?;
        let cursor = if vt_cursor.visible {
            vt_cursor.viewport.map(|vp| {
                let (shape, hollow) = match vt_cursor.visual_style {
                    CursorStyle::Bar => (CursorShape::Bar, false),
                    CursorStyle::Underline => (CursorShape::Underline, false),
                    CursorStyle::BlockHollow => (CursorShape::Block, true),
                    CursorStyle::Block => (self.default_cursor, !focused),
                    _ => (self.default_cursor, !focused),
                };
                RenderCursor {
                    col: vp.x,
                    row: vp.y,
                    shape,
                    hollow,
                }
            })
        } else {
            None
        };

        // Kitty graphics placements + newly-changed pixel uploads
        let mut new_image_pixels = Vec::new();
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
                        new_image_pixels.push(pixels);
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

        let _ = snapshot.set_dirty(Dirty::Clean);
        self.dirty_force = false;

        Ok(Some(FrameData {
            default_bg,
            cells,
            cursor,
            images: self.cached_placements.clone(),
            new_image_pixels,
        }))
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
        assert!(effects.iter().any(|e| matches!(e, TermEffect::TitleChanged(t) if t == "forn-test")));
        assert!(effects.iter().any(|e| matches!(e, TermEffect::Bell)));

        let frame = term.extract_frame(true).unwrap().expect("frame should be dirty");
        assert!(frame.cells.iter().any(|c| c.text == "H"));
        assert!(frame.cells.iter().any(|c| c.text == "f" && c.flags.bold));
        assert_eq!(frame.images.len(), 1);
        assert_eq!(frame.images[0].image_id, 7);
        assert_eq!(frame.new_image_pixels.len(), 1);
        assert_eq!(frame.new_image_pixels[0].rgba, vec![255, 0, 0, 255]);

        // Second frame with no changes returns None (dirty tracking works).
        assert!(term.extract_frame(true).unwrap().is_none());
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
        assert_eq!(term.encode_paste("abc\x1b[201~def"), b"\x1b[200~abcdef\x1b[201~");
        assert_eq!(term.encode_focus(true), b"\x1b[I");
        assert_eq!(term.encode_focus(false), b"\x1b[O");

        // Ctrl+C encodes to ETX (0x03) both with utf8=None and with xkbcommon's utf8="\x03".
        let encoded = term.encode_key(
            key::Key::C,
            KeyMods { ctrl: true, ..Default::default() },
            None,
            Some('c'),
            key::Action::Press,
        );
        assert_eq!(encoded, vec![0x03]);

        let encoded_with_ctrl_utf8 = term.encode_key(
            key::Key::C,
            KeyMods { ctrl: true, ..Default::default() },
            Some("\x03"),
            Some('c'),
            key::Action::Press,
        );
        assert_eq!(encoded_with_ctrl_utf8, vec![0x03]);

        // Ctrl+D, Enter, Backspace, Shift+A, Shift+1 (!) with xkbcommon-style utf8.
        assert_eq!(
            term.encode_key(
                key::Key::D,
                KeyMods { ctrl: true, ..Default::default() },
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
                KeyMods { shift: true, ..Default::default() },
                Some("A"),
                Some('a'),
                key::Action::Press,
            ),
            b"A"
        );
        assert_eq!(
            term.encode_key(
                key::Key::Digit1,
                KeyMods { shift: true, ..Default::default() },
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
        assert!(reply_str.contains("\x1b_Gi=31;OK\x1b\\"), "missing Kitty OK reply: {reply_str:?}");
        assert!(reply_str.contains("\x1b[6;18;9t"), "missing CSI 16t cell size reply: {reply_str:?}");
        assert!(reply_str.contains("\x1b[?62;"), "missing DA1 reply: {reply_str:?}");
        assert!(reply_str.contains("forn "), "missing XTVERSION reply: {reply_str:?}");
        assert!(reply_str.contains("\x1b[?997;1n"), "missing dark color-scheme reply: {reply_str:?}");

        // Styled screen_text capture for buff.
        term.write_vt(b"\x1b[1;32mhello\x1b[0m world\r\n");
        let vt = term.screen_text(ScreenFormat::Vt, 1_048_576).unwrap();
        assert!(vt.contains("hello") && vt.contains("world"), "vt capture: {vt:?}");
        assert!(vt.contains("\x1b["), "expected SGR escape sequences in vt capture: {vt:?}");

        let plain = term.screen_text(ScreenFormat::Plain, 1_048_576).unwrap();
        assert!(plain.contains("hello world"));
        assert!(!plain.contains("\x1b["));
    }
}
