use std::cell::RefCell;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use calloop::channel::{self, Event as ChannelEvent, Sender as ChannelSender};
use calloop::generic::Generic;
use calloop::signals::{Signal, Signals};
use calloop::{EventLoop, Interest, Mode, PostAction};
use calloop_wayland_source::WaylandSource;
use kine::clock::{Dir, Easing, Timeline};
use libghostty_vt::{key as vt_key, mouse as vt_mouse};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData};
use smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler;
use smithay_client_toolkit::data_device_manager::data_offer::{DataOfferHandler, DragOffer};
use smithay_client_toolkit::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler,
};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keymap, Keysym, Modifiers, RepeatInfo};
use smithay_client_toolkit::seat::pointer::{
    AxisScroll, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, CursorIcon, PointerEvent, PointerEventKind,
    PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_source, wl_keyboard, wl_output, wl_pointer,
    wl_seat, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use xkbcommon::xkb;

use crate::config::{Action, Config, DropPickerMode, KeyCombo, KeyMods, LayerAnchor};
use crate::font::FontAtlas;
use crate::hints::{self, DropExecution, DropPicker, HelpOverlay, HintKind, HintMode};
use crate::ipc::IpcServer;
use crate::lua::{KeyHookResult, LiveCommand, LuaHost};
use crate::portal;
use crate::pty::Pty;
use crate::render::{
    DropPickerHit, FrameOverlays, Renderer, drop_picker_hit_test, help_overlay_hit_test,
    help_overlay_max_visible,
};
use crate::term::{FrameData, MouseInput, ProgressInfo, ProgressKind, Term, TermEffect};

const DOUBLE_CLICK_MS: u128 = 350;
const TOAST_DURATION: Duration = Duration::from_millis(1600);
const SYNC_OUTPUT_MAX_WAIT: Duration = Duration::from_millis(33);
const PTY_READ_BUDGET_BYTES: usize = 256 * 1024;
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);
/// Leave the cursor solid after this long without input or movement, so an idle window sleeps.
const CURSOR_BLINK_STOP_AFTER: Duration = Duration::from_secs(15);

enum Confirmation {
    Paste(String),
    Clipboard(String),
    Close,
}

fn needs_paste_confirmation(text: &str) -> bool {
    text.chars().any(char::is_control)
}

fn read_offer(pipe: impl Read) -> std::io::Result<String> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut text = String::new();
    if pipe.take(LIMIT + 1).read_to_string(&mut text)? > LIMIT as usize {
        return Err(std::io::Error::other("clipboard/drop exceeds 8 MiB"));
    }
    Ok(text)
}

enum PipeResult {
    Clipboard(String),
    Drop { mime: String, data: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerDrag {
    None,
    /// Host-terminal text selection latched at Press (stays active even if Shift is released mid-drag).
    Selecting,
    /// Mouse press forwarded to the PTY multiplexer/TUI; Motion sends `Some(btn)` for real SGR Drag.
    Forwarded(vt_mouse::Button),
}

/// Converts Wayland `AxisScroll` events (high-res `value120` wheel ticks, legacy
/// `discrete` notches, and continuous touchpad `absolute` pixel deltas) into
/// discrete terminal scroll steps.
#[derive(Debug, Default)]
struct ScrollAccumulator {
    remainder_v120: i32,
    remainder_px: f64,
}

impl ScrollAccumulator {
    /// Wayland `wl_pointer::axis_value120` units per single logical wheel detent.
    const V120_PER_STEP: i32 = 120;
    /// Standard Wayland / libinput logical pixels per single continuous scroll step.
    const PIXELS_PER_STEP: f64 = 15.0;

    fn accumulate(&mut self, scroll: AxisScroll) -> i32 {
        let steps = if scroll.value120 != 0 {
            self.remainder_px = 0.0;
            if self.remainder_v120 != 0 && self.remainder_v120.signum() != scroll.value120.signum()
            {
                self.remainder_v120 = 0;
            }
            self.remainder_v120 = self.remainder_v120.saturating_add(scroll.value120);
            let whole = self.remainder_v120 / Self::V120_PER_STEP;
            self.remainder_v120 %= Self::V120_PER_STEP;
            whole
        } else if scroll.discrete != 0 {
            self.remainder_v120 = 0;
            self.remainder_px = 0.0;
            scroll.discrete
        } else if scroll.absolute != 0.0 {
            self.remainder_v120 = 0;
            // Drop stale opposite-sign remainder so direction reversals feel immediate.
            if self.remainder_px != 0.0 && self.remainder_px.signum() != scroll.absolute.signum() {
                self.remainder_px = 0.0;
            }
            self.remainder_px += scroll.absolute;
            let whole = (self.remainder_px / Self::PIXELS_PER_STEP).trunc() as i32;
            self.remainder_px -= f64::from(whole) * Self::PIXELS_PER_STEP;
            whole
        } else {
            0
        };
        if scroll.stop {
            self.reset();
        }
        steps
    }

    fn reset(&mut self) {
        self.remainder_v120 = 0;
        self.remainder_px = 0.0;
    }
}

struct ToastState {
    msg: String,
    shown_at: Instant,
    fade_ms: u32,
    fade_in: Timeline,
    fade_out: Timeline,
    fade_in_settled: bool,
}

impl ToastState {
    fn new(msg: String, now: Instant, overlay_ms: u32, enabled: bool) -> Self {
        let fade_ms = if enabled { overlay_ms.min(400) } else { 0 };
        let fade_dur = Duration::from_millis(u64::from(fade_ms));
        let fade_in = Timeline::start(Dir::In, fade_ms, now);
        let fade_out_at = now + TOAST_DURATION.saturating_sub(fade_dur);
        let fade_out = Timeline::start(Dir::Out, fade_ms, fade_out_at);
        Self {
            msg,
            shown_at: now,
            fade_ms,
            fade_in,
            fade_out,
            fade_in_settled: fade_ms == 0,
        }
    }

    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.shown_at) >= TOAST_DURATION
    }

    fn is_animating(&self, now: Instant) -> bool {
        self.fade_ms > 0
            && (!self.fade_in.is_finished(now)
                || !self.fade_in_settled
                || (now >= self.fade_out.start && !self.fade_out.is_finished(now)))
    }

    fn alpha(&self, now: Instant) -> f32 {
        if self.is_expired(now) {
            return 0.0;
        }
        if self.fade_ms == 0 {
            return 1.0;
        }
        if !self.fade_in.is_finished(now) {
            Easing::EaseOutCubic.eval(self.fade_in.progress_f64(now)) as f32
        } else if now >= self.fade_out.start {
            (1.0 - Easing::EaseOutQuad.eval(self.fade_out.progress_f64(now))) as f32
        } else {
            1.0
        }
    }
}

enum ShellSurface {
    Xdg(Window),
    Layer(LayerSurface),
}

impl ShellSurface {
    fn wl_surface(&self) -> &wl_surface::WlSurface {
        match self {
            Self::Xdg(w) => w.wl_surface(),
            Self::Layer(l) => l.wl_surface(),
        }
    }

    fn set_title(&self, title: &str) {
        if let Self::Xdg(w) = self {
            w.set_title(title);
        }
    }
}

pub fn run(mut lua_host: LuaHost, config: Config, cli: crate::CliArgs) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| {
        let wd = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "<unset>".into());
        let xdg = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "<unset>".into());
        format!(
            "failed to connect to Wayland display (WAYLAND_DISPLAY={wd}, XDG_RUNTIME_DIR={xdg}): {e}"
        )
    })?;

    let (globals, event_queue) = registry_queue_init::<AppState>(&conn)
        .map_err(|e| format!("failed to initialize Wayland registry: {e}"))?;
    let qh = event_queue.handle();

    let registry_state = RegistryState::new(&globals);
    let compositor_state = CompositorState::bind(&globals, &qh)
        .map_err(|e| format!("wl_compositor unavailable: {e}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm unavailable: {e}"))?;
    let seat_state = SeatState::new(&globals, &qh);
    let output_state = OutputState::new(&globals, &qh);
    let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();
    // Bind wl_data_device immediately for the initial seat (SCTK's SeatState::new binds
    // existing seats during startup without firing SeatHandler::new_seat).
    let data_device = data_device_manager.as_ref().and_then(|ddm| {
        seat_state
            .seats()
            .next()
            .map(|seat| ddm.get_data_device(&qh, &seat))
    });

    let fractional_scale_manager: Option<
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    > = globals.bind(&qh, 1..=1, ()).ok();
    let viewporter: Option<wp_viewporter::WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();

    let surface = compositor_state.create_surface(&qh);
    let _fractional_scale = fractional_scale_manager
        .as_ref()
        .map(|m| m.get_fractional_scale(&surface, &qh, ()));
    let viewport = viewporter
        .as_ref()
        .map(|v| v.get_viewport(&surface, &qh, ()));

    let scale_factor = 1.0_f64;
    let atlas = FontAtlas::new(&config.font, scale_factor);
    let metrics = atlas.metrics();

    let mut logical_w =
        (config.window.cols as u32 * metrics.width + config.window.padding_x * 2).max(64);
    let mut logical_h =
        (config.window.rows as u32 * metrics.height + config.window.padding_y * 2).max(64);

    let shell_surface = if let Some(ref lc) = config.window.layer {
        let layer_shell = LayerShell::bind(&globals, &qh).map_err(|e| {
            format!("zwlr_layer_shell_v1 unavailable on this compositor (--layer): {e}")
        })?;
        let ls = layer_shell.create_layer_surface(
            &qh,
            surface,
            Layer::Top,
            Some(config.window.app_id.clone()),
            None,
        );
        let anchor = match lc.anchor {
            LayerAnchor::Top => Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            LayerAnchor::Bottom => Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
            LayerAnchor::Left => Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM,
            LayerAnchor::Right => Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM,
            LayerAnchor::Center => Anchor::empty(),
        };
        ls.set_anchor(anchor);
        ls.set_margin(lc.margin, lc.margin, lc.margin, lc.margin);
        ls.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
        let req_w = if lc.width > 0 {
            lc.width
        } else if matches!(lc.anchor, LayerAnchor::Top | LayerAnchor::Bottom) {
            0
        } else {
            logical_w
        };
        let req_h = if lc.height > 0 {
            lc.height
        } else if matches!(lc.anchor, LayerAnchor::Left | LayerAnchor::Right) {
            0
        } else {
            logical_h
        };
        if req_w > 0 {
            logical_w = req_w;
        }
        if req_h > 0 {
            logical_h = req_h;
        }
        ls.set_size(req_w, req_h);
        ls.commit();
        ShellSurface::Layer(ls)
    } else {
        let xdg_shell =
            XdgShell::bind(&globals, &qh).map_err(|e| format!("xdg_wm_base unavailable: {e}"))?;
        let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
        window.set_title(&config.window.title);
        window.set_app_id(&config.window.app_id);
        window.set_min_size(Some((metrics.width * 4 + 16, metrics.height * 2 + 16)));
        window.commit();
        ShellSurface::Xdg(window)
    };

    let wl_display_ptr = conn.backend().display_ptr().cast();
    let wl_surface_ptr = shell_surface.wl_surface().id().as_ptr().cast();
    let mut renderer =
        unsafe { Renderer::new_wayland(wl_display_ptr, wl_surface_ptr, logical_w, logical_h)? };

    if let Some(ref shader_path) = config.window.shader {
        apply_shader_file(&mut renderer, shader_path, lua_host.config_dir());
    }

    let term = Rc::new(RefCell::new(
        Term::new(
            config.window.cols,
            config.window.rows,
            metrics.width,
            metrics.height,
            &config.colors,
            config.cursor.style,
            config.kitty_graphics_limit,
        )
        .map_err(|e| format!("failed to initialize libghostty-vt: {e:?}"))?,
    ));
    {
        let mut t = term.borrow_mut();
        t.set_image_sources(config.security.kitty_file, config.security.kitty_shm)
            .map_err(|e| format!("failed to configure Kitty image sources: {e:?}"))?;
        t.set_default_cursor(config.cursor.style, config.cursor.blink);
        t.set_scrollback(config.scrollback)
            .map_err(|e| format!("failed to set scrollback limit: {e:?}"))?;
    }

    let ipc_server = if config.ipc.enabled {
        match IpcServer::bind_default() {
            Ok(srv) => {
                lua_host.set_socket_path(srv.path());
                Some(srv)
            }
            Err(err) => {
                eprintln!("forn: failed to bind IPC socket (continuing without IPC): {err}");
                None
            }
        }
    } else {
        None
    };

    let term_for_lua = Rc::clone(&term);
    lua_host.set_screen_reader(Box::new(move |fmt, max_bytes| {
        term_for_lua
            .borrow()
            .screen_text(fmt, max_bytes)
            .map_err(|e| format!("screen_text failed: {e:?}"))
    }));

    let pty = Pty::spawn(
        &config.shell,
        config.window.cols,
        config.window.rows,
        metrics.width as u16,
        metrics.height as u16,
        ipc_server.as_ref().map(IpcServer::path),
    )
    .map_err(|e| format!("failed to spawn shell PTY: {e}"))?;

    let mut event_loop: EventLoop<AppState> =
        EventLoop::try_new().map_err(|e| format!("failed to create calloop: {e}"))?;
    let loop_handle = event_loop.handle();

    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .map_err(|e| format!("failed to insert WaylandSource: {e}"))?;

    let pty_fd = pty
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| format!("failed to clone PTY fd: {e}"))?;
    let pty_source = Generic::new(pty_fd, Interest::READ, Mode::Level);
    loop_handle
        .insert_source(pty_source, |_, _, state: &mut AppState| {
            state.on_pty_readable();
            Ok(PostAction::Continue)
        })
        .map_err(|e| format!("failed to register PTY source: {e}"))?;

    if let Some(ref srv) = ipc_server
        && let Ok(ipc_fd) = srv.as_fd().try_clone_to_owned()
    {
        let ipc_source = Generic::new(ipc_fd, Interest::READ, Mode::Level);
        loop_handle
            .insert_source(ipc_source, |_, _, state: &mut AppState| {
                state.ipc_ready = true;
                Ok(PostAction::Continue)
            })
            .map_err(|e| format!("failed to monitor IPC listener: {e}"))?;
    }

    if let Ok(signals) = Signals::new(&[Signal::SIGUSR1, Signal::SIGCHLD]) {
        let _ =
            loop_handle.insert_source(signals, |ev, _, state: &mut AppState| match ev.signal() {
                Signal::SIGUSR1 => state.reload_config(),
                Signal::SIGCHLD if state.pty.try_wait().is_some() => {
                    state.should_exit = true;
                }
                _ => {}
            });
    }

    // Native XDG Desktop Portal dark/light watcher -> fires `forn.on.color_scheme`.
    let portal_rx = portal::spawn_color_scheme_watcher();
    let _ = loop_handle.insert_source(portal_rx, |ev, _, state: &mut AppState| {
        if let ChannelEvent::Msg(scheme) = ev {
            state.lua_host.fire_color_scheme(scheme.as_str());
            state.process_live_commands();
        }
    });

    // Non-blocking clipboard / DnD pipe reader channel so reading offers never blocks
    // Wayland dispatch (prevents deadlocks on self-paste and external drag sources like `fex`).
    let (pipe_tx, pipe_rx) = channel::channel::<PipeResult>();
    let _ = loop_handle.insert_source(pipe_rx, |ev, _, state: &mut AppState| {
        if let ChannelEvent::Msg(res) = ev {
            state.on_pipe_result(res);
        }
    });

    term.borrow_mut().mark_dirty();
    let start_time = Instant::now();

    let mut state = AppState {
        cli,
        conn,
        registry_state,
        compositor_state,
        shm,
        output_state,
        seat_state,
        data_device_manager,
        data_device,
        copy_source: None,
        pending_drop: None,
        pipe_tx,
        clipboard_text: String::new(),
        shell_surface,
        viewport,
        _fractional_scale,
        qh,
        loop_handle: loop_handle.clone(),
        keyboard: None,
        pointer: None,
        pointer_inside: false,
        current_cursor: None,
        modifiers: KeyMods::default(),
        keymap: None,
        keyboard_layout: 0,
        last_serial: 0,
        focused: true,
        configured: false,
        frame_pending: false,
        should_exit: false,
        logical_w,
        logical_h,
        scale_factor,
        pointer_x: 0.0,
        pointer_y: 0.0,
        left_pressed: false,
        middle_pressed: false,
        right_pressed: false,
        pointer_drag: PointerDrag::None,
        scroll_accum_x: ScrollAccumulator::default(),
        scroll_accum_y: ScrollAccumulator::default(),
        last_drag_scroll: None,
        last_click_time: None,
        click_count: 0,
        start_time,
        last_bell_time: None,
        bell_timeline: None,
        cursor_blink_start: start_time,
        cursor_blinked_off: false,
        next_image_frame_ms: None,
        sync_output_since: None,
        progress: None,
        confirmation: None,
        hint_mode: HintMode::default(),
        drop_picker: DropPicker::default(),
        drop_picker_timeline: None,
        help_overlay: HelpOverlay::default(),
        help_overlay_timeline: None,
        search_input: String::new(),
        toast: None,
        frame_data: FrameData::default(),
        config,
        lua_host,
        atlas,
        term,
        pty,
        ipc_ready: false,
        ipc_watches: Vec::new(),
        ipc_server,
        renderer,
    };

    while !state.should_exit {
        let timeout = state.next_dispatch_timeout();
        event_loop
            .dispatch(timeout, &mut state)
            .map_err(|e| format!("event loop error: {e}"))?;

        if state.ipc_ready || state.ipc_timeout() == Some(Duration::ZERO) {
            state
                .poll_ipc()
                .map_err(|e| format!("IPC registration failed: {e}"))?;
        }
        state.flush_pty_writes();
        state.process_live_commands();
        state.tick_drag_scroll();
        state.tick_timelines();
        state.tick_cursor_blink();
        state.tick_image_animations();
        state.maybe_render();
    }

    Ok(())
}

fn apply_shader_file(renderer: &mut Renderer, path: &Path, config_dir: &Path) {
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        config_dir.join(path)
    };
    match fs::read_to_string(&resolved) {
        Ok(src) => {
            if let Err(err) = renderer.set_post_shader(Some(&src)) {
                eprintln!("forn: shader '{}' error: {err}", resolved.display());
            }
        }
        Err(err) => {
            eprintln!(
                "forn: failed to read shader '{}': {err}",
                resolved.display()
            );
        }
    }
}

struct AppState {
    cli: crate::CliArgs,
    conn: Connection,
    registry_state: RegistryState,
    compositor_state: CompositorState,
    shm: Shm,
    output_state: OutputState,
    seat_state: SeatState,
    data_device_manager: Option<DataDeviceManagerState>,
    data_device: Option<smithay_client_toolkit::data_device_manager::data_device::DataDevice>,
    copy_source: Option<CopyPasteSource>,
    pending_drop: Option<DragOffer>,
    pipe_tx: ChannelSender<PipeResult>,
    clipboard_text: String,
    shell_surface: ShellSurface,
    viewport: Option<wp_viewport::WpViewport>,
    _fractional_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    qh: QueueHandle<Self>,
    loop_handle: calloop::LoopHandle<'static, Self>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    pointer_inside: bool,
    current_cursor: Option<CursorIcon>,
    modifiers: KeyMods,
    keymap: Option<xkb::Keymap>,
    keyboard_layout: u32,
    last_serial: u32,
    focused: bool,
    configured: bool,
    frame_pending: bool,
    should_exit: bool,
    logical_w: u32,
    logical_h: u32,
    scale_factor: f64,
    pointer_x: f64,
    pointer_y: f64,
    left_pressed: bool,
    middle_pressed: bool,
    right_pressed: bool,
    pointer_drag: PointerDrag,
    scroll_accum_x: ScrollAccumulator,
    scroll_accum_y: ScrollAccumulator,
    last_drag_scroll: Option<Instant>,
    last_click_time: Option<Instant>,
    click_count: u8,
    start_time: Instant,
    last_bell_time: Option<Instant>,
    bell_timeline: Option<Timeline>,
    /// Start of the current cursor blink cycle; restarted by key presses and cursor movement.
    cursor_blink_start: Instant,
    cursor_blinked_off: bool,
    /// When the next Kitty image animation frame is due, in ms since `start_time`.
    next_image_frame_ms: Option<u64>,
    sync_output_since: Option<Instant>,
    progress: Option<ProgressInfo>,
    confirmation: Option<Confirmation>,
    hint_mode: HintMode,
    drop_picker: DropPicker,
    drop_picker_timeline: Option<Timeline>,
    help_overlay: HelpOverlay,
    help_overlay_timeline: Option<Timeline>,
    search_input: String,
    toast: Option<ToastState>,
    frame_data: FrameData,
    config: Config,
    lua_host: LuaHost,
    atlas: FontAtlas,
    term: Rc<RefCell<Term>>,
    pty: Pty,
    ipc_ready: bool,
    ipc_watches: Vec<(RawFd, bool, calloop::RegistrationToken)>,
    ipc_server: Option<IpcServer>,
    renderer: Renderer,
}

impl AppState {
    fn show_toast(&mut self, msg: impl Into<String>) {
        let now = Instant::now();
        self.toast = Some(ToastState::new(
            msg.into(),
            now,
            self.config.animations.overlay_ms,
            self.config.animations.enabled,
        ));
        self.term.borrow_mut().mark_dirty();
    }

    fn start_drop_picker_timeline(&mut self, dir: Dir) {
        let overlay_ms = if self.config.animations.enabled {
            self.config.animations.overlay_ms
        } else {
            0
        };
        if overlay_ms == 0 {
            self.drop_picker_timeline = None;
            if dir == Dir::Out {
                self.drop_picker.clear_paths();
            }
            return;
        }
        let now = Instant::now();
        self.drop_picker_timeline = Some(Timeline::begin(
            dir,
            overlay_ms,
            self.drop_picker_timeline,
            now,
        ));
    }

    fn drop_picker_progress(&self, now: Instant) -> f32 {
        if let Some(tl) = self.drop_picker_timeline {
            let vis = 1.0 - f64::from(tl.t_out(now));
            match tl.dir {
                Dir::In => Easing::EaseOutCubic.eval(vis) as f32,
                Dir::Out => (1.0 - Easing::EaseOutQuad.eval(1.0 - vis)) as f32,
            }
        } else if self.drop_picker.active {
            1.0
        } else {
            0.0
        }
    }

    fn start_help_timeline(&mut self, dir: Dir) {
        let overlay_ms = if self.config.animations.enabled {
            self.config.animations.overlay_ms
        } else {
            0
        };
        if overlay_ms == 0 {
            self.help_overlay_timeline = None;
            if dir == Dir::Out {
                self.help_overlay.clear_entries();
            }
            return;
        }
        let now = Instant::now();
        self.help_overlay_timeline = Some(Timeline::begin(
            dir,
            overlay_ms,
            self.help_overlay_timeline,
            now,
        ));
    }

    fn help_overlay_progress(&self, now: Instant) -> f32 {
        if let Some(tl) = self.help_overlay_timeline {
            let vis = 1.0 - f64::from(tl.t_out(now));
            match tl.dir {
                Dir::In => Easing::EaseOutCubic.eval(vis) as f32,
                Dir::Out => (1.0 - Easing::EaseOutQuad.eval(1.0 - vis)) as f32,
            }
        } else if self.help_overlay.active {
            1.0
        } else {
            0.0
        }
    }

    fn help_max_visible(&self) -> usize {
        let (phys_w, phys_h) = self.physical_size();
        let m = self.atlas.metrics();
        help_overlay_max_visible(phys_w, phys_h, m.width, m.height)
    }

    fn close_help(&mut self) {
        self.help_overlay.close();
        self.start_help_timeline(Dir::Out);
        self.term.borrow_mut().mark_dirty();
        self.update_cursor(false);
    }

    fn toggle_help(&mut self) {
        if self.help_overlay.active {
            self.close_help();
            return;
        }
        self.hint_mode.cancel();
        self.term.borrow_mut().search_close();
        if self.drop_picker.active {
            self.drop_picker.cancel();
            self.start_drop_picker_timeline(Dir::Out);
        }
        self.help_overlay.open(&self.config.keys);
        self.start_help_timeline(Dir::In);
        self.term.borrow_mut().mark_dirty();
        self.update_cursor(false);
    }

    fn bell_intensity(&self, now: Instant) -> f32 {
        if !self.config.animations.enabled {
            return 0.0;
        }
        let Some(tl) = self.bell_timeline else {
            return 0.0;
        };
        if tl.is_finished(now) {
            return 0.0;
        }
        (1.0 - Easing::EaseOutCubic.eval(f64::from(tl.t_out(now)))) as f32
    }

    /// Retire completed `kine` timelines and trigger one final crisp settled frame.
    fn tick_timelines(&mut self) {
        let now = Instant::now();
        let mut dirty = false;

        if let Some(ref mut toast) = self.toast {
            if toast.is_expired(now) {
                self.toast = None;
                dirty = true;
            } else if !toast.fade_in_settled && toast.fade_in.is_finished(now) {
                toast.fade_in_settled = true;
                dirty = true;
            }
        }
        if let Some(tl) = self.bell_timeline
            && tl.is_finished(now)
        {
            self.bell_timeline = None;
            dirty = true;
        }
        if let Some(tl) = self.drop_picker_timeline
            && tl.is_finished(now)
        {
            let dir = tl.dir;
            self.drop_picker_timeline = None;
            if dir == Dir::Out {
                self.drop_picker.clear_paths();
            }
            dirty = true;
        }
        if let Some(tl) = self.help_overlay_timeline
            && tl.is_finished(now)
        {
            let dir = tl.dir;
            self.help_overlay_timeline = None;
            if dir == Dir::Out {
                self.help_overlay.clear_entries();
            }
            dirty = true;
        }

        if dirty {
            self.term.borrow_mut().mark_dirty();
        }
    }

    /// `(hidden, time until the next change)` for the cursor blink at `now`.
    fn cursor_blink_phase(&self, now: Instant) -> (bool, Option<Duration>) {
        let blinking = self.focused && self.frame_data.cursor.is_some_and(|c| c.blinking);
        if !blinking {
            return (false, None);
        }
        blink_phase(now.saturating_duration_since(self.cursor_blink_start))
    }

    fn restart_cursor_blink(&mut self) {
        self.cursor_blink_start = Instant::now();
    }

    fn tick_cursor_blink(&mut self) {
        let (off, _) = self.cursor_blink_phase(Instant::now());
        if off != self.cursor_blinked_off {
            self.cursor_blinked_off = off;
            self.term.borrow_mut().mark_dirty();
        }
    }

    fn tick_image_animations(&mut self) {
        let now_ms = self.start_time.elapsed().as_millis() as u64;
        self.next_image_frame_ms = self.term.borrow_mut().tick_image_animations(now_ms);
    }

    fn needs_animation_tick(&self, now: Instant) -> bool {
        if matches!(
            self.progress,
            Some(ProgressInfo {
                kind: ProgressKind::Indeterminate,
                ..
            })
        ) {
            return true;
        }
        let now_secs = now.saturating_duration_since(self.start_time).as_secs_f32();
        if self.renderer.has_active_animations(now, now_secs) {
            return true;
        }
        if self.bell_timeline.is_some()
            || self.drop_picker_timeline.is_some()
            || self.help_overlay_timeline.is_some()
        {
            return true;
        }
        if self.toast.as_ref().is_some_and(|t| t.is_animating(now)) {
            return true;
        }
        if self.renderer.has_post_shader()
            && let Some(t) = self.last_bell_time
            && now.saturating_duration_since(t) < Duration::from_millis(250)
        {
            return true;
        }
        false
    }

    /// While drag-selecting past the top or bottom edge of the terminal grid, return
    /// `(scroll_lines_delta, repeat_interval)` to smoothly auto-scroll into scrollback history.
    fn drag_scroll_step(&self) -> Option<(isize, Duration)> {
        if self.pointer_drag != PointerDrag::Selecting {
            return None;
        }
        let t = self.term.borrow();
        if !t.has_selection_anchor() {
            return None;
        }
        let (_, phys_h) = self.physical_size();
        let (_, pad_y) = self.scaled_padding();
        let cell_h = self.atlas.metrics().height.max(1) as f32;
        let py = (self.pointer_y * self.scale_factor) as f32;

        let top_trigger = (pad_y as f32).max(3.0);
        let grid_bottom = pad_y as f32 + (t.rows() as f32) * cell_h;
        let bottom_trigger = grid_bottom.min((phys_h as f32 - 3.0).max(top_trigger + 1.0));

        let speed_for = |overshoot: f32| -> (isize, Duration) {
            if overshoot < cell_h {
                (1, Duration::from_millis(55))
            } else if overshoot < cell_h * 3.0 {
                (2, Duration::from_millis(45))
            } else if overshoot < cell_h * 6.0 {
                (4, Duration::from_millis(35))
            } else {
                (6, Duration::from_millis(28))
            }
        };

        if py < top_trigger && t.can_scroll_up() {
            let (lines, interval) = speed_for((top_trigger - py).max(0.0));
            Some((-lines, interval))
        } else if py >= bottom_trigger && t.can_scroll_down() {
            let (lines, interval) = speed_for((py - bottom_trigger).max(0.0));
            Some((lines, interval))
        } else {
            None
        }
    }

    fn tick_drag_scroll(&mut self) {
        let Some((delta, interval)) = self.drag_scroll_step() else {
            self.last_drag_scroll = None;
            return;
        };
        let now = Instant::now();
        if let Some(last) = self.last_drag_scroll
            && now.saturating_duration_since(last) < interval
        {
            return;
        }
        self.last_drag_scroll = Some(now);
        let (col, row) = self.pixel_to_cell(self.pointer_x, self.pointer_y);
        let mut t = self.term.borrow_mut();
        t.scroll_delta(delta);
        t.update_selection(col, row);
    }

    /// Compute the optimal `calloop` sleep timeout: blocks indefinitely (`None`, 0% idle CPU)
    /// when nothing is animating or pending, waking immediately on Wayland/PTY/IPC/signal events.
    fn next_dispatch_timeout(&self) -> Option<Duration> {
        if self.pty.has_pending_write() || self.sync_output_since.is_some() {
            return Some(Duration::from_millis(8));
        }
        let now = Instant::now();
        let mut timeout: Option<Duration> = None;
        if let Some((_, interval)) = self.drag_scroll_step() {
            let rem = self
                .last_drag_scroll
                .map(|last| interval.saturating_sub(now.saturating_duration_since(last)))
                .unwrap_or(Duration::from_millis(1))
                .max(Duration::from_millis(1));
            timeout = Some(rem);
        }
        if self.needs_animation_tick(now) {
            let frame = Duration::from_millis(16);
            timeout = Some(timeout.map_or(frame, |t| t.min(frame)));
        }
        if timeout.is_none()
            && let Some(ref toast) = self.toast
        {
            let wake_at = if toast.fade_ms > 0 && now < toast.fade_out.start {
                toast.fade_out.start
            } else {
                toast.shown_at + TOAST_DURATION
            };
            let rem = wake_at.saturating_duration_since(now);
            timeout = Some(rem.max(Duration::from_millis(1)));
        }
        let image_frame = self.next_image_frame_ms.map(|due_ms| {
            let now_ms = now.saturating_duration_since(self.start_time).as_millis() as u64;
            Duration::from_millis(due_ms.saturating_sub(now_ms).max(1))
        });
        let (_, blink) = self.cursor_blink_phase(now);
        [timeout, image_frame, blink, self.ipc_timeout()]
            .into_iter()
            .flatten()
            .min()
    }

    fn physical_size(&self) -> (u32, u32) {
        let w = ((self.logical_w as f64) * self.scale_factor)
            .round()
            .max(1.0) as u32;
        let h = ((self.logical_h as f64) * self.scale_factor)
            .round()
            .max(1.0) as u32;
        (w, h)
    }

    fn scaled_padding(&self) -> (u32, u32) {
        let px = ((self.config.window.padding_x as f64) * self.scale_factor).round() as u32;
        let py = ((self.config.window.padding_y as f64) * self.scale_factor).round() as u32;
        (px, py)
    }

    fn ipc_timeout(&self) -> Option<Duration> {
        self.ipc_server.as_ref().and_then(IpcServer::timeout)
    }

    fn poll_ipc(&mut self) -> std::io::Result<()> {
        self.ipc_ready = false;
        let Some(srv) = &mut self.ipc_server else {
            return Ok(());
        };
        srv.poll_clients(|verb, args| self.lua_host.dispatch_live_call(verb, args));

        // Change watches outside dispatch. Blocked writers wake only on writable
        // readiness. Sockets with empty queues sleep until input or idle expiry.
        self.ipc_watches.retain(|&(raw, writing, token)| {
            let keep = srv
                .interests()
                .any(|(fd, w)| (fd.as_raw_fd(), w) == (raw, writing));
            if !keep {
                self.loop_handle.remove(token);
            }
            keep
        });
        for (fd, writing) in srv.interests() {
            let raw = fd.as_raw_fd();
            if self.ipc_watches.iter().any(|w| w.0 == raw) {
                continue;
            }
            let interest = if writing {
                Interest::WRITE
            } else {
                Interest::READ
            };
            let source = Generic::new(fd.try_clone_to_owned()?, interest, Mode::Level);
            let token = self
                .loop_handle
                .insert_source(source, |_, _, state| {
                    state.ipc_ready = true;
                    Ok(PostAction::Continue)
                })
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            self.ipc_watches.push((raw, writing, token));
        }
        Ok(())
    }

    fn on_pty_readable(&mut self) {
        let mut buf = [0u8; 32 * 1024];
        let mut total_read = 0usize;
        while total_read < PTY_READ_BUDGET_BYTES {
            match self.pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.term.borrow_mut().write_vt(&buf[..n]);
                    total_read += n;
                }
                Err(_) => {
                    self.should_exit = true;
                    break;
                }
            }
        }
        self.drain_term_effects();
        self.update_cursor(false);
    }

    fn flush_pty_writes(&mut self) {
        if self.pty.has_pending_write()
            && let Err(err) = self.pty.flush()
        {
            self.show_toast(format!("PTY write failed: {err}"));
        }
    }

    fn send_to_pty(&mut self, bytes: &[u8]) {
        if let Err(err) = self.pty.write(bytes) {
            self.show_toast(format!("PTY write failed: {err}"));
        }
    }

    fn drain_term_effects(&mut self) {
        let effects = self.term.borrow_mut().drain_effects();
        for eff in effects {
            match eff {
                TermEffect::PtyWrite(data) => self.send_to_pty(&data),
                TermEffect::TitleChanged(title) => {
                    self.shell_surface.set_title(&title);
                    self.lua_host
                        .update_live_snapshot(|s| s.title = title.clone());
                    self.lua_host.fire_title(&title);
                }
                TermEffect::PwdChanged(pwd) => {
                    self.lua_host.update_live_snapshot(|s| s.cwd = pwd);
                }
                TermEffect::Bell => {
                    let now = Instant::now();
                    self.last_bell_time = Some(now);
                    self.lua_host.fire_bell();
                    if self.config.animations.enabled && self.config.animations.bell_ms > 0 {
                        self.bell_timeline = Some(Timeline::start(
                            Dir::Out,
                            self.config.animations.bell_ms,
                            now,
                        ));
                        self.term.borrow_mut().mark_dirty();
                    }
                    if !self.focused {
                        self.show_toast("Bell");
                    } else if self.renderer.has_post_shader() {
                        self.term.borrow_mut().mark_dirty();
                    }
                }
                TermEffect::ClipboardWrite(text) => {
                    use crate::config::ClipboardPolicy;
                    match self.config.security.osc52_write {
                        ClipboardPolicy::Allow => self.set_clipboard(text),
                        ClipboardPolicy::Ask => self.ask(Confirmation::Clipboard(text)),
                        ClipboardPolicy::Deny => {}
                    }
                }
                TermEffect::Progress(info) => {
                    self.progress = if info.kind == ProgressKind::Remove {
                        None
                    } else {
                        Some(info)
                    };
                    self.term.borrow_mut().mark_dirty();
                }
                TermEffect::Notification { title, body } => {
                    let handled = self.lua_host.fire_notify(&title, &body, self.focused);
                    if !handled && !self.focused {
                        portal::send_desktop_notification(&title, &body);
                    }
                }
            }
        }
    }

    fn process_live_commands(&mut self) {
        for cmd in self.lua_host.drain_live_commands() {
            match cmd {
                LiveCommand::SetColors(colors) => {
                    self.config.colors = colors.clone();
                    let _ = self.term.borrow_mut().apply_colors(&colors);
                    self.lua_host.update_live_snapshot(|s| s.colors = colors);
                }
                LiveCommand::SetOpacity(opacity) => {
                    self.config.window.opacity = opacity;
                    self.lua_host.update_live_snapshot(|s| s.opacity = opacity);
                    self.term.borrow_mut().mark_dirty();
                }
                LiveCommand::SetFontSize(size) => {
                    self.config.font.size = size;
                    self.reconfigure_font_and_grid();
                    self.show_toast(format!("{:.1}pt", size));
                }
                LiveCommand::SendText(text) => {
                    self.send_to_pty(text.as_bytes());
                }
                LiveCommand::ReloadConfig => {
                    self.reload_config();
                }
                LiveCommand::Quit => self.request_quit(),
            }
        }
    }

    fn reload_config(&mut self) {
        match self.lua_host.reload() {
            Ok((new_host, mut new_cfg)) => {
                self.cli.apply(&mut new_cfg);
                let term_for_lua = Rc::clone(&self.term);
                new_host.set_screen_reader(Box::new(move |fmt, max_bytes| {
                    term_for_lua
                        .borrow()
                        .screen_text(fmt, max_bytes)
                        .map_err(|e| format!("screen_text failed: {e:?}"))
                }));
                let cfg_dir = new_host.config_dir().to_path_buf();
                if let Some(ref shader_path) = new_cfg.window.shader {
                    apply_shader_file(&mut self.renderer, shader_path, &cfg_dir);
                } else {
                    let _ = self.renderer.set_post_shader(None);
                }
                if let Err(e) = self
                    .term
                    .borrow_mut()
                    .set_image_sources(new_cfg.security.kitty_file, new_cfg.security.kitty_shm)
                {
                    eprintln!("forn: failed to update Kitty image permissions: {e:?}");
                    return;
                }
                self.confirmation = None;
                self.lua_host = new_host;
                self.config = new_cfg;
                let mut t = self.term.borrow_mut();
                let _ = t.apply_colors(&self.config.colors);
                t.set_default_cursor(self.config.cursor.style, self.config.cursor.blink);
                let _ = t.set_scrollback(self.config.scrollback);
                drop(t);
                self.reconfigure_font_and_grid();
                self.lua_host.fire_reload();
                self.show_toast("Reloaded config");
            }
            Err(err) => {
                eprintln!("forn: reload failed (keeping previous config):\n{err}");
                self.show_toast("Reload failed (see stderr)");
            }
        }
    }

    fn reconfigure_font_and_grid(&mut self) {
        self.atlas.reconfigure(&self.config.font, self.scale_factor);
        self.lua_host
            .update_live_snapshot(|s| s.font_size = self.config.font.size);
        self.update_grid_size();
    }

    fn update_grid_size(&mut self) {
        let (phys_w, phys_h) = self.physical_size();
        let (pad_x, pad_y) = self.scaled_padding();
        let metrics = self.atlas.metrics();

        if let Some(ref vp) = self.viewport {
            vp.set_destination(self.logical_w as i32, self.logical_h as i32);
        } else {
            let int_scale = self.scale_factor.round().max(1.0) as i32;
            self.shell_surface.wl_surface().set_buffer_scale(int_scale);
        }

        let (phys_w, phys_h) = self.renderer.resize(phys_w, phys_h);
        self.renderer.reset_cursor_spring();

        let usable_w = phys_w.saturating_sub(pad_x * 2);
        let usable_h = phys_h.saturating_sub(pad_y * 2);
        let cols = (usable_w / metrics.width.max(1)).max(2) as u16;
        let rows = (usable_h / metrics.height.max(1)).max(1) as u16;

        let changed = {
            let mut t = self.term.borrow_mut();
            let c = cols != t.cols() || rows != t.rows();
            let _ = t.resize(cols, rows, metrics.width, metrics.height);
            t.mark_dirty();
            c
        };
        if let Err(err) = self
            .pty
            .resize(cols, rows, metrics.width as u16, metrics.height as u16)
        {
            eprintln!("forn: PTY resize failed: {err}");
        }

        if changed {
            self.lua_host.update_live_snapshot(|s| {
                s.cols = cols;
                s.rows = rows;
            });
            self.lua_host.fire_resize(cols, rows, phys_w, phys_h);
        }
    }

    fn build_hud_pills(&self, now: Instant) -> Vec<(String, f32)> {
        if let Some(question) = &self.confirmation {
            let prompt = match question {
                Confirmation::Paste(text) => {
                    format!("Paste {} bytes with control characters?", text.len())
                }
                Confirmation::Clipboard(text) => {
                    format!("OSC 52: replace clipboard ({} bytes)?", text.len())
                }
                Confirmation::Close => "Close running job?".into(),
            };
            return vec![
                (prompt, 1.0),
                ("Ctrl+Shift+Y: yes   Esc: cancel".into(), 1.0),
            ];
        }
        let mut pills = Vec::new();
        if let Some(summary) = self.term.borrow().search_summary() {
            let counter = if summary.total_matches == 0 {
                "0/0".to_string()
            } else {
                let cur = summary.selected_index.map(|i| i + 1).unwrap_or(0);
                format!("{cur}/{}", summary.total_matches)
            };
            pills.push((format!("Find: {}  [{counter}]", summary.query), 1.0));
        }
        if self.hint_mode.active {
            pills.push((
                format!(
                    "Hints ({}) — type label or Esc",
                    self.hint_mode.visible_hints().len()
                ),
                1.0,
            ));
        }
        let scrolled = self.term.borrow().scroll_offset_lines();
        if scrolled > 0 {
            pills.push((format!("[-{scrolled} lines]"), 1.0));
        }
        if let Some(ref toast) = self.toast {
            let alpha = toast.alpha(now);
            if alpha > 0.005 {
                pills.push((toast.msg.clone(), alpha));
            }
        }
        pills
    }

    fn maybe_render(&mut self) {
        if !self.configured || self.frame_pending {
            return;
        }

        // Honor DEC mode 2026 (Synchronized Output) used by TUIs like `hexe` so we
        // don't render torn partial frames or waste GPU/CPU work mid-redraw.
        if self.term.borrow().is_sync_output_active() {
            let since = *self.sync_output_since.get_or_insert_with(Instant::now);
            if since.elapsed() < SYNC_OUTPUT_MAX_WAIT {
                return;
            }
        } else {
            self.sync_output_since = None;
        }

        let now = Instant::now();
        let animate = self.needs_animation_tick(now);
        let old_cursor = self.frame_data.cursor.map(|c| (c.col, c.row));
        let dirty = match self
            .term
            .borrow_mut()
            .extract_frame_into(self.focused, &mut self.frame_data)
        {
            Ok(d) => d,
            Err(_) => return,
        };
        if !dirty {
            if !animate {
                return;
            }
            // Reuse cached cells. Pixel payloads are one-shot texture updates.
            self.frame_data.new_image_pixels.clear();
        }
        if self.frame_data.cursor.map(|c| (c.col, c.row)) != old_cursor {
            self.restart_cursor_blink();
        }
        self.cursor_blinked_off = self.cursor_blink_phase(now).0;

        let hud_pills = self.build_hud_pills(now);
        let visible_hints = self.hint_mode.visible_hints();
        let time_secs = now.saturating_duration_since(self.start_time).as_secs_f32();
        let bell_age_secs = self
            .last_bell_time
            .map(|t| now.saturating_duration_since(t).as_secs_f32())
            .unwrap_or(100.0);
        let drop_picker_progress = self.drop_picker_progress(now);
        let help_overlay_progress = self.help_overlay_progress(now);
        let bell_intensity = self.bell_intensity(now);

        let (pad_x, pad_y) = self.scaled_padding();
        let overlays = FrameOverlays {
            now,
            animations: &self.config.animations,
            pad_x: pad_x as f32,
            pad_y: pad_y as f32,
            opacity: self.config.window.opacity,
            progress: self.progress,
            hints: &visible_hints,
            hint_typed_len: self.hint_mode.typed.len(),
            hud_pills: &hud_pills,
            drop_picker: (self.confirmation.is_none()
                && (self.drop_picker.active || drop_picker_progress > 0.005))
                .then_some(&self.drop_picker),
            drop_picker_progress,
            help_overlay: (self.confirmation.is_none()
                && (self.help_overlay.active || help_overlay_progress > 0.005))
                .then_some(&self.help_overlay),
            help_overlay_progress,
            bell_intensity,
            time_secs,
            bell_age_secs,
            cursor_blinked_off: self.cursor_blinked_off,
        };

        // Queue `wl_surface.frame` right before `queue.present()` so Vulkan WSI's
        // `vkQueuePresentKHR` commits both the new buffer and the frame callback
        // atomically (avoiding a redundant empty `wl_surface.commit()` after present).
        let surf = self.shell_surface.wl_surface();
        let qh = &self.qh;
        match self.renderer.draw(
            &self.frame_data,
            &mut self.atlas,
            &self.config.colors,
            &overlays,
            || {
                surf.frame(qh, FrameCallbackData(surf.clone()));
            },
        ) {
            Ok(true) => {
                self.frame_pending = true;
            }
            Ok(false) => {}
            Err(err) => {
                eprintln!("forn: render error: {err}");
            }
        }
    }

    fn update_cursor(&mut self, force: bool) {
        if !self.pointer_inside {
            return;
        }
        let Some(ref ptr) = self.pointer else {
            return;
        };
        let desired = if self.drop_picker.active {
            let (phys_w, phys_h) = self.physical_size();
            let m = self.atlas.metrics();
            let px = (self.pointer_x * self.scale_factor) as f32;
            let py = (self.pointer_y * self.scale_factor) as f32;
            match drop_picker_hit_test(
                phys_w,
                phys_h,
                m.width,
                m.height,
                self.drop_picker.actions().len(),
                px,
                py,
            ) {
                DropPickerHit::Row(_) => CursorIcon::Pointer,
                _ => CursorIcon::Default,
            }
        } else if self.help_overlay.active {
            let (phys_w, phys_h) = self.physical_size();
            let m = self.atlas.metrics();
            let px = (self.pointer_x * self.scale_factor) as f32;
            let py = (self.pointer_y * self.scale_factor) as f32;
            match help_overlay_hit_test(
                phys_w,
                phys_h,
                m.width,
                m.height,
                &self.help_overlay,
                px,
                py,
            ) {
                DropPickerHit::Row(idx)
                    if self
                        .help_overlay
                        .entries
                        .get(idx)
                        .is_some_and(|e| e.action.is_some()) =>
                {
                    CursorIcon::Pointer
                }
                _ => CursorIcon::Default,
            }
        } else if self.modifiers.ctrl {
            let (col, row) = self.pixel_to_cell(self.pointer_x, self.pointer_y);
            if self.term.borrow().hyperlink_at(col, row).is_some() {
                CursorIcon::Pointer
            } else if self.term.borrow().mouse_tracking_enabled() && !self.modifiers.shift {
                CursorIcon::Default
            } else {
                CursorIcon::Text
            }
        } else if self.term.borrow().mouse_tracking_enabled() && !self.modifiers.shift {
            CursorIcon::Default
        } else {
            CursorIcon::Text
        };
        if (force || self.current_cursor != Some(desired))
            && ptr.set_cursor(&self.conn, desired).is_ok()
        {
            self.current_cursor = Some(desired);
        }
    }

    fn ask(&mut self, question: Confirmation) {
        if self.confirmation.is_none() {
            self.confirmation = Some(question);
            self.term.borrow_mut().mark_dirty();
        }
    }

    fn request_quit(&mut self) {
        if self.config.security.confirm_close
            && (self.pty.has_foreground_job() || !self.cli.command.is_empty())
        {
            self.ask(Confirmation::Close);
        } else {
            self.should_exit = true;
        }
    }

    fn paste_text(&mut self, text: String) {
        if self.confirmation.is_some() {
            return;
        }
        if self.config.security.confirm_paste && needs_paste_confirmation(&text) {
            self.ask(Confirmation::Paste(text));
        } else {
            let encoded = self.term.borrow().encode_paste(&text);
            self.send_to_pty(&encoded);
        }
    }

    fn set_clipboard(&mut self, text: String) {
        self.clipboard_text = text;
        if let (Some(ddm), Some(dd)) = (&self.data_device_manager, &self.data_device) {
            let source = ddm.create_copy_paste_source(
                &self.qh,
                ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"],
            );
            source.set_selection(dd, self.last_serial);
            self.copy_source = Some(source);
        }
    }

    fn paste_from_clipboard(&mut self) {
        let Some(dd) = &self.data_device else { return };
        let Some(offer) = dd.data().selection_offer() else {
            return;
        };
        let mime = offer.with_mime_types(|mimes| {
            ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"]
                .iter()
                .find(|m| mimes.iter().any(|avail| avail == *m))
                .map(|s| s.to_string())
        });
        let Some(mime) = mime else { return };
        if let Ok(pipe) = offer.receive(mime) {
            // Flush wl_data_offer.receive to the compositor before reading on a helper thread
            // so the clipboard owner receives `send` and self-paste never deadlocks.
            let _ = self.conn.flush();
            let tx = self.pipe_tx.clone();
            let _ = std::thread::Builder::new()
                .name("forn-paste".into())
                .spawn(move || match read_offer(pipe) {
                    Ok(text) => {
                        let _ = tx.send(PipeResult::Clipboard(text));
                    }
                    Err(err) => eprintln!("forn: clipboard read failed: {err}"),
                });
        }
    }

    fn on_pipe_result(&mut self, res: PipeResult) {
        match res {
            PipeResult::Clipboard(text) => {
                if !text.is_empty() {
                    self.paste_text(text);
                }
            }
            PipeResult::Drop { mime, data } => {
                if let Some(offer) = self.pending_drop.take() {
                    offer.finish();
                    let _ = self.conn.flush();
                }
                if data.is_empty() || self.confirmation.is_some() {
                    return;
                }
                if mime == "text/uri-list" {
                    let paths = hints::parse_uri_list(&data);
                    if paths.is_empty() {
                        return;
                    }
                    let alt_screen = self.term.borrow().is_alt_screen();
                    match self.lua_host.fire_drop(&paths, alt_screen, self.modifiers) {
                        KeyHookResult::Consumed => {}
                        KeyHookResult::SendText(text) => self.send_to_pty(text.as_bytes()),
                        KeyHookResult::PassThrough => {
                            let use_picker = match self.config.window.drop_picker {
                                DropPickerMode::Always => true,
                                DropPickerMode::Shell => !alt_screen,
                                DropPickerMode::Never => false,
                            };
                            if use_picker {
                                self.hint_mode.cancel();
                                self.term.borrow_mut().search_close();
                                self.drop_picker.open(paths);
                                self.start_drop_picker_timeline(Dir::In);
                                self.term.borrow_mut().mark_dirty();
                                self.update_cursor(false);
                            } else {
                                let escaped: Vec<String> =
                                    paths.iter().map(|p| hints::shell_escape_path(p)).collect();
                                let payload = format!("{} ", escaped.join(" "));
                                // Wrap in bracketed paste when mode 2004 is enabled (matches Kitty,
                                // letting TUIs like `fex` distinguish drops from typed keystrokes).
                                let encoded = self.term.borrow().encode_paste(&payload);
                                self.send_to_pty(&encoded);
                                self.show_toast(format!("Dropped {} item(s)", paths.len()));
                            }
                        }
                    }
                } else {
                    self.paste_text(data);
                }
            }
        }
    }

    fn execute_drop(&mut self, exec: DropExecution) {
        self.start_drop_picker_timeline(Dir::Out);
        match exec {
            DropExecution::Paste { payload, count } => {
                let encoded = self.term.borrow().encode_paste(&payload);
                self.send_to_pty(&encoded);
                self.show_toast(format!("Dropped {count} item(s)"));
            }
            DropExecution::Command { cmd } => {
                self.paste_text(cmd);
                self.show_toast("Review command before pressing Enter");
            }
        }
        self.term.borrow_mut().mark_dirty();
        self.update_cursor(false);
    }

    fn handle_drop_picker_key(&mut self, event: &KeyEvent) {
        match event.keysym {
            Keysym::Escape => {
                self.drop_picker.cancel();
                self.start_drop_picker_timeline(Dir::Out);
                self.term.borrow_mut().mark_dirty();
                self.update_cursor(false);
            }
            Keysym::Up | Keysym::k | Keysym::K => {
                self.drop_picker.move_up();
                self.term.borrow_mut().mark_dirty();
            }
            Keysym::Down | Keysym::j | Keysym::J => {
                self.drop_picker.move_down();
                self.term.borrow_mut().mark_dirty();
            }
            Keysym::Return | Keysym::KP_Enter => {
                if let Some(exec) = self.drop_picker.confirm() {
                    self.execute_drop(exec);
                }
            }
            _ => {
                if let Some(ch) = event.keysym.key_char()
                    && let Some(exec) = self.drop_picker.select_key(ch)
                {
                    self.execute_drop(exec);
                }
            }
        }
    }

    fn open_scrollback_in_editor(&mut self) {
        let Ok(text) = self.term.borrow().full_scrollback_text() else {
            return;
        };
        match crate::scrollback::open(text) {
            Ok(()) => self.show_toast("Opened scrollback in $EDITOR"),
            Err(err) => self.show_toast(format!("Cannot open scrollback: {err}")),
        }
    }

    fn execute_action(&mut self, action: Action) {
        match action {
            Action::Copy => {
                let selected = self.term.borrow().selected_text();
                if let Some(text) = selected {
                    self.set_clipboard(text);
                    self.show_toast("Copied");
                }
            }
            Action::Paste => {
                self.paste_from_clipboard();
            }
            Action::ReloadConfig => {
                self.reload_config();
            }
            Action::Quit => self.request_quit(),
            Action::FontSizeDelta(delta) => {
                self.config.font.size = (self.config.font.size + delta).clamp(4.0, 96.0);
                self.reconfigure_font_and_grid();
                self.show_toast(format!("{:.1}pt", self.config.font.size));
            }
            Action::FontSizeReset => {
                self.config.font.size = crate::config::FontConfig::default().size;
                self.reconfigure_font_and_grid();
                self.show_toast(format!("{:.1}pt", self.config.font.size));
            }
            Action::ScrollLines(n) => {
                self.term.borrow_mut().scroll_delta(n);
            }
            Action::ScrollPageUp => {
                let mut t = self.term.borrow_mut();
                let page = -(t.rows() as isize);
                t.scroll_delta(page);
            }
            Action::ScrollPageDown => {
                let mut t = self.term.borrow_mut();
                let page = t.rows() as isize;
                t.scroll_delta(page);
            }
            Action::ScrollBottom => {
                self.term.borrow_mut().scroll_bottom();
            }
            Action::Search => {
                self.hint_mode.cancel();
                self.search_input.clear();
                self.term.borrow_mut().search_open();
            }
            Action::JumpPrevPrompt => {
                self.term.borrow_mut().jump_prompt(-1);
            }
            Action::JumpNextPrompt => {
                self.term.borrow_mut().jump_prompt(1);
            }
            Action::CopyLastOutput => {
                let output = self.term.borrow().last_command_output();
                if let Some(text) = output {
                    self.set_clipboard(text);
                    self.show_toast("Copied last output");
                } else {
                    self.show_toast("No OSC 133 output found");
                }
            }
            Action::OpenScrollback => {
                self.open_scrollback_in_editor();
            }
            Action::HintMode => {
                self.term.borrow_mut().search_close();
                let lines = self.term.borrow().viewport_lines();
                self.hint_mode.activate(&lines);
                if self.hint_mode.hints.is_empty() {
                    self.hint_mode.cancel();
                    self.show_toast("No hints visible");
                } else {
                    self.term.borrow_mut().mark_dirty();
                }
            }
            Action::ToggleHelp => {
                self.toggle_help();
            }
            Action::SendText(text) => {
                self.send_to_pty(text.as_bytes());
            }
            Action::LuaCallback(id) => {
                self.lua_host.invoke_key_callback(&id);
                self.process_live_commands();
            }
        }
    }

    fn pixel_to_cell(&self, lx: f64, ly: f64) -> (u16, u32) {
        let px = (lx * self.scale_factor) as f32;
        let py = (ly * self.scale_factor) as f32;
        let (pad_x, pad_y) = self.scaled_padding();
        let m = self.atlas.metrics();
        let col = (((px - pad_x as f32).max(0.0)) / m.width.max(1) as f32) as u16;
        let row = (((py - pad_y as f32).max(0.0)) / m.height.max(1) as f32) as u32;
        let t = self.term.borrow();
        (
            col.min(t.cols().saturating_sub(1)),
            row.min(t.rows().saturating_sub(1) as u32),
        )
    }

    fn handle_search_key(&mut self, event: &KeyEvent) {
        match event.keysym {
            Keysym::Escape => {
                self.search_input.clear();
                self.term.borrow_mut().search_close();
            }
            Keysym::Return | Keysym::KP_Enter => {
                if self.modifiers.shift {
                    self.term.borrow_mut().search_prev();
                } else {
                    self.term.borrow_mut().search_next();
                }
            }
            Keysym::BackSpace => {
                self.search_input.pop();
                self.term.borrow_mut().search_set_query(&self.search_input);
            }
            _ => {
                if let Some(ref text) = event.utf8
                    && !text.is_empty()
                    && !text.chars().all(|c| c.is_control())
                {
                    self.search_input.push_str(text);
                    self.term.borrow_mut().search_set_query(&self.search_input);
                }
            }
        }
    }

    fn handle_hint_key(&mut self, event: &KeyEvent) {
        match event.keysym {
            Keysym::Escape => {
                self.hint_mode.cancel();
                self.term.borrow_mut().mark_dirty();
            }
            Keysym::BackSpace => {
                self.hint_mode.pop_char();
                self.term.borrow_mut().mark_dirty();
            }
            _ => {
                if let Some(ch) = event.keysym.key_char()
                    && ch.is_ascii_alphabetic()
                {
                    if let Some(matched) = self.hint_mode.push_char(ch) {
                        if matched.kind == HintKind::Url && !self.modifiers.shift {
                            hints::open_url(&matched.text);
                            self.set_clipboard(matched.text);
                            self.show_toast("Opened & copied URL");
                        } else {
                            let label = match matched.kind {
                                HintKind::Url => "Copied URL",
                                HintKind::Path => "Copied path",
                                HintKind::GitSha => "Copied SHA",
                            };
                            self.set_clipboard(matched.text);
                            self.show_toast(label);
                        }
                    } else {
                        self.term.borrow_mut().mark_dirty();
                    }
                }
            }
        }
    }

    fn handle_help_key(&mut self, event: &KeyEvent) {
        let max_vis = self.help_max_visible();
        match event.keysym {
            Keysym::Escape | Keysym::q | Keysym::Q | Keysym::question | Keysym::slash => {
                self.close_help();
            }
            Keysym::Up | Keysym::k | Keysym::K => {
                self.help_overlay.move_up(max_vis);
                self.term.borrow_mut().mark_dirty();
            }
            Keysym::Down | Keysym::j | Keysym::J => {
                self.help_overlay.move_down(max_vis);
                self.term.borrow_mut().mark_dirty();
            }
            Keysym::Page_Up => {
                self.help_overlay
                    .scroll_by(-((max_vis / 2).max(1) as isize), max_vis);
                self.term.borrow_mut().mark_dirty();
            }
            Keysym::Page_Down => {
                self.help_overlay
                    .scroll_by((max_vis / 2).max(1) as isize, max_vis);
                self.term.borrow_mut().mark_dirty();
            }
            Keysym::Return | Keysym::KP_Enter => {
                if let Some(act) = self.help_overlay.confirm() {
                    self.start_help_timeline(Dir::Out);
                    self.update_cursor(false);
                    if !matches!(act, Action::ToggleHelp) {
                        self.execute_action(act);
                    } else {
                        self.term.borrow_mut().mark_dirty();
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_key(&mut self, event: KeyEvent, action: vt_key::Action) {
        if self.confirmation.is_some() {
            if matches!(action, vt_key::Action::Press) {
                if event.keysym == Keysym::Escape {
                    self.confirmation = None;
                } else if self.modifiers.ctrl
                    && self.modifiers.shift
                    && matches!(event.keysym, Keysym::y | Keysym::Y)
                {
                    match self.confirmation.take().unwrap() {
                        Confirmation::Paste(text) => {
                            let encoded = self.term.borrow().encode_paste(&text);
                            self.send_to_pty(&encoded);
                        }
                        Confirmation::Clipboard(text) => self.set_clipboard(text),
                        Confirmation::Close => self.should_exit = true,
                    }
                }
                self.term.borrow_mut().mark_dirty();
            }
            return;
        }
        // Modal overlays intercept key presses before normal terminal dispatch.
        if self.drop_picker.active {
            if matches!(action, vt_key::Action::Press | vt_key::Action::Repeat) {
                self.handle_drop_picker_key(&event);
            }
            return;
        }
        if self.help_overlay.active {
            if matches!(action, vt_key::Action::Press | vt_key::Action::Repeat) {
                self.handle_help_key(&event);
            }
            return;
        }
        if self.hint_mode.active {
            if matches!(action, vt_key::Action::Press | vt_key::Action::Repeat) {
                self.handle_hint_key(&event);
            }
            return;
        }
        if self.term.borrow().search_active() {
            if matches!(action, vt_key::Action::Press | vt_key::Action::Repeat) {
                self.handle_search_key(&event);
            }
            return;
        }

        if matches!(action, vt_key::Action::Press | vt_key::Action::Repeat) {
            self.restart_cursor_blink();
        }

        let key_name = keysym_to_name(event.keysym);

        if matches!(action, vt_key::Action::Press | vt_key::Action::Repeat) {
            match self
                .lua_host
                .fire_key(&key_name, self.modifiers, event.utf8.as_deref())
            {
                KeyHookResult::Consumed => return,
                KeyHookResult::SendText(text) => {
                    self.send_to_pty(text.as_bytes());
                    return;
                }
                KeyHookResult::PassThrough => {}
            }

            let combo = KeyCombo {
                mods: self.modifiers,
                key: key_name.clone(),
            };
            if let Some(bound) = self.config.keys.get(&combo).cloned() {
                self.execute_action(bound);
                return;
            }
        }

        if matches!(action, vt_key::Action::Press)
            && !self.modifiers.shift
            && !is_modifier_keysym(event.keysym)
        {
            let mut t = self.term.borrow_mut();
            t.clear_selection();
            t.scroll_bottom();
        }

        let vt_k = keysym_to_vt_key(event.keysym);
        let unshifted = unshifted_char(
            self.keymap.as_ref(),
            self.keyboard_layout,
            event.raw_code,
            event.keysym,
        );
        let encoded = self.term.borrow_mut().encode_key(
            vt_k,
            self.modifiers,
            event.utf8.as_deref(),
            unshifted,
            action,
        );
        if !encoded.is_empty() {
            self.send_to_pty(&encoded);
        } else if matches!(action, vt_key::Action::Press | vt_key::Action::Repeat)
            && let Some(ref text) = event.utf8
        {
            self.send_to_pty(text.as_bytes());
        }
    }
}

// --------------------------------------------------- Wayland protocol traits

impl CompositorHandler for AppState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if self._fractional_scale.is_none() {
            let f = new_factor.max(1) as f64;
            if (self.scale_factor - f).abs() > f64::EPSILON {
                self.scale_factor = f;
                self.reconfigure_font_and_grid();
            }
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
        self.maybe_render();
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl WindowHandler for AppState {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.request_quit();
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        if let Some(w) = configure.new_size.0 {
            self.logical_w = w.get();
        }
        if let Some(h) = configure.new_size.1 {
            self.logical_h = h.get();
        }
        self.configured = true;
        self.update_grid_size();
        self.maybe_render();
    }
}

impl LayerShellHandler for AppState {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.should_exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if configure.new_size.0 > 0 {
            self.logical_w = configure.new_size.0;
        }
        if configure.new_size.1 > 0 {
            self.logical_h = configure.new_size.1;
        }
        self.configured = true;
        self.update_grid_size();
        self.maybe_render();
    }
}

impl OutputHandler for AppState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for AppState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl SeatHandler for AppState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.data_device.is_none()
            && let Some(ref ddm) = self.data_device_manager
        {
            self.data_device = Some(ddm.get_data_device(&self.qh, &seat));
        }
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if self.data_device.is_none()
            && let Some(ref ddm) = self.data_device_manager
        {
            self.data_device = Some(ddm.get_data_device(&self.qh, &seat));
        }
        if capability == Capability::Keyboard
            && self.keyboard.is_none()
            && let Ok(kbd) = self.seat_state.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.loop_handle.clone(),
                Box::new(|state: &mut AppState, _wl_kbd, event: KeyEvent| {
                    state.handle_key(event, vt_key::Action::Repeat);
                }),
            )
        {
            self.keyboard = Some(kbd);
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            let cursor_surface = self.compositor_state.create_surface(qh);
            if let Ok(ptr) = self.seat_state.get_pointer_with_theme::<AppState, ()>(
                qh,
                &seat,
                self.shm.wl_shm(),
                cursor_surface,
                ThemeSpec::System,
            ) {
                self.pointer = Some(ptr);
            }
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(kbd) = self.keyboard.take()
        {
            kbd.release();
        }
        if capability == Capability::Pointer {
            self.pointer = None;
            self.pointer_inside = false;
            self.current_cursor = None;
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl smithay_client_toolkit::seat::keyboard::KeyboardHandler for AppState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        serial: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.last_serial = serial;
        self.focused = true;
        self.restart_cursor_blink();
        let bytes = {
            let mut t = self.term.borrow_mut();
            t.mark_dirty();
            t.encode_focus(true)
        };
        self.send_to_pty(&bytes);
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        serial: u32,
    ) {
        self.last_serial = serial;
        self.focused = false;
        let bytes = {
            let mut t = self.term.borrow_mut();
            t.mark_dirty();
            t.encode_focus(false)
        };
        self.send_to_pty(&bytes);
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.last_serial = serial;
        self.handle_key(event, vt_key::Action::Press);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.last_serial = serial;
        self.handle_key(event, vt_key::Action::Repeat);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.last_serial = serial;
        self.handle_key(event, vt_key::Action::Release);
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        modifiers: Modifiers,
        _raw_modifiers: smithay_client_toolkit::seat::keyboard::RawModifiers,
        layout: u32,
    ) {
        self.last_serial = serial;
        self.keyboard_layout = layout;
        self.modifiers = KeyMods {
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            shift: modifiers.shift,
            super_key: modifiers.logo,
        };
        self.update_cursor(false);
    }

    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        self.keymap = xkb::Keymap::new_from_string(
            &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            keymap.as_string(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _info: RepeatInfo,
    ) {
    }
}

impl PointerHandler for AppState {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let (phys_w, phys_h) = self.physical_size();
        let (pad_x, pad_y) = self.scaled_padding();

        if self.confirmation.is_some() {
            return;
        }
        for ev in events {
            self.pointer_x = ev.position.0;
            self.pointer_y = ev.position.1;
            let px = (self.pointer_x * self.scale_factor) as f32;
            let py = (self.pointer_y * self.scale_factor) as f32;
            let any_pressed = self.left_pressed || self.middle_pressed || self.right_pressed;

            match ev.kind {
                PointerEventKind::Enter { serial, .. } => {
                    self.last_serial = serial;
                    self.pointer_inside = true;
                    self.update_cursor(true);
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_inside = false;
                    self.current_cursor = None;
                    self.scroll_accum_x.reset();
                    self.scroll_accum_y.reset();
                }
                PointerEventKind::Motion { .. } => {
                    if self.drop_picker.active {
                        let m = self.atlas.metrics();
                        if let DropPickerHit::Row(idx) = drop_picker_hit_test(
                            phys_w,
                            phys_h,
                            m.width,
                            m.height,
                            self.drop_picker.actions().len(),
                            px,
                            py,
                        ) && self.drop_picker.selected != idx
                        {
                            self.drop_picker.selected = idx;
                            self.term.borrow_mut().mark_dirty();
                        }
                        self.update_cursor(false);
                        continue;
                    }
                    if self.help_overlay.active {
                        let m = self.atlas.metrics();
                        if let DropPickerHit::Row(idx) = help_overlay_hit_test(
                            phys_w,
                            phys_h,
                            m.width,
                            m.height,
                            &self.help_overlay,
                            px,
                            py,
                        ) && self.help_overlay.selected != idx
                        {
                            self.help_overlay.selected = idx;
                            self.term.borrow_mut().mark_dirty();
                        }
                        self.update_cursor(false);
                        continue;
                    }
                    self.update_cursor(false);
                    match self.pointer_drag {
                        PointerDrag::Selecting => {
                            let (col, row) = self.pixel_to_cell(self.pointer_x, self.pointer_y);
                            self.term.borrow_mut().update_selection(col, row);
                        }
                        PointerDrag::Forwarded(btn) => {
                            let bytes = self.term.borrow_mut().encode_mouse(MouseInput {
                                action: vt_mouse::Action::Motion,
                                button: Some(btn),
                                mods: self.modifiers,
                                x_px: px,
                                y_px: py,
                                screen_w: phys_w,
                                screen_h: phys_h,
                                pad_x,
                                pad_y,
                                any_button_pressed: true,
                            });
                            self.send_to_pty(&bytes);
                        }
                        PointerDrag::None => {
                            let tracking = self.term.borrow().mouse_tracking_enabled();
                            if tracking && !self.modifiers.shift {
                                let bytes = self.term.borrow_mut().encode_mouse(MouseInput {
                                    action: vt_mouse::Action::Motion,
                                    button: None,
                                    mods: self.modifiers,
                                    x_px: px,
                                    y_px: py,
                                    screen_w: phys_w,
                                    screen_h: phys_h,
                                    pad_x,
                                    pad_y,
                                    any_button_pressed: any_pressed,
                                });
                                self.send_to_pty(&bytes);
                            }
                        }
                    }
                }
                PointerEventKind::Press { button, serial, .. } => {
                    self.last_serial = serial;

                    if self.drop_picker.active {
                        if button == BTN_LEFT {
                            let m = self.atlas.metrics();
                            match drop_picker_hit_test(
                                phys_w,
                                phys_h,
                                m.width,
                                m.height,
                                self.drop_picker.actions().len(),
                                px,
                                py,
                            ) {
                                DropPickerHit::Row(idx) => {
                                    if let Some(exec) = self.drop_picker.execute_index(idx) {
                                        self.execute_drop(exec);
                                    }
                                }
                                DropPickerHit::Outside => {
                                    self.drop_picker.cancel();
                                    self.start_drop_picker_timeline(Dir::Out);
                                    self.term.borrow_mut().mark_dirty();
                                    self.update_cursor(false);
                                }
                                DropPickerHit::InsideCard => {}
                            }
                        }
                        continue;
                    }
                    if self.help_overlay.active {
                        if button == BTN_LEFT {
                            let m = self.atlas.metrics();
                            match help_overlay_hit_test(
                                phys_w,
                                phys_h,
                                m.width,
                                m.height,
                                &self.help_overlay,
                                px,
                                py,
                            ) {
                                DropPickerHit::Row(idx) => {
                                    if let Some(act) = self.help_overlay.select_index(idx) {
                                        self.start_help_timeline(Dir::Out);
                                        self.update_cursor(false);
                                        if !matches!(act, Action::ToggleHelp) {
                                            self.execute_action(act);
                                        } else {
                                            self.term.borrow_mut().mark_dirty();
                                        }
                                    }
                                }
                                DropPickerHit::Outside => {
                                    self.close_help();
                                }
                                DropPickerHit::InsideCard => {}
                            }
                        }
                        continue;
                    }

                    // Ctrl+Left-Click: open OSC 8 hyperlink (or URL under cursor).
                    if button == BTN_LEFT && self.modifiers.ctrl {
                        let (col, row) = self.pixel_to_cell(self.pointer_x, self.pointer_y);
                        let url = self.term.borrow().hyperlink_at(col, row).or_else(|| {
                            let lines = self.term.borrow().viewport_lines();
                            hints::extract_hints(&lines).into_iter().find_map(|h| {
                                (h.kind == HintKind::Url
                                    && h.row as u32 == row
                                    && col >= h.start_col
                                    && col <= h.end_col)
                                    .then_some(h.text)
                            })
                        });
                        if let Some(uri) = url {
                            hints::open_url(&uri);
                            self.show_toast("Opened link");
                            continue;
                        }
                    }

                    let vt_btn = match button {
                        BTN_LEFT => {
                            self.left_pressed = true;
                            Some(vt_mouse::Button::Left)
                        }
                        BTN_MIDDLE => {
                            self.middle_pressed = true;
                            Some(vt_mouse::Button::Middle)
                        }
                        BTN_RIGHT => {
                            self.right_pressed = true;
                            Some(vt_mouse::Button::Right)
                        }
                        _ => None,
                    };

                    let tracking = self.term.borrow().mouse_tracking_enabled();
                    if tracking && !self.modifiers.shift {
                        if let Some(btn) = vt_btn {
                            self.pointer_drag = PointerDrag::Forwarded(btn);
                        }
                        let bytes = self.term.borrow_mut().encode_mouse(MouseInput {
                            action: vt_mouse::Action::Press,
                            button: vt_btn,
                            mods: self.modifiers,
                            x_px: px,
                            y_px: py,
                            screen_w: phys_w,
                            screen_h: phys_h,
                            pad_x,
                            pad_y,
                            any_button_pressed: true,
                        });
                        self.send_to_pty(&bytes);
                    } else if button == BTN_LEFT {
                        self.pointer_drag = PointerDrag::Selecting;
                        let now = Instant::now();
                        if let Some(prev) = self.last_click_time
                            && now.duration_since(prev).as_millis() <= DOUBLE_CLICK_MS
                        {
                            self.click_count = (self.click_count % 3) + 1;
                        } else {
                            self.click_count = 1;
                        }
                        self.last_click_time = Some(now);

                        let (col, row) = self.pixel_to_cell(self.pointer_x, self.pointer_y);
                        let rect = self.modifiers.alt;
                        let mut t = self.term.borrow_mut();
                        match self.click_count {
                            1 => t.begin_selection(col, row, rect),
                            2 => t.select_word_at(col, row),
                            _ => t.select_line_at(col, row),
                        }
                    } else if button == BTN_MIDDLE {
                        self.paste_from_clipboard();
                    }
                }
                PointerEventKind::Release { button, serial, .. } => {
                    self.last_serial = serial;
                    if self.drop_picker.active || self.help_overlay.active {
                        continue;
                    }
                    let vt_btn = match button {
                        BTN_LEFT => {
                            self.left_pressed = false;
                            Some(vt_mouse::Button::Left)
                        }
                        BTN_MIDDLE => {
                            self.middle_pressed = false;
                            Some(vt_mouse::Button::Middle)
                        }
                        BTN_RIGHT => {
                            self.right_pressed = false;
                            Some(vt_mouse::Button::Right)
                        }
                        _ => None,
                    };
                    match self.pointer_drag {
                        PointerDrag::Selecting => {
                            if button == BTN_LEFT {
                                self.pointer_drag = PointerDrag::None;
                                self.last_drag_scroll = None;
                                self.term.borrow_mut().end_selection_drag();
                                if self.config.selection.copy_on_select {
                                    let selected = self.term.borrow().selected_text();
                                    if let Some(text) = selected {
                                        self.set_clipboard(text);
                                        self.show_toast("Copied");
                                    }
                                }
                            }
                        }
                        PointerDrag::Forwarded(_) => {
                            let still_pressed =
                                self.left_pressed || self.middle_pressed || self.right_pressed;
                            let bytes = self.term.borrow_mut().encode_mouse(MouseInput {
                                action: vt_mouse::Action::Release,
                                button: vt_btn,
                                mods: self.modifiers,
                                x_px: px,
                                y_px: py,
                                screen_w: phys_w,
                                screen_h: phys_h,
                                pad_x,
                                pad_y,
                                any_button_pressed: still_pressed,
                            });
                            self.send_to_pty(&bytes);
                            self.pointer_drag = if self.left_pressed {
                                PointerDrag::Forwarded(vt_mouse::Button::Left)
                            } else if self.middle_pressed {
                                PointerDrag::Forwarded(vt_mouse::Button::Middle)
                            } else if self.right_pressed {
                                PointerDrag::Forwarded(vt_mouse::Button::Right)
                            } else {
                                PointerDrag::None
                            };
                        }
                        PointerDrag::None => {}
                    }
                }
                PointerEventKind::Axis {
                    horizontal,
                    vertical,
                    ..
                } => {
                    let v_steps = self.scroll_accum_y.accumulate(vertical);
                    let h_steps = self.scroll_accum_x.accumulate(horizontal);
                    if self.drop_picker.active {
                        if v_steps < 0 {
                            self.drop_picker.move_up();
                            self.term.borrow_mut().mark_dirty();
                        } else if v_steps > 0 {
                            self.drop_picker.move_down();
                            self.term.borrow_mut().mark_dirty();
                        }
                        continue;
                    }
                    if self.help_overlay.active {
                        if v_steps != 0 {
                            let max_vis = self.help_max_visible();
                            self.help_overlay.scroll_by(v_steps as isize, max_vis);
                            self.term.borrow_mut().mark_dirty();
                        }
                        continue;
                    }
                    if self.pointer_drag == PointerDrag::Selecting {
                        if v_steps != 0 {
                            let (col, row) = self.pixel_to_cell(self.pointer_x, self.pointer_y);
                            let mut t = self.term.borrow_mut();
                            t.scroll_delta((v_steps as isize) * 3);
                            t.update_selection(col, row);
                        }
                        continue;
                    }

                    let tracking = self.term.borrow().mouse_tracking_enabled();
                    if tracking && !self.modifiers.shift {
                        let axes = [
                            (
                                v_steps,
                                if v_steps < 0 {
                                    vt_mouse::Button::Four
                                } else {
                                    vt_mouse::Button::Five
                                },
                            ),
                            (
                                h_steps,
                                if h_steps < 0 {
                                    vt_mouse::Button::Six
                                } else {
                                    vt_mouse::Button::Seven
                                },
                            ),
                        ];
                        for (steps, btn) in axes {
                            for _ in 0..steps.unsigned_abs().min(32) {
                                let bytes = self.term.borrow_mut().encode_mouse(MouseInput {
                                    action: vt_mouse::Action::Press,
                                    button: Some(btn),
                                    mods: self.modifiers,
                                    x_px: px,
                                    y_px: py,
                                    screen_w: phys_w,
                                    screen_h: phys_h,
                                    pad_x,
                                    pad_y,
                                    any_button_pressed: any_pressed,
                                });
                                self.send_to_pty(&bytes);
                            }
                        }
                    } else if v_steps != 0 {
                        self.term.borrow_mut().scroll_delta((v_steps as isize) * 3);
                    }
                }
            }
        }
    }
}

impl DataDeviceHandler for AppState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        wl_data_device: &wl_data_device::WlDataDevice,
        _: f64,
        _: f64,
        _: &wl_surface::WlSurface,
    ) {
        self.accept_drag_offer(wl_data_device);
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice) {}

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        wl_data_device: &wl_data_device::WlDataDevice,
        _: f64,
        _: f64,
    ) {
        self.accept_drag_offer(wl_data_device);
    }

    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
    }

    fn drop_performed(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        wl_data_device: &wl_data_device::WlDataDevice,
    ) {
        let Some(ref dd) = self.data_device else {
            return;
        };
        if dd.inner() != wl_data_device {
            return;
        }
        let Some(offer) = dd.data().drag_offer() else {
            return;
        };
        let mime = offer.with_mime_types(|mimes| {
            ["text/uri-list", "text/plain;charset=utf-8", "text/plain"]
                .iter()
                .find(|m| mimes.iter().any(|avail| avail == *m))
                .map(|s| (*s).to_string())
        });
        let Some(mime) = mime else {
            offer.finish();
            return;
        };
        let Ok(pipe) = offer.receive(mime.clone()) else {
            offer.finish();
            return;
        };
        // Flush `wl_data_offer.receive` to the compositor immediately before reading the pipe
        // on a helper thread so the drag source (e.g. `fex --drag`) receives `send` and writes.
        let _ = conn.flush();
        self.pending_drop = Some(offer);
        let tx = self.pipe_tx.clone();
        let _ = std::thread::Builder::new()
            .name("forn-drop".into())
            .spawn(move || {
                let data = read_offer(pipe).unwrap_or_else(|e| {
                    eprintln!("forn: drop failed: {e}");
                    String::new()
                });
                let _ = tx.send(PipeResult::Drop { mime, data });
            });
    }
}

impl AppState {
    fn accept_drag_offer(&self, wl_data_device: &wl_data_device::WlDataDevice) {
        if let Some(ref dd) = self.data_device
            && dd.inner() == wl_data_device
            && let Some(offer) = dd.data().drag_offer()
        {
            let mime = offer.with_mime_types(|mimes| {
                ["text/uri-list", "text/plain;charset=utf-8", "text/plain"]
                    .iter()
                    .find(|m| mimes.iter().any(|avail| avail == *m))
                    .map(|s| (*s).to_string())
            });
            offer.accept_mime_type(offer.serial, mime);
            offer.set_actions(
                wl_data_device_manager::DndAction::Copy,
                wl_data_device_manager::DndAction::Copy,
            );
        }
    }
}

impl DataOfferHandler for AppState {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: wl_data_device_manager::DndAction,
    ) {
    }
    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: wl_data_device_manager::DndAction,
    ) {
    }
}

impl DataSourceHandler for AppState {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
        _: Option<String>,
    ) {
    }
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
        _mime: String,
        mut write_pipe: WritePipe,
    ) {
        let _ = write_pipe.write_all(self.clipboard_text.as_bytes());
    }
    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
    ) {
        self.copy_source = None;
    }
    fn dnd_dropped(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
    ) {
    }
    fn dnd_finished(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
    ) {
    }
    fn action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_source::WlDataSource,
        _: wl_data_device_manager::DndAction,
    ) {
    }
}

impl Dispatch<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1, ()> for AppState {
    fn event(
        _: &mut Self,
        _: &wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        _: wp_fractional_scale_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for AppState {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            let new_scale = (scale as f64 / 120.0).max(0.5);
            if (state.scale_factor - new_scale).abs() > 0.001 {
                state.scale_factor = new_scale;
                state.reconfigure_font_and_grid();
            }
        }
    }
}

impl Dispatch<wp_viewporter::WpViewporter, ()> for AppState {
    fn event(
        _: &mut Self,
        _: &wp_viewporter::WpViewporter,
        _: wp_viewporter::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wp_viewport::WpViewport, ()> for AppState {
    fn event(
        _: &mut Self,
        _: &wp_viewport::WpViewport,
        _: wp_viewport::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl ProvidesRegistryState for AppState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(AppState);
delegate_dispatch2!(AppState);

// --------------------------------------------------- XKB -> Key name & VT key

/// `(hidden, time until the next change)` for a blinking cursor `elapsed` into its cycle.
fn blink_phase(elapsed: Duration) -> (bool, Option<Duration>) {
    if elapsed >= CURSOR_BLINK_STOP_AFTER {
        return (false, None);
    }
    let interval = CURSOR_BLINK_INTERVAL.as_millis();
    let ms = elapsed.as_millis();
    let remaining = (interval - ms % interval) as u64;
    (
        (ms / interval) % 2 == 1,
        Some(Duration::from_millis(remaining)),
    )
}

/// The character a key types without Shift, Caps Lock or AltGr in the active layout, as the
/// Kitty keyboard protocol wants (`a` for Ctrl+Shift+A, `1` for Shift+1 on a US layout).
fn unshifted_char(
    keymap: Option<&xkb::Keymap>,
    layout: u32,
    raw_code: u32,
    keysym: Keysym,
) -> Option<char> {
    // XKB keycodes are evdev codes offset by 8.
    keymap
        .and_then(|km| {
            km.key_get_syms_by_level(xkb::Keycode::new(raw_code + 8), layout, 0)
                .first()
                .and_then(|sym| sym.key_char())
        })
        .or_else(|| keysym.key_char().map(|c| c.to_ascii_lowercase()))
}

fn is_modifier_keysym(sym: Keysym) -> bool {
    matches!(
        sym,
        Keysym::Shift_L
            | Keysym::Shift_R
            | Keysym::Control_L
            | Keysym::Control_R
            | Keysym::Alt_L
            | Keysym::Alt_R
            | Keysym::Super_L
            | Keysym::Super_R
            | Keysym::Meta_L
            | Keysym::Meta_R
            | Keysym::Caps_Lock
            | Keysym::Num_Lock
    )
}

fn keysym_to_name(sym: Keysym) -> String {
    match sym {
        Keysym::Return | Keysym::KP_Enter => "enter".to_string(),
        Keysym::Escape => "escape".to_string(),
        Keysym::BackSpace => "backspace".to_string(),
        Keysym::Tab | Keysym::ISO_Left_Tab => "tab".to_string(),
        Keysym::space => "space".to_string(),
        Keysym::Up => "up".to_string(),
        Keysym::Down => "down".to_string(),
        Keysym::Left => "left".to_string(),
        Keysym::Right => "right".to_string(),
        Keysym::Home => "home".to_string(),
        Keysym::End => "end".to_string(),
        Keysym::Page_Up => "pageup".to_string(),
        Keysym::Page_Down => "pagedown".to_string(),
        Keysym::Insert => "insert".to_string(),
        Keysym::Delete => "delete".to_string(),
        Keysym::plus => "plus".to_string(),
        Keysym::equal => "equal".to_string(),
        Keysym::minus => "minus".to_string(),
        Keysym::question => "question".to_string(),
        Keysym::slash => "slash".to_string(),
        Keysym::F1 => "f1".to_string(),
        Keysym::F2 => "f2".to_string(),
        Keysym::F3 => "f3".to_string(),
        Keysym::F4 => "f4".to_string(),
        Keysym::F5 => "f5".to_string(),
        Keysym::F6 => "f6".to_string(),
        Keysym::F7 => "f7".to_string(),
        Keysym::F8 => "f8".to_string(),
        Keysym::F9 => "f9".to_string(),
        Keysym::F10 => "f10".to_string(),
        Keysym::F11 => "f11".to_string(),
        Keysym::F12 => "f12".to_string(),
        _ => sym
            .key_char()
            .map(|c| c.to_ascii_lowercase().to_string())
            .unwrap_or_else(|| format!("keysym_{:x}", sym.raw())),
    }
}

fn keysym_to_vt_key(sym: Keysym) -> vt_key::Key {
    use vt_key::Key;
    match sym {
        Keysym::Return => Key::Enter,
        Keysym::KP_Enter => Key::NumpadEnter,
        Keysym::Escape => Key::Escape,
        Keysym::BackSpace => Key::Backspace,
        Keysym::Tab | Keysym::ISO_Left_Tab => Key::Tab,
        Keysym::space => Key::Space,
        Keysym::Up => Key::ArrowUp,
        Keysym::Down => Key::ArrowDown,
        Keysym::Left => Key::ArrowLeft,
        Keysym::Right => Key::ArrowRight,
        Keysym::Home => Key::Home,
        Keysym::End => Key::End,
        Keysym::Page_Up => Key::PageUp,
        Keysym::Page_Down => Key::PageDown,
        Keysym::Insert => Key::Insert,
        Keysym::Delete => Key::Delete,
        Keysym::F1 => Key::F1,
        Keysym::F2 => Key::F2,
        Keysym::F3 => Key::F3,
        Keysym::F4 => Key::F4,
        Keysym::F5 => Key::F5,
        Keysym::F6 => Key::F6,
        Keysym::F7 => Key::F7,
        Keysym::F8 => Key::F8,
        Keysym::F9 => Key::F9,
        Keysym::F10 => Key::F10,
        Keysym::F11 => Key::F11,
        Keysym::F12 => Key::F12,
        Keysym::a | Keysym::A => Key::A,
        Keysym::b | Keysym::B => Key::B,
        Keysym::c | Keysym::C => Key::C,
        Keysym::d | Keysym::D => Key::D,
        Keysym::e | Keysym::E => Key::E,
        Keysym::f | Keysym::F => Key::F,
        Keysym::g | Keysym::G => Key::G,
        Keysym::h | Keysym::H => Key::H,
        Keysym::i | Keysym::I => Key::I,
        Keysym::j | Keysym::J => Key::J,
        Keysym::k | Keysym::K => Key::K,
        Keysym::l | Keysym::L => Key::L,
        Keysym::m | Keysym::M => Key::M,
        Keysym::n | Keysym::N => Key::N,
        Keysym::o | Keysym::O => Key::O,
        Keysym::p | Keysym::P => Key::P,
        Keysym::q | Keysym::Q => Key::Q,
        Keysym::r | Keysym::R => Key::R,
        Keysym::s | Keysym::S => Key::S,
        Keysym::t | Keysym::T => Key::T,
        Keysym::u | Keysym::U => Key::U,
        Keysym::v | Keysym::V => Key::V,
        Keysym::w | Keysym::W => Key::W,
        Keysym::x | Keysym::X => Key::X,
        Keysym::y | Keysym::Y => Key::Y,
        Keysym::z | Keysym::Z => Key::Z,
        Keysym::_0 | Keysym::parenright => Key::Digit0,
        Keysym::_1 | Keysym::exclam => Key::Digit1,
        Keysym::_2 | Keysym::at => Key::Digit2,
        Keysym::_3 | Keysym::numbersign => Key::Digit3,
        Keysym::_4 | Keysym::dollar => Key::Digit4,
        Keysym::_5 | Keysym::percent => Key::Digit5,
        Keysym::_6 | Keysym::asciicircum => Key::Digit6,
        Keysym::_7 | Keysym::ampersand => Key::Digit7,
        Keysym::_8 | Keysym::asterisk => Key::Digit8,
        Keysym::_9 | Keysym::parenleft => Key::Digit9,
        Keysym::minus | Keysym::underscore => Key::Minus,
        Keysym::equal | Keysym::plus => Key::Equal,
        Keysym::bracketleft | Keysym::braceleft => Key::BracketLeft,
        Keysym::bracketright | Keysym::braceright => Key::BracketRight,
        Keysym::backslash | Keysym::bar => Key::Backslash,
        Keysym::semicolon | Keysym::colon => Key::Semicolon,
        Keysym::apostrophe | Keysym::quotedbl => Key::Quote,
        Keysym::grave | Keysym::asciitilde => Key::Backquote,
        Keysym::comma | Keysym::less => Key::Comma,
        Keysym::period | Keysym::greater => Key::Period,
        Keysym::slash | Keysym::question => Key::Slash,
        _ => Key::Unidentified,
    }
}

#[cfg(test)]
mod tests {
    use smithay_client_toolkit::seat::pointer::AxisScroll;

    use super::*;

    fn axis(discrete: i32, value120: i32, absolute: f64, stop: bool) -> AxisScroll {
        AxisScroll {
            absolute,
            discrete,
            value120,
            relative_direction: None,
            stop,
        }
    }

    #[test]
    fn paste_confirmation_and_offer_limits() {
        assert!(!needs_paste_confirmation("ordinary text 🎉"));
        for text in ["cmd\n", "a\rb", "\x1b[201~", "\0", "\t", "\u{9b}"] {
            assert!(needs_paste_confirmation(text));
        }
        assert!(read_offer(std::io::repeat(b'x')).is_err());
        assert!(read_offer(&b"\xff"[..]).is_err());
    }

    #[test]
    fn discrete_wheel_steps_pass_through_and_clear_remainder() {
        let mut acc = ScrollAccumulator::default();
        assert_eq!(acc.accumulate(axis(0, 0, 10.0, false)), 0);
        assert_eq!(acc.accumulate(axis(-2, 0, -30.0, false)), -2);
        // Prior +10.0 remainder was cleared by the discrete tick.
        assert_eq!(acc.accumulate(axis(0, 0, 6.0, false)), 0);
    }

    #[test]
    fn high_res_value120_wheel_ticks_accumulate_to_detents() {
        let mut acc = ScrollAccumulator::default();
        // 4 fractional ticks of 30 -> 1 full detent (120).
        assert_eq!(acc.accumulate(axis(0, 30, 3.75, false)), 0);
        assert_eq!(acc.accumulate(axis(0, 30, 3.75, false)), 0);
        assert_eq!(acc.accumulate(axis(0, 30, 3.75, false)), 0);
        assert_eq!(acc.accumulate(axis(0, 30, 3.75, false)), 1);
        // Standard single detent (-120) emits immediately.
        assert_eq!(acc.accumulate(axis(0, -120, -15.0, false)), -1);
    }

    #[test]
    fn continuous_touchpad_deltas_accumulate_and_retain_remainder() {
        let mut acc = ScrollAccumulator::default();
        // Two-finger swipe left (negative deltas) across several frames.
        assert_eq!(acc.accumulate(axis(0, 0, -4.0, false)), 0);
        assert_eq!(acc.accumulate(axis(0, 0, -6.0, false)), 0);
        assert_eq!(acc.accumulate(axis(0, 0, -8.0, false)), -1); // -18.0 -> -1 step, -3.0 left
        assert_eq!(acc.accumulate(axis(0, 0, -12.0, false)), -1); // -15.0 -> -1 step, 0.0 left
        // Large fast flick emits multiple steps at once.
        assert_eq!(acc.accumulate(axis(0, 0, 35.0, false)), 2); // +35.0 -> +2 steps, +5.0 left
        assert_eq!(acc.accumulate(axis(0, 0, 10.0, false)), 1); // +15.0 -> +1 step, 0.0 left
    }

    #[test]
    fn stop_and_direction_reversal_reset_stale_remainder() {
        let mut acc = ScrollAccumulator::default();
        assert_eq!(acc.accumulate(axis(0, 0, 14.0, false)), 0);
        assert_eq!(acc.accumulate(axis(0, 0, 0.0, true)), 0);
        // After stop, 5.0 alone should not trigger a step.
        assert_eq!(acc.accumulate(axis(0, 0, 5.0, false)), 0);

        // Direction flip clears opposite-sign remainder so reverse swipe starts fresh.
        assert_eq!(acc.accumulate(axis(0, 0, 9.0, false)), 0); // +14.0
        assert_eq!(acc.accumulate(axis(0, 0, -15.0, false)), -1); // flips to -15.0 -> immediate -1

        // Explicit reset (pointer leave) clears remainder.
        assert_eq!(acc.accumulate(axis(0, 0, 14.0, false)), 0);
        acc.reset();
        assert_eq!(acc.accumulate(axis(0, 0, 5.0, false)), 0);
    }

    #[test]
    fn unshifted_char_follows_layout_and_falls_back_without_keymap() {
        let keymap = |layout: &str| {
            xkb::Keymap::new_from_names(
                &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
                "",
                "",
                layout,
                "",
                None,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .expect("compile keymap")
        };
        const EVDEV_1: u32 = 2;
        const EVDEV_Q: u32 = 16;
        const EVDEV_KP7: u32 = 71;
        let us = keymap("us");
        assert_eq!(unshifted_char(Some(&us), 0, EVDEV_Q, Keysym::Q), Some('q'));
        assert_eq!(
            unshifted_char(Some(&us), 0, EVDEV_1, Keysym::exclam),
            Some('1')
        );
        assert_eq!(
            unshifted_char(Some(&us), 0, EVDEV_KP7, Keysym::KP_7),
            Some('7')
        );
        let fr = keymap("fr");
        assert_eq!(unshifted_char(Some(&fr), 0, EVDEV_1, Keysym::_1), Some('&'));
        assert_eq!(unshifted_char(None, 0, EVDEV_Q, Keysym::Q), Some('q'));
    }

    #[test]
    fn cursor_blink_alternates_then_stays_solid() {
        let ms = Duration::from_millis;
        assert_eq!(blink_phase(ms(0)), (false, Some(ms(500))));
        assert_eq!(blink_phase(ms(700)), (true, Some(ms(300))));
        assert_eq!(blink_phase(ms(1000)), (false, Some(ms(500))));
        assert_eq!(blink_phase(CURSOR_BLINK_STOP_AFTER), (false, None));
    }
}
