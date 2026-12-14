use std::cell::RefCell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

use calloop::generic::Generic;
use calloop::signals::{Signal, Signals};
use calloop::{EventLoop, Interest, Mode, PostAction};
use calloop_wayland_source::WaylandSource;
use libghostty_vt::{key as vt_key, mouse as vt_mouse};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData};
use smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler;
use smithay_client_toolkit::data_device_manager::data_offer::DataOfferHandler;
use smithay_client_toolkit::data_device_manager::data_source::{CopyPasteSource, DataSourceHandler};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, Keysym, Modifiers, RepeatInfo,
};
use smithay_client_toolkit::seat::pointer::{
    BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, PointerEvent, PointerEventKind, PointerHandler,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_data_device, wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

use crate::config::{Action, Config, KeyCombo, KeyMods};
use crate::font::FontAtlas;
use crate::ipc::IpcServer;
use crate::lua::{KeyHookResult, LiveCommand, LuaHost};
use crate::pty::Pty;
use crate::render::Renderer;
use crate::term::{MouseInput, Term, TermEffect};

const DOUBLE_CLICK_MS: u128 = 350;

pub fn run(mut lua_host: LuaHost, config: Config) -> Result<(), String> {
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
    let xdg_shell = XdgShell::bind(&globals, &qh)
        .map_err(|e| format!("xdg_wm_base unavailable: {e}"))?;
    let seat_state = SeatState::new(&globals, &qh);
    let output_state = OutputState::new(&globals, &qh);
    let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();

    let fractional_scale_manager: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1> =
        globals.bind(&qh, 1..=1, ()).ok();
    let viewporter: Option<wp_viewporter::WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();

    let surface = compositor_state.create_surface(&qh);
    let _fractional_scale = fractional_scale_manager
        .as_ref()
        .map(|m| m.get_fractional_scale(&surface, &qh, ()));
    let viewport = viewporter.as_ref().map(|v| v.get_viewport(&surface, &qh, ()));

    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title(&config.window.title);
    window.set_app_id(&config.window.app_id);

    let scale_factor = 1.0_f64;
    let atlas = FontAtlas::new(&config.font, scale_factor);
    let metrics = atlas.metrics();

    let logical_w = (config.window.cols as u32 * metrics.width + config.window.padding_x * 2).max(64);
    let logical_h = (config.window.rows as u32 * metrics.height + config.window.padding_y * 2).max(64);
    window.set_min_size(Some((metrics.width * 4 + 16, metrics.height * 2 + 16)));
    window.commit();

    // Create Vulkan wgpu surface bound to the native Wayland surface.
    let wl_display_ptr = conn.backend().display_ptr().cast();
    let wl_surface_ptr = window.wl_surface().id().as_ptr().cast();
    let renderer = unsafe { Renderer::new_wayland(wl_display_ptr, wl_surface_ptr, logical_w, logical_h)? };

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

    // Bind per-window cross-process Unix socket (enabled by default; opt-out via forn.ipc.enabled = false).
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

    // Wire `forn.live.screen_text` directly to the live `libghostty-vt` terminal.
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

    // Register Wayland display source.
    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .map_err(|e| format!("failed to insert WaylandSource: {e}"))?;

    // Register PTY master fd directly in the same single-threaded calloop.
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

    // Wake the event loop immediately when a sibling (e.g. `buff`) connects to `$FORN_SOCKET`.
    if let Some(ref srv) = ipc_server
        && let Ok(ipc_fd) = srv.as_fd().try_clone_to_owned()
    {
        let ipc_source = Generic::new(ipc_fd, Interest::READ, Mode::Level);
        let _ = loop_handle.insert_source(ipc_source, |_, _, state: &mut AppState| {
            state.poll_ipc();
            Ok(PostAction::Continue)
        });
    }

    // Register SIGUSR1 for live config reload (`kill -USR1 <pid>`).
    if let Ok(signals) = Signals::new(&[Signal::SIGUSR1]) {
        let _ = loop_handle.insert_source(signals, |ev, _, state: &mut AppState| {
            if ev.signal() == Signal::SIGUSR1 {
                state.reload_config();
            }
        });
    }

    term.borrow_mut().mark_dirty();

    let mut state = AppState {
        registry_state,
        output_state,
        seat_state,
        data_device_manager,
        data_device: None,
        copy_source: None,
        clipboard_text: String::new(),
        window,
        viewport,
        _fractional_scale,
        qh,
        loop_handle: loop_handle.clone(),
        keyboard: None,
        pointer: None,
        modifiers: KeyMods::default(),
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
        last_click_time: None,
        click_count: 0,
        config,
        lua_host,
        atlas,
        term,
        pty,
        ipc_server,
        renderer,
    };

    while !state.should_exit {
        let timeout = if state.ipc_server.as_ref().is_some_and(IpcServer::has_active_clients) {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(16)
        };
        event_loop
            .dispatch(Some(timeout), &mut state)
            .map_err(|e| format!("event loop error: {e}"))?;

        state.poll_ipc();
        state.flush_pty_writes();
        state.process_live_commands();
        state.maybe_render();

        if state.pty.try_wait().is_some() {
            state.should_exit = true;
        }
    }

    Ok(())
}

struct AppState {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    data_device_manager: Option<DataDeviceManagerState>,
    data_device: Option<smithay_client_toolkit::data_device_manager::data_device::DataDevice>,
    copy_source: Option<CopyPasteSource>,
    clipboard_text: String,
    window: Window,
    viewport: Option<wp_viewport::WpViewport>,
    _fractional_scale: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    qh: QueueHandle<Self>,
    loop_handle: calloop::LoopHandle<'static, Self>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    modifiers: KeyMods,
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
    last_click_time: Option<Instant>,
    click_count: u8,
    config: Config,
    lua_host: LuaHost,
    atlas: FontAtlas,
    term: Rc<RefCell<Term>>,
    pty: Pty,
    ipc_server: Option<IpcServer>,
    renderer: Renderer,
}

impl AppState {
    fn physical_size(&self) -> (u32, u32) {
        let w = ((self.logical_w as f64) * self.scale_factor).round().max(1.0) as u32;
        let h = ((self.logical_h as f64) * self.scale_factor).round().max(1.0) as u32;
        (w, h)
    }

    fn scaled_padding(&self) -> (u32, u32) {
        let px = ((self.config.window.padding_x as f64) * self.scale_factor).round() as u32;
        let py = ((self.config.window.padding_y as f64) * self.scale_factor).round() as u32;
        (px, py)
    }

    fn poll_ipc(&mut self) {
        if let Some(ref mut srv) = self.ipc_server {
            let lua = &self.lua_host;
            srv.poll_clients(|verb, args| lua.dispatch_live_call(verb, args));
        }
    }

    fn on_pty_readable(&mut self) {
        let mut buf = [0u8; 32 * 1024];
        loop {
            match self.pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.term.borrow_mut().write_vt(&buf[..n]);
                }
                Err(_) => {
                    self.should_exit = true;
                    break;
                }
            }
        }
        self.drain_term_effects();
    }

    fn flush_pty_writes(&mut self) {
        if self.pty.has_pending_write() {
            let _ = self.pty.flush();
        }
    }

    fn send_to_pty(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = self.pty.write(bytes);
        }
    }

    fn drain_term_effects(&mut self) {
        let effects = self.term.borrow_mut().drain_effects();
        for eff in effects {
            match eff {
                TermEffect::PtyWrite(data) => self.send_to_pty(&data),
                TermEffect::TitleChanged(title) => {
                    self.window.set_title(&title);
                    self.lua_host.update_live_snapshot(|s| s.title = title.clone());
                    self.lua_host.fire_title(&title);
                }
                TermEffect::PwdChanged(pwd) => {
                    self.lua_host.update_live_snapshot(|s| s.cwd = pwd);
                }
                TermEffect::Bell => {
                    self.lua_host.fire_bell();
                }
                TermEffect::ClipboardWrite(text) => {
                    self.set_clipboard(text);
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
                }
                LiveCommand::SendText(text) => {
                    self.send_to_pty(text.as_bytes());
                }
                LiveCommand::ReloadConfig => {
                    self.reload_config();
                }
                LiveCommand::Quit => {
                    self.should_exit = true;
                }
            }
        }
    }

    fn reload_config(&mut self) {
        match self.lua_host.reload() {
            Ok((new_host, new_cfg)) => {
                let term_for_lua = Rc::clone(&self.term);
                new_host.set_screen_reader(Box::new(move |fmt, max_bytes| {
                    term_for_lua
                        .borrow()
                        .screen_text(fmt, max_bytes)
                        .map_err(|e| format!("screen_text failed: {e:?}"))
                }));
                self.lua_host = new_host;
                self.config = new_cfg;
                let mut t = self.term.borrow_mut();
                let _ = t.apply_colors(&self.config.colors);
                t.set_default_cursor(self.config.cursor.style);
                drop(t);
                self.reconfigure_font_and_grid();
            }
            Err(err) => {
                eprintln!("forn: reload failed (keeping previous config):\n{err}");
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
            self.window.wl_surface().set_buffer_scale(int_scale);
        }

        self.renderer.resize(phys_w, phys_h);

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
        let _ = self
            .pty
            .resize(cols, rows, metrics.width as u16, metrics.height as u16);

        if changed {
            self.lua_host.update_live_snapshot(|s| {
                s.cols = cols;
                s.rows = rows;
            });
            self.lua_host.fire_resize(cols, rows, phys_w, phys_h);
        }
    }

    fn maybe_render(&mut self) {
        if !self.configured || self.frame_pending {
            return;
        }
        let Ok(Some(frame)) = self.term.borrow_mut().extract_frame(self.focused) else {
            return;
        };

        let (pad_x, pad_y) = self.scaled_padding();
        if let Err(err) = self.renderer.draw(
            &frame,
            &mut self.atlas,
            &self.config.colors,
            pad_x as f32,
            pad_y as f32,
            self.config.window.opacity,
        ) {
            eprintln!("forn: render error: {err}");
            return;
        }

        // Request next Wayland frame callback for smooth vsync pacing.
        let surf = self.window.wl_surface();
        surf.frame(&self.qh, FrameCallbackData(surf.clone()));
        surf.commit();
        self.frame_pending = true;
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
        let mime = offer
            .with_mime_types(|mimes| {
                ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"]
                    .iter()
                    .find(|m| mimes.iter().any(|avail| avail == *m))
                    .map(|s| s.to_string())
            });
        let Some(mime) = mime else { return };
        if let Ok(mut pipe) = offer.receive(mime) {
            let mut text = String::new();
            if pipe.read_to_string(&mut text).is_ok() && !text.is_empty() {
                let encoded = self.term.borrow().encode_paste(&text);
                self.send_to_pty(&encoded);
            }
        }
    }

    fn execute_action(&mut self, action: Action) {
        match action {
            Action::Copy => {
                let selected = self.term.borrow().selected_text();
                if let Some(text) = selected {
                    self.set_clipboard(text);
                }
            }
            Action::Paste => {
                self.paste_from_clipboard();
            }
            Action::ReloadConfig => {
                self.reload_config();
            }
            Action::Quit => {
                self.should_exit = true;
            }
            Action::FontSizeDelta(delta) => {
                self.config.font.size = (self.config.font.size + delta).clamp(4.0, 96.0);
                self.reconfigure_font_and_grid();
            }
            Action::FontSizeReset => {
                self.config.font.size = crate::config::FontConfig::default().size;
                self.reconfigure_font_and_grid();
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

    fn handle_key(&mut self, event: KeyEvent, action: vt_key::Action) {
        let key_name = keysym_to_name(event.keysym);

        if matches!(action, vt_key::Action::Press | vt_key::Action::Repeat) {
            // 1. Fire `forn.on.key` Lua decision hooks (Rule 5).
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

            // 2. Check keyed user/default bindings (`forn.keys`).
            let combo = KeyCombo {
                mods: self.modifiers,
                key: key_name.clone(),
            };
            if let Some(bound) = self.config.keys.get(&combo).cloned() {
                self.execute_action(bound);
                return;
            }
        }

        // 3. Clear selection and scroll viewport back to bottom on normal key input.
        if matches!(action, vt_key::Action::Press)
            && !self.modifiers.shift
            && !is_modifier_keysym(event.keysym)
        {
            let mut t = self.term.borrow_mut();
            t.clear_selection();
            t.scroll_bottom();
        }

        // 4. Encode via libghostty-vt KeyEncoder and write to PTY.
        let vt_k = keysym_to_vt_key(event.keysym);
        let unshifted = event.keysym.key_char();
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
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        self.frame_pending = false;
        self.maybe_render();
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl WindowHandler for AppState {
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _window: &Window) {
        self.should_exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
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

impl OutputHandler for AppState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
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
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(ptr) = self.seat_state.get_pointer(qh, &seat)
        {
            self.pointer = Some(ptr);
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(kbd) = self.keyboard.take()
        {
            kbd.release();
        }
        if capability == Capability::Pointer
            && let Some(ptr) = self.pointer.take()
        {
            ptr.release();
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
        _layout: u32,
    ) {
        self.last_serial = serial;
        self.modifiers = KeyMods {
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            shift: modifiers.shift,
            super_key: modifiers.logo,
        };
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
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        let (phys_w, phys_h) = self.physical_size();
        let (pad_x, pad_y) = self.scaled_padding();

        for ev in events {
            self.pointer_x = ev.position.0;
            self.pointer_y = ev.position.1;
            let px = (self.pointer_x * self.scale_factor) as f32;
            let py = (self.pointer_y * self.scale_factor) as f32;
            let any_pressed = self.left_pressed || self.middle_pressed || self.right_pressed;

            match ev.kind {
                PointerEventKind::Motion { .. } => {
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
                    } else if self.left_pressed {
                        let (col, row) = self.pixel_to_cell(self.pointer_x, self.pointer_y);
                        self.term.borrow_mut().update_selection(col, row);
                    }
                }
                PointerEventKind::Press { button, serial, .. } => {
                    self.last_serial = serial;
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
                        let mut t = self.term.borrow_mut();
                        match self.click_count {
                            1 => t.begin_selection(col, row),
                            2 => t.select_word_at(col, row),
                            _ => t.select_line_at(col, row),
                        }
                    } else if button == BTN_MIDDLE {
                        self.paste_from_clipboard();
                    }
                }
                PointerEventKind::Release { button, serial, .. } => {
                    self.last_serial = serial;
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
                    let tracking = self.term.borrow().mouse_tracking_enabled();
                    if tracking && !self.modifiers.shift {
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
                            any_button_pressed: self.left_pressed
                                || self.middle_pressed
                                || self.right_pressed,
                        });
                        self.send_to_pty(&bytes);
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let steps = if vertical.discrete != 0 {
                        vertical.discrete
                    } else if vertical.absolute.abs() > 0.1 {
                        if vertical.absolute > 0.0 { 1 } else { -1 }
                    } else {
                        0
                    };
                    if steps != 0 {
                        let tracking = self.term.borrow().mouse_tracking_enabled();
                        if tracking && !self.modifiers.shift {
                            let btn = if steps < 0 {
                                vt_mouse::Button::Four
                            } else {
                                vt_mouse::Button::Five
                            };
                            for _ in 0..steps.unsigned_abs() {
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
                        } else {
                            self.term.borrow_mut().scroll_delta((steps as isize) * 3);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

impl DataDeviceHandler for AppState {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice, _: f64, _: f64, _: &wl_surface::WlSurface) {}
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice) {}
    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice, _: f64, _: f64) {}
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice) {}
    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice) {}
}

impl DataOfferHandler for AppState {
    fn source_actions(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer, _: wl_data_device_manager::DndAction) {}
    fn selected_action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer, _: wl_data_device_manager::DndAction) {}
}

impl DataSourceHandler for AppState {
    fn accept_mime(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_source::WlDataSource, _: Option<String>) {}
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
    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_source::WlDataSource) {
        self.copy_source = None;
    }
    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_source::WlDataSource) {}
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_source::WlDataSource) {}
    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_source::WlDataSource, _: wl_data_device_manager::DndAction) {}
}

use wayland_client::protocol::wl_data_device_manager;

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
