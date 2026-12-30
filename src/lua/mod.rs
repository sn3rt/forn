pub mod runtimepath;

use std::cell::RefCell;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use mlua::chunk::ChunkMode;
use mlua::{Function, Lua, MultiValue, Table, UserData, UserDataMethods, Value};
use serde_json::Value as JsonValue;

use crate::config::{
    Action, ColorConfig, Config, CursorShape, DropPickerMode, KeyCombo, KeyMods, LayerAnchor,
    LayerConfig, Rgb, SymbolMapRule,
};
use crate::ipc::{MAX_JSON_DEPTH, REMOTE_VERBS, check_json_depth};
use crate::term::ScreenFormat;
use runtimepath::{RuntimePath, default_builtin_runtime, default_config_dir};

/// Plain-Lua client stub shipped by `forn lua-api` and the `client` live verb.
pub const CLIENT_LUA_SRC: &str = include_str!("forn.lua");

pub type ScreenTextFn = Box<dyn Fn(ScreenFormat, usize) -> Result<String, String>>;

/// Read-only snapshot of live terminal state exposed through `forn.live`.
/// Designed so the cross-process Unix socket server dispatches directly
/// into `forn.live.<verb>` without duplicating any schema or encoder.
#[derive(Debug, Clone)]
pub struct LiveSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub title: String,
    pub cwd: String,
    pub opacity: f32,
    pub font_size: f32,
    pub colors: ColorConfig,
}

impl LiveSnapshot {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            cols: cfg.window.cols,
            rows: cfg.window.rows,
            title: cfg.window.title.clone(),
            cwd: String::new(),
            opacity: cfg.window.opacity,
            font_size: cfg.font.size,
            colors: cfg.colors.clone(),
        }
    }
}

/// Mutations requested by Lua handlers or `forn.live.*` calls, drained by the
/// main Wayland/calloop event loop after each Lua invocation.
#[derive(Debug, Clone)]
pub enum LiveCommand {
    SetColors(ColorConfig),
    SetOpacity(f32),
    SetFontSize(f32),
    SendText(String),
    ReloadConfig,
    Quit,
}

/// Outcome of firing `forn.on.key` / `forn.on.drop` decision handlers (Rule 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyHookResult {
    PassThrough,
    Consumed,
    SendText(String),
}

/// Embedded Lua 5.4 host for `forn`.
///
/// Follows the registration-style API convention:
/// - `package.loaded["forn"]` is parked before `init.lua` runs.
/// - Settings are assigned onto `forn.*`; missing keys mean unset.
/// - Behaviour is registered via keyed `forn.keys[combo]` / `forn.key(...)`
///   and repeatable `forn.on.<event>(fn)`.
/// - `init.lua` returns nothing; load-time errors are fatal with file+line.
/// - Plugins under `runtimepath` load as source text only (`ChunkMode::Text`);
///   plugin and handler raises are caught via `pcall`, reported, and survived.
pub struct LuaHost {
    lua: Lua,
    config_path: Option<PathBuf>,
    config_dir: PathBuf,
    no_plugins: bool,
    live_state: Rc<RefCell<LiveSnapshot>>,
    live_commands: Rc<RefCell<Vec<LiveCommand>>>,
    screen_reader: Rc<RefCell<Option<ScreenTextFn>>>,
    socket_path: Option<PathBuf>,
}

impl LuaHost {
    /// Load configuration from `explicit_config` (or `<config_dir>/init.lua` if present)
    /// and source `runtimepath` plugins unless `no_plugins` is true.
    pub fn load(
        explicit_config: Option<&Path>,
        no_plugins: bool,
    ) -> Result<(Self, Config), String> {
        Self::load_with_policy(explicit_config, no_plugins, false)
    }

    pub fn load_with_policy(
        explicit_config: Option<&Path>,
        no_plugins: bool,
        strict_plugins: bool,
    ) -> Result<(Self, Config), String> {
        let (config_dir, config_path) = match explicit_config {
            Some(p) => {
                let dir = p
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(default_config_dir);
                (dir, Some(p.to_path_buf()))
            }
            None => {
                let dir = default_config_dir();
                let init = dir.join("init.lua");
                let path = init.is_file().then_some(init);
                (dir, path)
            }
        };

        let lua = Lua::new();
        let default_cfg = Config::default();
        let live_state = Rc::new(RefCell::new(LiveSnapshot::from_config(&default_cfg)));
        let live_commands = Rc::new(RefCell::new(Vec::new()));
        let screen_reader: Rc<RefCell<Option<ScreenTextFn>>> = Rc::new(RefCell::new(None));
        let next_callback_id = Rc::new(RefCell::new(1u64));

        // 1. Discover runtimepath and wire `lua/` into `package.path`.
        let builtin = default_builtin_runtime();
        let rtp = RuntimePath::discover(&config_dir, builtin.as_deref());
        let extra_path = rtp.lua_package_path();
        if !extra_path.is_empty() {
            let package: Table = lua.globals().get("package").map_err(fmt_err)?;
            let current: String = package.get("path").unwrap_or_default();
            let merged = if current.is_empty() {
                extra_path
            } else {
                format!("{extra_path};{current}")
            };
            package.set("path", merged).map_err(fmt_err)?;
        }

        // 2. Build the `forn` module table and park it in `package.loaded["forn"]`
        //    before any user chunk runs.
        build_forn_module(
            &lua,
            &live_state,
            &live_commands,
            &screen_reader,
            &next_callback_id,
        )
        .map_err(fmt_err)?;

        // 3. Execute init.lua (if present). Fatal on raise, names file:line,
        //    loaded as text only, return value discarded.
        if let Some(ref path) = config_path {
            let source = fs::read_to_string(path)
                .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
            let chunk_name = format!("@{}", path.display());
            lua.load(&source)
                .set_name(&chunk_name)
                .set_mode(ChunkMode::Text)
                .exec()
                .map_err(|e| format!("config error in '{}':\n{e}", path.display()))?;
        }

        // 4. Discover and run plugins in runtimepath order (unless --noplugin).
        //    Loaded strictly as text; a plugin raise is reported and survived.
        if !no_plugins {
            for plugin in rtp.plugin_files() {
                match fs::read_to_string(&plugin) {
                    Ok(src) => {
                        let chunk_name = format!("@{}", plugin.display());
                        if let Err(err) = lua
                            .load(&src)
                            .set_name(&chunk_name)
                            .set_mode(ChunkMode::Text)
                            .exec()
                        {
                            if strict_plugins {
                                return Err(format!(
                                    "plugin '{}' failed to load: {err}",
                                    plugin.display()
                                ));
                            }
                            eprintln!(
                                "forn: plugin '{}' failed to load (continuing):\n{err}",
                                plugin.display()
                            );
                        }
                    }
                    Err(err) => {
                        if strict_plugins {
                            return Err(format!(
                                "failed to read plugin '{}': {err}",
                                plugin.display()
                            ));
                        }
                        eprintln!(
                            "forn: failed to read plugin '{}' (continuing): {err}",
                            plugin.display()
                        );
                    }
                }
            }
        }

        // 5. Extract settings and registered bindings off the parked `forn` module table.
        let config = extract_config(&lua)?;
        *live_state.borrow_mut() = LiveSnapshot::from_config(&config);

        Ok((
            Self {
                lua,
                config_path,
                config_dir,
                no_plugins,
                live_state,
                live_commands,
                screen_reader,
                socket_path: None,
            },
            config,
        ))
    }

    /// Reload into a clean Lua VM so plugins and list-form handlers are never duplicated.
    pub fn reload(&self) -> Result<(Self, Config), String> {
        let explicit = self.config_path.as_deref();
        let (mut host, cfg) = Self::load(explicit, self.no_plugins)?;
        if let Some(ref sock) = self.socket_path {
            host.set_socket_path(sock);
        }
        let current = self.live_state.borrow();
        host.update_live_snapshot(|s| {
            s.title.clone_from(&current.title);
            s.cwd.clone_from(&current.cwd);
            s.cols = current.cols;
            s.rows = current.rows;
        });
        // The caller fires reload after attaching the reader and resizing the grid.
        Ok((host, cfg))
    }

    pub fn set_screen_reader(&self, reader: ScreenTextFn) {
        *self.screen_reader.borrow_mut() = Some(reader);
    }

    pub fn set_socket_path(&mut self, path: &Path) {
        self.socket_path = Some(path.to_path_buf());
        if let Ok(forn) = self.forn_table() {
            let _ = forn.set("_socket_path", path.to_string_lossy().as_ref());
        }
    }

    /// Dispatch a remote cross-process call directly into `forn.live[verb]`
    /// (single definition shared between local Lua and remote Unix socket).
    pub fn dispatch_live_call(
        &self,
        verb: &str,
        args: &[JsonValue],
    ) -> Result<Vec<JsonValue>, String> {
        if !REMOTE_VERBS.contains(&verb) {
            return Err(format!("no such call: {verb}"));
        }
        let forn = self.forn_table().map_err(fmt_err)?;
        let live: Table = forn.get("live").map_err(fmt_err)?;
        let func: Function = live
            .get(verb)
            .map_err(|_| format!("no such call: {verb}"))?;

        let mut lua_args = MultiValue::new();
        for arg in args {
            check_json_depth(arg, 0)?;
            lua_args.push_back(json_to_lua(&self.lua, arg, 0).map_err(fmt_err)?);
        }

        let ret: MultiValue = func.call(lua_args).map_err(fmt_err)?;
        let mut out = Vec::with_capacity(ret.len());
        for val in ret {
            out.push(lua_to_json(val, 0)?);
        }
        Ok(out)
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn update_live_snapshot(&self, update: impl FnOnce(&mut LiveSnapshot)) {
        update(&mut self.live_state.borrow_mut());
    }

    pub fn drain_live_commands(&self) -> Vec<LiveCommand> {
        std::mem::take(&mut *self.live_commands.borrow_mut())
    }

    /// Invoke a named Lua keybinding callback registered via `forn.keys[combo] = fn`.
    pub fn invoke_key_callback(&self, id: &str) {
        let Ok(forn) = self.forn_table() else { return };
        let Ok(callbacks) = forn.get::<Table>("_callbacks") else {
            return;
        };
        let Ok(func) = callbacks.get::<Function>(id) else {
            return;
        };
        let Ok(live) = forn.get::<Table>("live") else {
            return;
        };
        if let Err(err) = func.call::<()>(live) {
            eprintln!("forn: keybinding callback '{id}' error:\n{err}");
        }
    }

    /// Fire `forn.on.title` side-effect handlers (reuses one event table across all handlers).
    pub fn fire_title(&self, title: &str) {
        let Ok(ev) = self.lua.create_table() else {
            return;
        };
        let _ = ev.set("title", title);
        self.fire_side_effect("title", ev);
    }

    /// Fire `forn.on.bell` side-effect handlers.
    pub fn fire_bell(&self) {
        let Ok(ev) = self.lua.create_table() else {
            return;
        };
        self.fire_side_effect("bell", ev);
    }

    /// Fire `forn.on.resize` side-effect handlers.
    pub fn fire_resize(&self, cols: u16, rows: u16, width: u32, height: u32) {
        let Ok(ev) = self.lua.create_table() else {
            return;
        };
        let _ = ev.set("cols", cols);
        let _ = ev.set("rows", rows);
        let _ = ev.set("width", width);
        let _ = ev.set("height", height);
        self.fire_side_effect("resize", ev);
    }

    /// Fire `forn.on.reload` side-effect handlers.
    pub fn fire_reload(&self) {
        let Ok(ev) = self.lua.create_table() else {
            return;
        };
        self.fire_side_effect("reload", ev);
    }

    /// Fire `forn.on.color_scheme` side-effect handlers (`ev.mode = "dark" | "light"`).
    pub fn fire_color_scheme(&self, mode: &str) {
        let Ok(ev) = self.lua.create_table() else {
            return;
        };
        let _ = ev.set("mode", mode);
        self.fire_side_effect("color_scheme", ev);
    }

    /// Fire `forn.on.notify` decision handlers (`ev = { title, body, focused }`).
    /// Returns `true` if a Lua handler consumed/handled the notification (suppressing default `notify-send`).
    pub fn fire_notify(&self, title: &str, body: &str, focused: bool) -> bool {
        let Ok(handlers) = self.event_list("notify") else {
            return false;
        };
        if handlers.raw_len() == 0 {
            return false;
        }
        let Ok(ev) = self.lua.create_table() else {
            return false;
        };
        let _ = ev.set("title", title);
        let _ = ev.set("body", body);
        let _ = ev.set("focused", focused);

        for i in 1..=handlers.raw_len() {
            let Ok(func) = handlers.raw_get::<Function>(i) else {
                continue;
            };
            match func.call::<Value>(ev.clone()) {
                Ok(Value::Boolean(true)) => return true,
                Ok(Value::Table(tbl))
                    if tbl.get::<Option<bool>>("handled").ok().flatten() == Some(true) =>
                {
                    return true;
                }
                Ok(_) => {}
                Err(err) => eprintln!("forn: on.notify handler #{i} error:\n{err}"),
            }
        }
        false
    }

    /// Fire `forn.on.drop` decision handlers
    /// (`ev = { paths = {...}, alt_screen = bool, cwd = "...", ctrl/shift/alt/super = bool }`).
    pub fn fire_drop(&self, paths: &[String], alt_screen: bool, mods: KeyMods) -> KeyHookResult {
        let Ok(handlers) = self.event_list("drop") else {
            return KeyHookResult::PassThrough;
        };
        if handlers.raw_len() == 0 {
            return KeyHookResult::PassThrough;
        }
        let Ok(ev) = self.lua.create_table() else {
            return KeyHookResult::PassThrough;
        };
        let Ok(tbl_paths) = self.lua.create_table() else {
            return KeyHookResult::PassThrough;
        };
        for (i, p) in paths.iter().enumerate() {
            let _ = tbl_paths.raw_set(i + 1, p.as_str());
        }
        let cwd = self.live_state.borrow().cwd.clone();
        let _ = ev.set("paths", tbl_paths);
        let _ = ev.set("alt_screen", alt_screen);
        let _ = ev.set("cwd", cwd);
        let _ = ev.set("ctrl", mods.ctrl);
        let _ = ev.set("shift", mods.shift);
        let _ = ev.set("alt", mods.alt);
        let _ = ev.set("super", mods.super_key);

        for i in 1..=handlers.raw_len() {
            let Ok(func) = handlers.raw_get::<Function>(i) else {
                continue;
            };
            match func.call::<Value>(ev.clone()) {
                Ok(Value::Nil) | Ok(Value::Boolean(false)) => continue,
                Ok(Value::Boolean(true)) => return KeyHookResult::Consumed,
                Ok(Value::Table(tbl)) => {
                    if let Ok(Some(send)) = tbl.get::<Option<String>>("send") {
                        return KeyHookResult::SendText(send);
                    }
                    if tbl.get::<Option<bool>>("handled").ok().flatten() == Some(true) {
                        return KeyHookResult::Consumed;
                    }
                }
                Ok(_) => {}
                Err(err) => eprintln!("forn: on.drop handler #{i} error:\n{err}"),
            }
        }
        KeyHookResult::PassThrough
    }

    /// Fire `forn.on.key` decision handlers (Rule 5):
    /// - `nil` / `false` => not mine, carry on
    /// - `true` or `{ handled = true }` => consumed
    /// - `{ send = "..." }` => consume and send bytes to PTY
    pub fn fire_key(&self, key: &str, mods: KeyMods, text: Option<&str>) -> KeyHookResult {
        let Ok(handlers) = self.event_list("key") else {
            return KeyHookResult::PassThrough;
        };
        if handlers.raw_len() == 0 {
            return KeyHookResult::PassThrough;
        }
        let Ok(ev) = self.lua.create_table() else {
            return KeyHookResult::PassThrough;
        };
        let _ = ev.set("key", key);
        let _ = ev.set("ctrl", mods.ctrl);
        let _ = ev.set("alt", mods.alt);
        let _ = ev.set("shift", mods.shift);
        let _ = ev.set("super", mods.super_key);
        if let Some(t) = text {
            let _ = ev.set("text", t);
        }

        for i in 1..=handlers.raw_len() {
            let Ok(func) = handlers.raw_get::<Function>(i) else {
                continue;
            };
            match func.call::<Value>(ev.clone()) {
                Ok(Value::Nil) | Ok(Value::Boolean(false)) => continue,
                Ok(Value::Boolean(true)) => return KeyHookResult::Consumed,
                Ok(Value::Table(tbl)) => {
                    if let Ok(Some(send)) = tbl.get::<Option<String>>("send") {
                        return KeyHookResult::SendText(send);
                    }
                    if tbl.get::<Option<bool>>("handled").ok().flatten() == Some(true) {
                        return KeyHookResult::Consumed;
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    eprintln!("forn: on.key handler #{i} error:\n{err}");
                }
            }
        }
        KeyHookResult::PassThrough
    }

    fn forn_table(&self) -> mlua::Result<Table> {
        let loaded: Table = self.lua.globals().get::<Table>("package")?.get("loaded")?;
        loaded.get("forn")
    }

    fn event_list(&self, name: &str) -> mlua::Result<Table> {
        let forn = self.forn_table()?;
        let handlers: Table = forn.get("_handlers")?;
        handlers.get(name)
    }

    fn fire_side_effect(&self, event: &str, ev: Table) {
        let Ok(list) = self.event_list(event) else {
            return;
        };
        for i in 1..=list.raw_len() {
            let Ok(func) = list.raw_get::<Function>(i) else {
                continue;
            };
            if let Err(err) = func.call::<()>(ev.clone()) {
                eprintln!("forn: on.{event} handler #{i} error:\n{err}");
            }
        }
    }

    #[allow(dead_code)]
    pub fn lua(&self) -> &Lua {
        &self.lua
    }
}

fn fmt_err(e: mlua::Error) -> String {
    e.to_string()
}

fn build_forn_module(
    lua: &Lua,
    live_state: &Rc<RefCell<LiveSnapshot>>,
    live_commands: &Rc<RefCell<Vec<LiveCommand>>>,
    screen_reader: &Rc<RefCell<Option<ScreenTextFn>>>,
    next_callback_id: &Rc<RefCell<u64>>,
) -> mlua::Result<()> {
    let forn = lua.create_table()?;
    let keys = lua.create_table()?;
    let callbacks = lua.create_table()?;
    let handlers = lua.create_table()?;
    let on = lua.create_table()?;

    // Repeatable list-form event registrars: `forn.on.<noun>(fn)`
    for event in [
        "title",
        "bell",
        "resize",
        "reload",
        "key",
        "drop",
        "notify",
        "color_scheme",
    ] {
        let list = lua.create_table()?;
        handlers.set(event, list.clone())?;
        let registrar = lua.create_function(move |_, func: Function| {
            let next = list.raw_len() + 1;
            list.raw_set(next, func)?;
            Ok(())
        })?;
        on.set(event, registrar)?;
    }

    // `forn.action.*` descriptors
    let action = lua.create_table()?;
    for kind in [
        "copy",
        "paste",
        "reload",
        "quit",
        "font_reset",
        "scroll_page_up",
        "scroll_page_down",
        "scroll_bottom",
        "search",
        "jump_prev_prompt",
        "jump_next_prompt",
        "copy_last_output",
        "open_scrollback",
        "hint_mode",
        "help",
    ] {
        let kind_owned = kind.to_string();
        action.set(
            kind,
            lua.create_function(move |lua, ()| {
                let t = lua.create_table()?;
                t.set("__forn_action", kind_owned.as_str())?;
                Ok(t)
            })?,
        )?;
    }
    action.set(
        "font_size",
        lua.create_function(|lua, delta: f32| {
            let t = lua.create_table()?;
            t.set("__forn_action", "font_size")?;
            t.set("delta", delta)?;
            Ok(t)
        })?,
    )?;
    action.set(
        "scroll_lines",
        lua.create_function(|lua, lines: isize| {
            let t = lua.create_table()?;
            t.set("__forn_action", "scroll_lines")?;
            t.set("lines", lines)?;
            Ok(t)
        })?,
    )?;
    action.set(
        "send_text",
        lua.create_function(|lua, text: String| {
            let t = lua.create_table()?;
            t.set("__forn_action", "send_text")?;
            t.set("text", text)?;
            Ok(t)
        })?,
    )?;

    // `forn.key(combo, action)` convenience wrapper over keyed `forn.keys[combo]`.
    // Accepts either a string (`"ctrl+shift+c"`) or an array (`{ "ctrl", "shift", "c" }`).
    let keys_ref = keys.clone();
    let callbacks_ref = callbacks.clone();
    let cb_counter = Rc::clone(next_callback_id);
    let key_fn = lua.create_function(move |lua, (combo, target): (Value, Value)| {
        let spec = match combo {
            Value::String(s) => s.to_str()?.to_string(),
            Value::Table(arr) => {
                let mut parts = Vec::new();
                for i in 1..=arr.raw_len() {
                    let item: String = arr.raw_get(i)?;
                    parts.push(item);
                }
                parts.join("+")
            }
            _ => {
                return Err(mlua::Error::RuntimeError(
                    "forn.key expects a string or list of key parts".to_string(),
                ));
            }
        };
        let stored = store_binding_value(lua, &callbacks_ref, &cb_counter, target)?;
        keys_ref.set(spec, stored)?;
        Ok(())
    })?;

    // `forn.live` — local live query/control surface (also the remote socket dispatch table).
    let live = build_live_table(lua, live_state, live_commands, screen_reader)?;
    let stream = build_stream_table(lua)?;
    let fs_tbl = build_fs_table(lua)?;

    forn.set("keys", keys)?;
    forn.set("key", key_fn)?;
    forn.set("action", action)?;
    forn.set("on", on)?;
    forn.set("live", live)?;
    forn.set("stream", stream)?;
    forn.set("fs", fs_tbl)?;
    forn.set("security", lua.create_table()?)?;
    forn.set("selection", lua.create_table()?)?;
    let anims = lua.create_table()?;
    anims.set("cursor", lua.create_table()?)?;
    forn.set("animations", anims)?;
    forn.set("_handlers", handlers)?;
    forn.set("_callbacks", callbacks)?;

    // Park `forn` in `package.loaded["forn"]` so `require("forn")` never touches disk.
    let package: Table = lua.globals().get("package")?;
    let loaded: Table = package.get("loaded")?;
    loaded.set("forn", forn)?;
    Ok(())
}

struct StreamHandle(RefCell<Option<UnixStream>>);

impl UserData for StreamHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("send", |_, this, bytes: mlua::LuaString| {
            let mut guard = this.0.borrow_mut();
            let Some(ref mut stream) = *guard else {
                return Ok((false, Some("stream closed".to_string())));
            };
            match stream
                .write_all(&bytes.as_bytes())
                .and_then(|_| stream.flush())
            {
                Ok(()) => Ok((true, None)),
                Err(e) => Ok((false, Some(e.to_string()))),
            }
        });
        methods.add_method("recv", |lua, this, n: usize| {
            let mut guard = this.0.borrow_mut();
            let Some(ref mut stream) = *guard else {
                return Ok((Value::Nil, Some("stream closed".to_string())));
            };
            let cap = n.clamp(1, 1024 * 1024);
            let mut buf = vec![0u8; cap];
            match stream.read(&mut buf) {
                Ok(read) => {
                    let s = lua.create_string(&buf[..read])?;
                    Ok((Value::String(s), None))
                }
                Err(e) => Ok((Value::Nil, Some(e.to_string()))),
            }
        });
        methods.add_method("close", |_, this, ()| {
            *this.0.borrow_mut() = None;
            Ok(true)
        });
    }
}

fn build_stream_table(lua: &Lua) -> mlua::Result<Table> {
    let stream = lua.create_table()?;
    stream.set(
        "connect",
        lua.create_function(|lua, (path, timeout_ms): (String, Option<u64>)| {
            let timeout = Duration::from_millis(timeout_ms.unwrap_or(1000).clamp(10, 30_000));
            match UnixStream::connect(&path) {
                Ok(s) => {
                    let _ = s.set_read_timeout(Some(timeout));
                    let _ = s.set_write_timeout(Some(timeout));
                    let ud = lua.create_userdata(StreamHandle(RefCell::new(Some(s))))?;
                    Ok((Value::UserData(ud), Value::Nil))
                }
                Err(e) => Ok((Value::Nil, Value::String(lua.create_string(e.to_string())?))),
            }
        })?,
    )?;
    Ok(stream)
}

fn build_fs_table(lua: &Lua) -> mlua::Result<Table> {
    let tbl = lua.create_table()?;
    tbl.set(
        "ls",
        lua.create_function(|lua, dir: String| {
            let out = lua.create_table()?;
            if let Ok(rd) = fs::read_dir(dir) {
                let mut names: Vec<String> = rd
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                for (i, name) in names.into_iter().enumerate() {
                    out.raw_set(i + 1, name)?;
                }
            }
            Ok(out)
        })?,
    )?;
    tbl.set(
        "read",
        lua.create_function(|lua, path: String| match fs::read_to_string(path) {
            Ok(s) => Ok(Value::String(lua.create_string(s)?)),
            Err(_) => Ok(Value::Nil),
        })?,
    )?;
    Ok(tbl)
}

fn store_binding_value(
    lua: &Lua,
    callbacks: &Table,
    counter: &Rc<RefCell<u64>>,
    target: Value,
) -> mlua::Result<Value> {
    if let Value::Function(func) = target {
        let mut id_num = counter.borrow_mut();
        let id = format!("cb_{}", *id_num);
        *id_num += 1;
        callbacks.set(id.as_str(), func)?;
        let marker = lua.create_table()?;
        marker.set("__forn_action", "callback")?;
        marker.set("id", id)?;
        Ok(Value::Table(marker))
    } else {
        Ok(target)
    }
}

fn build_live_table(
    lua: &Lua,
    live_state: &Rc<RefCell<LiveSnapshot>>,
    live_commands: &Rc<RefCell<Vec<LiveCommand>>>,
    screen_reader: &Rc<RefCell<Option<ScreenTextFn>>>,
) -> mlua::Result<Table> {
    let live = lua.create_table()?;

    let reader = Rc::clone(screen_reader);
    live.set(
        "screen_text",
        lua.create_function(move |_, opts: Option<Table>| {
            let mut format = ScreenFormat::Vt;
            let mut max_bytes = 1_048_576usize;
            if let Some(tbl) = opts {
                if let Some(fmt_str) = tbl.get::<Option<String>>("format")? {
                    format = match fmt_str.to_ascii_lowercase().as_str() {
                        "vt" | "ansi" => ScreenFormat::Vt,
                        "plain" | "text" => ScreenFormat::Plain,
                        other => {
                            return Err(mlua::Error::RuntimeError(format!(
                                "invalid screen_text format '{other}' (expected 'vt' or 'plain')"
                            )));
                        }
                    };
                }
                if let Some(mb) = tbl.get::<Option<usize>>("max_bytes")? {
                    max_bytes = mb.min(4 * 1024 * 1024);
                }
            }
            let guard = reader.borrow();
            let Some(ref f) = *guard else {
                return Ok(String::new());
            };
            f(format, max_bytes).map_err(mlua::Error::RuntimeError)
        })?,
    )?;

    let st = Rc::clone(live_state);
    live.set(
        "window",
        lua.create_function(move |lua, ()| {
            let s = st.borrow();
            let t = lua.create_table()?;
            t.set("cols", s.cols)?;
            t.set("rows", s.rows)?;
            t.set("title", s.title.as_str())?;
            t.set("cwd", s.cwd.as_str())?;
            t.set("opacity", s.opacity)?;
            t.set("font_size", s.font_size)?;
            Ok(t)
        })?,
    )?;

    let st = Rc::clone(live_state);
    live.set(
        "title",
        lua.create_function(move |_, ()| Ok(st.borrow().title.clone()))?,
    )?;

    let st = Rc::clone(live_state);
    live.set(
        "cwd",
        lua.create_function(move |_, ()| Ok(st.borrow().cwd.clone()))?,
    )?;

    let st = Rc::clone(live_state);
    live.set(
        "colors",
        lua.create_function(move |lua, ()| {
            let s = st.borrow();
            let t = lua.create_table()?;
            t.set("foreground", s.colors.foreground.to_hex())?;
            t.set("background", s.colors.background.to_hex())?;
            t.set("cursor", s.colors.cursor.to_hex())?;
            t.set("cursor_text", s.colors.cursor_text.to_hex())?;
            t.set("selection_bg", s.colors.selection_bg.to_hex())?;
            let pal = lua.create_table()?;
            for (i, c) in s.colors.palette.iter().enumerate() {
                pal.set(i, c.to_hex())?;
            }
            t.set("palette", pal)?;
            Ok(t)
        })?,
    )?;

    let st = Rc::clone(live_state);
    let cmds = Rc::clone(live_commands);
    live.set(
        "set_colors",
        lua.create_function(move |_, tbl: Table| {
            let mut next = st.borrow().colors.clone();
            apply_colors_table(&tbl, &mut next).map_err(mlua::Error::RuntimeError)?;
            cmds.borrow_mut().push(LiveCommand::SetColors(next));
            Ok(true)
        })?,
    )?;

    let cmds = Rc::clone(live_commands);
    live.set(
        "set_opacity",
        lua.create_function(move |_, opacity: f32| {
            let clamped = opacity.clamp(0.05, 1.0);
            cmds.borrow_mut().push(LiveCommand::SetOpacity(clamped));
            Ok(clamped)
        })?,
    )?;

    let cmds = Rc::clone(live_commands);
    live.set(
        "set_font_size",
        lua.create_function(move |_, size: f32| {
            let clamped = size.clamp(4.0, 96.0);
            cmds.borrow_mut().push(LiveCommand::SetFontSize(clamped));
            Ok(clamped)
        })?,
    )?;

    let cmds = Rc::clone(live_commands);
    live.set(
        "send_text",
        lua.create_function(move |_, text: String| {
            cmds.borrow_mut().push(LiveCommand::SendText(text));
            Ok(true)
        })?,
    )?;

    let cmds = Rc::clone(live_commands);
    live.set(
        "reload",
        lua.create_function(move |_, ()| {
            cmds.borrow_mut().push(LiveCommand::ReloadConfig);
            Ok(true)
        })?,
    )?;

    let cmds = Rc::clone(live_commands);
    live.set(
        "quit",
        lua.create_function(move |_, ()| {
            cmds.borrow_mut().push(LiveCommand::Quit);
            Ok(true)
        })?,
    )?;

    // Ship `client()` and `verbs()` from version 1 so sibling tools can fetch
    // the plain-Lua client library and introspect the exposed surface.
    live.set("client", lua.create_function(|_, ()| Ok(CLIENT_LUA_SRC))?)?;
    live.set(
        "verbs",
        lua.create_function(|lua, ()| {
            let t = lua.create_table()?;
            for (i, v) in REMOTE_VERBS.iter().enumerate() {
                t.set(i + 1, *v)?;
            }
            Ok(t)
        })?,
    )?;

    Ok(live)
}

fn json_to_lua(lua: &Lua, val: &JsonValue, depth: usize) -> mlua::Result<Value> {
    if depth > MAX_JSON_DEPTH {
        return Err(mlua::Error::RuntimeError(
            "JSON nesting depth exceeded".to_string(),
        ));
    }
    match val {
        JsonValue::Null => Ok(Value::Nil),
        JsonValue::Bool(b) => Ok(Value::Boolean(*b)),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Integer(i))
            } else {
                Ok(Value::Number(n.as_f64().unwrap_or(0.0)))
            }
        }
        JsonValue::String(s) => Ok(Value::String(lua.create_string(s)?)),
        JsonValue::Array(arr) => {
            let t = lua.create_table()?;
            for (i, item) in arr.iter().enumerate() {
                t.raw_set(i + 1, json_to_lua(lua, item, depth + 1)?)?;
            }
            Ok(Value::Table(t))
        }
        JsonValue::Object(map) => {
            let t = lua.create_table()?;
            for (k, v) in map {
                t.set(k.as_str(), json_to_lua(lua, v, depth + 1)?)?;
            }
            Ok(Value::Table(t))
        }
    }
}

fn lua_to_json(val: Value, depth: usize) -> Result<JsonValue, String> {
    if depth > MAX_JSON_DEPTH {
        return Err("Lua value nested too deeply to encode".to_string());
    }
    match val {
        Value::Nil => Ok(JsonValue::Null),
        Value::Boolean(b) => Ok(JsonValue::Bool(b)),
        Value::Integer(i) => Ok(JsonValue::Number(i.into())),
        Value::Number(n) => serde_json::Number::from_f64(n)
            .map(JsonValue::Number)
            .ok_or_else(|| "cannot encode NaN or infinite float".to_string()),
        Value::String(s) => Ok(JsonValue::String(
            s.to_str()
                .map(|x| x.to_string())
                .unwrap_or_else(|_| String::from_utf8_lossy(&s.as_bytes()).into_owned()),
        )),
        Value::Table(tbl) => {
            let seq_len = tbl.raw_len();
            let mut total_keys = 0usize;
            for _ in tbl.pairs::<Value, Value>() {
                total_keys += 1;
            }
            if seq_len > 0 && seq_len == total_keys {
                let mut arr = Vec::with_capacity(seq_len);
                for i in 1..=seq_len {
                    let v: Value = tbl.raw_get(i).map_err(fmt_err)?;
                    arr.push(lua_to_json(v, depth + 1)?);
                }
                Ok(JsonValue::Array(arr))
            } else {
                let mut map = serde_json::Map::new();
                for pair in tbl.pairs::<Value, Value>() {
                    let (k, v) = pair.map_err(fmt_err)?;
                    let key = match k {
                        Value::String(s) => s.to_str().map(|x| x.to_string()).map_err(fmt_err)?,
                        Value::Integer(i) => i.to_string(),
                        _ => continue,
                    };
                    map.insert(key, lua_to_json(v, depth + 1)?);
                }
                Ok(JsonValue::Object(map))
            }
        }
        other => Err(format!(
            "cannot encode Lua value of type {:?}",
            other.type_name()
        )),
    }
}

fn extract_config(lua: &Lua) -> Result<Config, String> {
    let mut cfg = Config::default();
    let loaded: Table = lua
        .globals()
        .get::<Table>("package")
        .map_err(fmt_err)?
        .get("loaded")
        .map_err(fmt_err)?;
    let forn: Table = loaded.get("forn").map_err(fmt_err)?;

    // Top-level scalar settings (missing key = unset)
    if let Some(sb) = forn.get::<Option<usize>>("scrollback").map_err(fmt_err)? {
        cfg.scrollback = sb;
    }
    if let Some(limit) = forn
        .get::<Option<usize>>("kitty_graphics_limit")
        .map_err(fmt_err)?
    {
        cfg.kitty_graphics_limit = limit;
    }

    // `forn.font = { family, size, line_height, thicken, gamma, box_drawing, fallback }`
    if let Some(font) = forn.get::<Option<Table>>("font").map_err(fmt_err)? {
        if let Some(family) = font.get::<Option<String>>("family").map_err(fmt_err)? {
            cfg.font.family = family;
        }
        if let Some(size) = font.get::<Option<f32>>("size").map_err(fmt_err)? {
            cfg.font.size = size.clamp(4.0, 96.0);
        }
        if let Some(lh) = font.get::<Option<f32>>("line_height").map_err(fmt_err)? {
            cfg.font.line_height = lh.clamp(0.8, 3.0);
        }
        if let Some(thicken) = font.get::<Option<f32>>("thicken").map_err(fmt_err)? {
            cfg.font.thicken = thicken.clamp(0.0, 2.0);
        }
        if let Some(gamma) = font.get::<Option<f32>>("gamma").map_err(fmt_err)? {
            cfg.font.gamma = gamma.clamp(0.5, 3.0);
        }
        if let Some(bd) = font.get::<Option<bool>>("box_drawing").map_err(fmt_err)? {
            cfg.font.box_drawing = bd;
        }
        if let Some(lig) = font.get::<Option<bool>>("ligatures").map_err(fmt_err)? {
            cfg.font.ligatures = lig;
        }
        if let Some(smap) = font.get::<Option<Table>>("symbol_map").map_err(fmt_err)? {
            let mut rules = Vec::new();
            for pair in smap.pairs::<Value, Value>() {
                let (k, v) = pair.map_err(fmt_err)?;
                match (k, v) {
                    // Map form: `["U+E000-U+F8FF"] = "Symbols Nerd Font"`
                    (Value::String(range), Value::String(family)) => {
                        let r = range.to_str().map_err(fmt_err)?;
                        let f = family.to_str().map_err(fmt_err)?.to_string();
                        rules.push(SymbolMapRule::parse_range(&r, f)?);
                    }
                    // Array form: `{ range = "U+E000-U+F8FF", family = "..." }` or `{ from = 0xE000, to = 0xF8FF, family = "..." }`
                    (_, Value::Table(entry)) => {
                        let family: String = entry
                            .get("family")
                            .map_err(|_| "symbol_map entry requires 'family'".to_string())?;
                        if let Some(range) =
                            entry.get::<Option<String>>("range").map_err(fmt_err)?
                        {
                            rules.push(SymbolMapRule::parse_range(&range, family)?);
                        } else if let (Some(from), Some(to)) = (
                            entry.get::<Option<u32>>("from").map_err(fmt_err)?,
                            entry.get::<Option<u32>>("to").map_err(fmt_err)?,
                        ) {
                            rules.push(SymbolMapRule {
                                start: from,
                                end: to,
                                family,
                            });
                        } else {
                            return Err(
                                "symbol_map entry requires 'range' or 'from'/'to'".to_string()
                            );
                        }
                    }
                    _ => {}
                }
            }
            cfg.font.symbol_map = rules;
        }
        if let Some(fb) = font.get::<Option<Table>>("fallback").map_err(fmt_err)? {
            let mut list = Vec::new();
            for i in 1..=fb.raw_len() {
                if let Ok(name) = fb.raw_get::<String>(i) {
                    list.push(name);
                }
            }
            cfg.font.fallback = list;
        }
    }

    if let Some(sec) = forn.get::<Option<Table>>("security").map_err(fmt_err)? {
        use crate::config::ClipboardPolicy;
        for (name, value) in [
            ("confirm_paste", &mut cfg.security.confirm_paste),
            ("confirm_close", &mut cfg.security.confirm_close),
            ("kitty_file", &mut cfg.security.kitty_file),
            ("kitty_shm", &mut cfg.security.kitty_shm),
        ] {
            match sec.get::<Value>(name).map_err(fmt_err)? {
                Value::Nil => {}
                Value::Boolean(b) => *value = b,
                _ => return Err(format!("forn.security.{name} must be a boolean")),
            }
        }
        cfg.security.osc52_write = match sec
            .get::<Option<String>>("osc52_write")
            .map_err(fmt_err)?
            .as_deref()
        {
            None | Some("ask") => ClipboardPolicy::Ask,
            Some("deny") => ClipboardPolicy::Deny,
            Some("allow") => ClipboardPolicy::Allow,
            _ => return Err("forn.security.osc52_write must be ask, allow or deny".into()),
        };
    }

    // `forn.ipc = { enabled = true | false }`
    if let Some(ipc) = forn.get::<Option<Table>>("ipc").map_err(fmt_err)?
        && let Some(enabled) = ipc.get::<Option<bool>>("enabled").map_err(fmt_err)?
    {
        cfg.ipc.enabled = enabled;
    }

    // `forn.colors = { foreground = "#...", background = "#...", palette = { ... } }`
    if let Some(colors) = forn.get::<Option<Table>>("colors").map_err(fmt_err)? {
        apply_colors_table(&colors, &mut cfg.colors)?;
    }

    // `forn.cursor = { style = "block"|"bar"|"underline", blink = false }`
    if let Some(cursor) = forn.get::<Option<Table>>("cursor").map_err(fmt_err)? {
        if let Some(style) = cursor.get::<Option<String>>("style").map_err(fmt_err)? {
            cfg.cursor.style = match style.to_ascii_lowercase().as_str() {
                "block" => CursorShape::Block,
                "bar" | "beam" => CursorShape::Bar,
                "underline" => CursorShape::Underline,
                other => {
                    return Err(format!(
                        "invalid forn.cursor.style '{other}' (expected block, bar, or underline)"
                    ));
                }
            };
        }
        if let Some(blink) = cursor.get::<Option<bool>>("blink").map_err(fmt_err)? {
            cfg.cursor.blink = blink;
        }
    }

    // `forn.window = { title, app_id, cols, rows, padding, padding_x, padding_y, opacity }`
    if let Some(win) = forn.get::<Option<Table>>("window").map_err(fmt_err)? {
        if let Some(title) = win.get::<Option<String>>("title").map_err(fmt_err)? {
            cfg.window.title = title;
        }
        if let Some(app_id) = win.get::<Option<String>>("app_id").map_err(fmt_err)? {
            cfg.window.app_id = app_id;
        }
        if let Some(cols) = win.get::<Option<u16>>("cols").map_err(fmt_err)? {
            cfg.window.cols = cols.max(2);
        }
        if let Some(rows) = win.get::<Option<u16>>("rows").map_err(fmt_err)? {
            cfg.window.rows = rows.max(1);
        }
        if let Some(pad) = win.get::<Option<u32>>("padding").map_err(fmt_err)? {
            cfg.window.padding_x = pad;
            cfg.window.padding_y = pad;
        }
        if let Some(px) = win.get::<Option<u32>>("padding_x").map_err(fmt_err)? {
            cfg.window.padding_x = px;
        }
        if let Some(py) = win.get::<Option<u32>>("padding_y").map_err(fmt_err)? {
            cfg.window.padding_y = py;
        }
        if let Some(op) = win.get::<Option<f32>>("opacity").map_err(fmt_err)? {
            cfg.window.opacity = op.clamp(0.05, 1.0);
        }
        if let Some(shader) = win.get::<Option<String>>("shader").map_err(fmt_err)? {
            cfg.window.shader = Some(expand_tilde(&shader));
        }
        match win.get::<Value>("drop_picker").map_err(fmt_err)? {
            Value::Nil => {}
            Value::Boolean(b) => {
                cfg.window.drop_picker = if b {
                    DropPickerMode::Always
                } else {
                    DropPickerMode::Never
                };
            }
            Value::String(s) => {
                let txt = s.to_str().map_err(fmt_err)?;
                cfg.window.drop_picker = DropPickerMode::parse(&txt)?;
            }
            other => {
                return Err(format!(
                    "forn.window.drop_picker expected string or boolean, got {}",
                    other.type_name()
                ));
            }
        }
        if let Some(layer_tbl) = win.get::<Option<Table>>("layer").map_err(fmt_err)? {
            let mut lc = LayerConfig::default();
            if let Some(a) = layer_tbl.get::<Option<String>>("anchor").map_err(fmt_err)? {
                lc.anchor = LayerAnchor::parse(&a)?;
            }
            if let Some(w) = layer_tbl.get::<Option<u32>>("width").map_err(fmt_err)? {
                lc.width = w;
            }
            if let Some(h) = layer_tbl.get::<Option<u32>>("height").map_err(fmt_err)? {
                lc.height = h;
            }
            if let Some(m) = layer_tbl.get::<Option<i32>>("margin").map_err(fmt_err)? {
                lc.margin = m;
            }
            cfg.window.layer = Some(lc);
        }
    }

    // `forn.selection = { copy_on_select = true }`
    if let Some(sel) = forn.get::<Option<Table>>("selection").map_err(fmt_err)?
        && let Some(cos) = sel.get::<Option<bool>>("copy_on_select").map_err(fmt_err)?
    {
        cfg.selection.copy_on_select = cos;
    }

    // `forn.animations = false | { enabled, preset, duration_ms, overlay_ms, bell_ms, cursor = { ... } }`
    match forn.get::<Value>("animations").map_err(fmt_err)? {
        Value::Nil => {}
        Value::Boolean(b) => cfg.animations.enabled = b,
        Value::Table(anim) => {
            if let Some(en) = anim.get::<Option<bool>>("enabled").map_err(fmt_err)? {
                cfg.animations.enabled = en;
            }
            if let Some(ms) = anim.get::<Option<u32>>("overlay_ms").map_err(fmt_err)? {
                cfg.animations.overlay_ms = ms;
            }
            if let Some(ms) = anim.get::<Option<u32>>("bell_ms").map_err(fmt_err)? {
                cfg.animations.bell_ms = ms;
            }
            if let Some(ms) = anim.get::<Option<u32>>("duration_ms").map_err(fmt_err)? {
                cfg.animations.cursor.duration_ms = ms;
            }
            if let Some(p) = parse_spring_preset(anim.get::<Value>("preset").map_err(fmt_err)?)? {
                cfg.animations.cursor.preset = p;
            }
            match anim.get::<Value>("cursor").map_err(fmt_err)? {
                Value::Nil => {}
                Value::Boolean(b) => cfg.animations.cursor.enabled = b,
                Value::Table(cur) => {
                    if let Some(en) = cur.get::<Option<bool>>("enabled").map_err(fmt_err)? {
                        cfg.animations.cursor.enabled = en;
                    }
                    if let Some(p) =
                        parse_spring_preset(cur.get::<Value>("preset").map_err(fmt_err)?)?
                    {
                        cfg.animations.cursor.preset = p;
                    }
                    if let Some(ms) = cur.get::<Option<u32>>("duration_ms").map_err(fmt_err)? {
                        cfg.animations.cursor.duration_ms = ms;
                    }
                    if let Some(sm) = cur.get::<Option<bool>>("smear").map_err(fmt_err)? {
                        cfg.animations.cursor.smear = sm;
                    }
                    if let Some(st) = cur.get::<Option<f32>>("max_stretch").map_err(fmt_err)? {
                        cfg.animations.cursor.max_stretch = st.clamp(0.0, 20.0);
                    }
                    if let Some(vs) = cur.get::<Option<f32>>("velocity_scale").map_err(fmt_err)? {
                        cfg.animations.cursor.velocity_scale = vs.clamp(0.0, 1.0);
                    }
                }
                other => {
                    return Err(format!(
                        "forn.animations.cursor expected table or boolean, got {}",
                        other.type_name()
                    ));
                }
            }
        }
        other => {
            return Err(format!(
                "forn.animations expected table or boolean, got {}",
                other.type_name()
            ));
        }
    }

    // `forn.shell = { program = "/bin/zsh", args = { "-l" }, env = { FOO = "bar" }, working_directory = "..." }`
    if let Some(shell) = forn.get::<Option<Table>>("shell").map_err(fmt_err)? {
        if let Some(prog) = shell.get::<Option<String>>("program").map_err(fmt_err)? {
            cfg.shell.program = Some(prog);
        }
        if let Some(args) = shell.get::<Option<Table>>("args").map_err(fmt_err)? {
            let mut list = Vec::new();
            for i in 1..=args.raw_len() {
                if let Ok(a) = args.raw_get::<String>(i) {
                    list.push(a);
                }
            }
            cfg.shell.args = list;
        }
        if let Some(env_tbl) = shell.get::<Option<Table>>("env").map_err(fmt_err)? {
            for pair in env_tbl.pairs::<String, String>() {
                let (k, v) = pair.map_err(fmt_err)?;
                cfg.shell.env.insert(k, v);
            }
        }
        if let Some(wd) = shell
            .get::<Option<String>>("working_directory")
            .map_err(fmt_err)?
        {
            cfg.shell.working_directory = Some(PathBuf::from(wd));
        }
    }

    // `forn.keys[combo] = forn.action.* | function(live) ... end | false`
    if let Some(keys) = forn.get::<Option<Table>>("keys").map_err(fmt_err)? {
        let callbacks: Table = forn.get("_callbacks").map_err(fmt_err)?;
        let mut inline_cb_idx = 0u64;
        for pair in keys.pairs::<String, Value>() {
            let (spec, val) = pair.map_err(fmt_err)?;
            let combo = KeyCombo::parse(&spec)?;
            match val {
                Value::Boolean(false) => {
                    // Explicit unbind of a default keybinding.
                    cfg.keys.remove(&combo);
                }
                Value::Function(func) => {
                    inline_cb_idx += 1;
                    let id = format!("inline_cb_{inline_cb_idx}");
                    callbacks.set(id.as_str(), func).map_err(fmt_err)?;
                    cfg.keys.insert(combo, Action::LuaCallback(id));
                }
                Value::Table(tbl) => {
                    let action = parse_action_table(&tbl)?;
                    cfg.keys.insert(combo, action);
                }
                other => {
                    return Err(format!(
                        "invalid binding for forn.keys['{spec}']: expected forn.action.*, function, or false (got {other:?})"
                    ));
                }
            }
        }
    }

    Ok(cfg)
}

fn apply_colors_table(tbl: &Table, out: &mut ColorConfig) -> Result<(), String> {
    if let Some(s) = tbl.get::<Option<String>>("foreground").map_err(fmt_err)? {
        out.foreground = Rgb::parse_hex(&s)?;
    }
    if let Some(s) = tbl.get::<Option<String>>("background").map_err(fmt_err)? {
        out.background = Rgb::parse_hex(&s)?;
    }
    if let Some(s) = tbl.get::<Option<String>>("cursor").map_err(fmt_err)? {
        out.cursor = Rgb::parse_hex(&s)?;
    }
    if let Some(s) = tbl.get::<Option<String>>("cursor_text").map_err(fmt_err)? {
        out.cursor_text = Rgb::parse_hex(&s)?;
    }
    if let Some(s) = tbl.get::<Option<String>>("selection_bg").map_err(fmt_err)? {
        out.selection_bg = Rgb::parse_hex(&s)?;
    }
    if let Some(s) = tbl.get::<Option<String>>("selection_fg").map_err(fmt_err)? {
        out.selection_fg = Some(Rgb::parse_hex(&s)?);
    }
    if let Some(pal) = tbl.get::<Option<Table>>("palette").map_err(fmt_err)? {
        // Support both 0-indexed (`[0] = "#..."` .. `[15]`) and 1-indexed Lua arrays (`{ "#...", ... }`).
        let zero_indexed = pal.get::<Option<String>>(0).map_err(fmt_err)?.is_some();
        for (idx, slot) in out.palette.iter_mut().enumerate() {
            let key = if zero_indexed { idx } else { idx + 1 };
            if let Some(hex) = pal.get::<Option<String>>(key).map_err(fmt_err)? {
                *slot = Rgb::parse_hex(&hex)?;
            }
        }
    }
    Ok(())
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn parse_spring_preset(val: Value) -> Result<Option<kine::config::SpringPreset>, String> {
    match val {
        Value::Nil => Ok(None),
        Value::String(s) => {
            let name = s.to_str().map_err(fmt_err)?;
            kine::config::SpringPreset::from_name(&name)
                .map(Some)
                .ok_or_else(|| {
                    format!(
                        "invalid spring preset '{name}' (expected smooth, snappy, jelly, gentle, or cursor)"
                    )
                })
        }
        Value::Table(tbl) => {
            let stiffness = tbl
                .get::<Option<f64>>("stiffness")
                .map_err(fmt_err)?
                .ok_or_else(|| "custom spring preset requires 'stiffness'".to_string())?;
            let damping = tbl
                .get::<Option<f64>>("damping")
                .map_err(fmt_err)?
                .ok_or_else(|| "custom spring preset requires 'damping'".to_string())?;
            Ok(Some(kine::config::SpringPreset::Custom {
                stiffness: stiffness.max(1.0),
                damping: damping.max(0.0),
            }))
        }
        other => Err(format!(
            "invalid spring preset (expected string or {{ stiffness, damping }}, got {})",
            other.type_name()
        )),
    }
}

fn parse_action_table(tbl: &Table) -> Result<Action, String> {
    let kind: String = tbl
        .get::<Option<String>>("__forn_action")
        .map_err(fmt_err)?
        .ok_or_else(|| "expected an action created by forn.action.*".to_string())?;
    match kind.as_str() {
        "copy" => Ok(Action::Copy),
        "paste" => Ok(Action::Paste),
        "reload" => Ok(Action::ReloadConfig),
        "quit" => Ok(Action::Quit),
        "font_reset" => Ok(Action::FontSizeReset),
        "font_size" => {
            let delta: f32 = tbl.get("delta").map_err(fmt_err)?;
            Ok(Action::FontSizeDelta(delta))
        }
        "scroll_lines" => {
            let lines: isize = tbl.get("lines").map_err(fmt_err)?;
            Ok(Action::ScrollLines(lines))
        }
        "scroll_page_up" => Ok(Action::ScrollPageUp),
        "scroll_page_down" => Ok(Action::ScrollPageDown),
        "scroll_bottom" => Ok(Action::ScrollBottom),
        "search" => Ok(Action::Search),
        "jump_prev_prompt" => Ok(Action::JumpPrevPrompt),
        "jump_next_prompt" => Ok(Action::JumpNextPrompt),
        "copy_last_output" => Ok(Action::CopyLastOutput),
        "open_scrollback" => Ok(Action::OpenScrollback),
        "hint_mode" => Ok(Action::HintMode),
        "help" => Ok(Action::ToggleHelp),
        "send_text" => {
            let text: String = tbl.get("text").map_err(fmt_err)?;
            Ok(Action::SendText(text))
        }
        "callback" => {
            let id: String = tbl.get("id").map_err(fmt_err)?;
            Ok(Action::LuaCallback(id))
        }
        other => Err(format!("unknown forn action '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_registration_config_and_plugins_and_survives_handler_errors() {
        let tmp = std::env::temp_dir().join(format!("forn-lua-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("plugin")).unwrap();
        fs::create_dir_all(tmp.join("after/plugin")).unwrap();

        let init = tmp.join("init.lua");
        fs::write(
            &init,
            r##"
local forn = require("forn")

forn.font = {
  family = "JetBrains Mono",
  size = 14.5,
}

forn.colors = {
  background = "#101218",
  foreground = "#e0e4f0",
  palette = {
    [0] = "#000000",
    [1] = "#ff5555",
  },
}

forn.window = {
  padding = 12,
  opacity = 0.92,
}

forn.cursor = { style = "bar", blink = true }
forn.scrollback = 25000

-- Keyed registration (idempotent) + unbind + custom callback
forn.keys["ctrl+shift+q"] = forn.action.quit()
forn.keys["ctrl+shift+0"] = false
forn.keys["ctrl+shift+f"] = function(live)
  live.set_font_size(16)
end

-- Repeatable handlers: first raises, second must still run
forn.on.key(function(ev)
  error("boom in handler 1")
end)
forn.on.key(function(ev)
  if ev.ctrl and ev.key == "k" then
    return { send = "clear\n" }
  end
end)
"##,
        )
        .unwrap();

        // Broken plugin must NOT abort startup; healthy after-plugin must still run.
        fs::write(tmp.join("plugin/01-broken.lua"), "error('broken plugin')").unwrap();
        fs::write(
            tmp.join("after/plugin/99-override.lua"),
            r#"
local forn = require("forn")
forn.keys["ctrl+shift+x"] = forn.action.send_text("hello")
"#,
        )
        .unwrap();

        let (host, cfg) = LuaHost::load(Some(&init), false).unwrap();
        assert_eq!(cfg.font.family, "JetBrains Mono");
        assert!((cfg.font.size - 14.5).abs() < f32::EPSILON);
        assert_eq!(cfg.colors.background, Rgb::new(0x10, 0x12, 0x18));
        assert_eq!(cfg.colors.palette[1], Rgb::new(0xff, 0x55, 0x55));
        assert_eq!(cfg.window.padding_x, 12);
        assert_eq!(cfg.window.padding_y, 12);
        assert_eq!(cfg.cursor.style, CursorShape::Bar);
        assert!(cfg.cursor.blink);
        assert_eq!(cfg.scrollback, 25_000);

        // Unbound default was removed; new & after/plugin bindings exist.
        assert!(
            !cfg.keys
                .contains_key(&KeyCombo::parse("ctrl+shift+0").unwrap())
        );
        assert_eq!(
            cfg.keys.get(&KeyCombo::parse("ctrl+shift+q").unwrap()),
            Some(&Action::Quit)
        );
        assert_eq!(
            cfg.keys.get(&KeyCombo::parse("ctrl+shift+x").unwrap()),
            Some(&Action::SendText("hello".to_string()))
        );

        // Key hook survived handler #1 raising and ran handler #2.
        let res = host.fire_key(
            "k",
            KeyMods {
                ctrl: true,
                ..Default::default()
            },
            None,
        );
        assert_eq!(res, KeyHookResult::SendText("clear\n".to_string()));

        // Key callback queues live command.
        if let Some(Action::LuaCallback(id)) =
            cfg.keys.get(&KeyCombo::parse("ctrl+shift+f").unwrap())
        {
            host.invoke_key_callback(id);
        } else {
            panic!("expected LuaCallback");
        }
        let cmds = host.drain_live_commands();
        assert!(
            matches!(cmds.as_slice(), [LiveCommand::SetFontSize(sz)] if (*sz - 16.0).abs() < 0.01)
        );

        fs::write(tmp.join("plugin/broken.lua"), "error('broken plugin')").unwrap();
        assert!(LuaHost::load(Some(&init), false).is_ok());
        let err = LuaHost::load_with_policy(Some(&init), false, true)
            .err()
            .unwrap();
        assert!(err.contains("broken.lua"));
        assert!(LuaHost::load_with_policy(Some(&init), true, true).is_ok());

        // --noplugin skips plugins cleanly.
        let (_, no_plug_cfg) = LuaHost::load(Some(&init), true).unwrap();
        assert!(
            !no_plug_cfg
                .keys
                .contains_key(&KeyCombo::parse("ctrl+shift+x").unwrap())
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_lua_syntax_or_runtime_error_is_fatal_with_filename() {
        let tmp = std::env::temp_dir().join(format!("forn-lua-err-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let init = tmp.join("init.lua");
        fs::write(&init, "local x = 1\nerror('bad config line 2')\n").unwrap();

        let err = LuaHost::load(Some(&init), true)
            .err()
            .expect("init.lua error must be fatal");
        assert!(err.contains("init.lua"));
        assert!(err.contains("bad config line 2"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reload_does_not_duplicate_handlers_or_plugins_and_live_verbs_work() {
        let tmp = std::env::temp_dir().join(format!("forn-lua-reload-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("plugin")).unwrap();

        let init = tmp.join("init.lua");
        fs::write(
            &init,
            r##"
local forn = require("forn")
forn.on.title(function(ev)
  _G.title_hits = (_G.title_hits or 0) + 1
  _G.last_title = ev.title
end)
forn.keys["ctrl+shift+o"] = function(live)
  local verbs = live.verbs()
  assert(#verbs >= 5, "expected live.verbs() to list exposed verbs")
  live.set_opacity(0.85)
  live.set_colors({ background = "#112233" })
end
"##,
        )
        .unwrap();
        fs::write(
            tmp.join("plugin/10-counter.lua"),
            r#"
local forn = require("forn")
forn.on.bell(function()
  _G.bell_hits = (_G.bell_hits or 0) + 1
end)
"#,
        )
        .unwrap();

        let (host, _) = LuaHost::load(Some(&init), false).unwrap();
        host.update_live_snapshot(|s| {
            s.title = "editor".into();
            s.cwd = "/tmp".into();
            s.cols = 155;
        });
        let (reloaded, cfg) = host.reload().unwrap();
        let live = reloaded.live_state.borrow();
        assert_eq!(
            (&*live.title, &*live.cwd, live.cols),
            ("editor", "/tmp", 155)
        );
        drop(live);

        reloaded.fire_title("hello");
        reloaded.fire_bell();
        assert_eq!(
            reloaded.lua().globals().get::<u32>("title_hits").unwrap(),
            1
        );
        assert_eq!(
            reloaded
                .lua()
                .globals()
                .get::<String>("last_title")
                .unwrap(),
            "hello"
        );
        assert_eq!(reloaded.lua().globals().get::<u32>("bell_hits").unwrap(), 1);

        if let Some(Action::LuaCallback(id)) =
            cfg.keys.get(&KeyCombo::parse("ctrl+shift+o").unwrap())
        {
            reloaded.invoke_key_callback(id);
        } else {
            panic!("expected LuaCallback");
        }
        let cmds = reloaded.drain_live_commands();
        assert_eq!(cmds.len(), 2);
        assert!(matches!(cmds[0], LiveCommand::SetOpacity(o) if (o - 0.85).abs() < 0.01));
        assert!(
            matches!(&cmds[1], LiveCommand::SetColors(c) if c.background == Rgb::new(0x11, 0x22, 0x33))
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn reference_config_init_lua_loads_cleanly() {
        let ref_cfg = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config/init.lua");
        let (_, cfg) = LuaHost::load(Some(&ref_cfg), true).expect("config/init.lua must load");
        assert_eq!(cfg.font.family, "JetBrains Mono");
        assert!((cfg.font.thicken - 0.25).abs() < 0.01);
        assert!((cfg.font.gamma - 1.7).abs() < 0.01);
        assert!(cfg.font.box_drawing);
        assert!(cfg.ipc.enabled);
        assert_eq!(cfg.scrollback, 10_000);
    }

    #[test]
    fn client_lua_stub_talks_to_live_ipc_server_and_captures_vt_screen() {
        use crate::ipc::IpcServer;
        use crate::term::Term;
        use std::thread;
        use std::time::{Duration, Instant};

        let tmp = std::env::temp_dir().join(format!("forn-e2e-ipc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let sock = tmp.join("forn-e2e.sock");
        let mut server = IpcServer::bind(&sock).unwrap();

        let (host, cfg) = LuaHost::load(None, true).unwrap();
        let term = Rc::new(RefCell::new(
            Term::new(40, 6, 8, 16, &cfg.colors, cfg.cursor.style, 1024 * 1024).unwrap(),
        ));
        term.borrow_mut()
            .write_vt(b"\x1b[1;36mforn-screen\x1b[0m\r\n");

        let term_ref = Rc::clone(&term);
        host.set_screen_reader(Box::new(move |fmt, max_bytes| {
            term_ref
                .borrow()
                .screen_text(fmt, max_bytes)
                .map_err(|e| format!("{e:?}"))
        }));

        // Run the plain-Lua client stub in a separate thread against our live socket.
        let sock_str = sock.to_string_lossy().into_owned();
        let client_thread = thread::spawn(move || {
            let (client_host, _) = LuaHost::load(None, true).unwrap();
            let lua = client_host.lua();
            let forn_mod: Table = lua
                .globals()
                .get::<Table>("package")
                .unwrap()
                .get::<Table>("loaded")
                .unwrap()
                .get("forn")
                .unwrap();
            let stream: Table = forn_mod.get("stream").unwrap();
            let loader: Function = lua.load(CLIENT_LUA_SRC).into_function().unwrap();
            let client: Table = loader.call(stream).unwrap();

            let opts = lua.create_table().unwrap();
            opts.set("path", sock_str.as_str()).unwrap();
            let session: Table = client
                .get::<Function>("connect")
                .unwrap()
                .call(opts)
                .unwrap();

            let screen_opts = lua.create_table().unwrap();
            screen_opts.set("format", "vt").unwrap();
            let screen: String = session
                .get::<Function>("screen_text")
                .unwrap()
                .call(screen_opts)
                .unwrap();
            assert!(screen.contains("forn-screen"), "got screen: {screen:?}");
            assert!(screen.contains("\x1b["), "expected VT escapes: {screen:?}");

            let verbs: Table = session.get::<Function>("verbs").unwrap().call(()).unwrap();
            assert!(verbs.raw_len() >= 8);

            let close_fn: Function = session.get("close").unwrap();
            let _: bool = close_fn.call(session).unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        while !client_thread.is_finished() && Instant::now() < deadline {
            server.poll_clients(|verb, args| host.dispatch_live_call(verb, args));
            thread::sleep(Duration::from_millis(5));
        }

        client_thread.join().unwrap();
        drop(server);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn security_policy_rejects_ambiguous_values() {
        use crate::config::ClipboardPolicy;
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("init.lua");
        let load = |opts: &str| {
            fs::write(&init, format!("require('forn').security = {{{opts}}}")).unwrap();
            LuaHost::load(Some(&init), true).map(|(_, cfg)| cfg.security)
        };
        let defaults = load("").unwrap();
        assert!(defaults.confirm_paste && defaults.confirm_close);
        assert!(!defaults.kitty_shm && !defaults.kitty_file);
        assert_eq!(defaults.osc52_write, ClipboardPolicy::Ask);
        let custom = load("kitty_shm = true, osc52_write = 'deny'").unwrap();
        assert!(custom.kitty_shm);
        assert_eq!(custom.osc52_write, ClipboardPolicy::Deny);
        assert!(load("kitty_file = 'false'").is_err());
        assert!(load("osc52_write = 'yes'").is_err());
    }

    #[test]
    fn selection_copy_on_select_defaults_true_and_can_be_toggled_in_lua() {
        let (_, default_cfg) = LuaHost::load(None, true).unwrap();
        assert!(default_cfg.selection.copy_on_select);

        let tmp = std::env::temp_dir().join(format!("forn-sel-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let init1 = tmp.join("init1.lua");
        fs::write(
            &init1,
            "local forn = require('forn')\nforn.selection.copy_on_select = false\n",
        )
        .unwrap();
        let (_, cfg1) = LuaHost::load(Some(&init1), true).unwrap();
        assert!(!cfg1.selection.copy_on_select);

        let init2 = tmp.join("init2.lua");
        fs::write(
            &init2,
            "local forn = require('forn')\nforn.selection = { copy_on_select = false }\n",
        )
        .unwrap();
        let (_, cfg2) = LuaHost::load(Some(&init2), true).unwrap();
        assert!(!cfg2.selection.copy_on_select);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn animations_config_defaults_and_lua_overrides() {
        let (_, default_cfg) = LuaHost::load(None, true).unwrap();
        assert!(default_cfg.animations.enabled);
        assert!(default_cfg.animations.cursor.enabled);
        assert!(default_cfg.animations.cursor.smear);
        assert_eq!(
            default_cfg.animations.cursor.preset,
            kine::config::SpringPreset::Cursor
        );
        assert_eq!(default_cfg.animations.cursor.duration_ms, 140);
        assert_eq!(default_cfg.animations.overlay_ms, 140);
        assert_eq!(default_cfg.animations.bell_ms, 180);

        let tmp = std::env::temp_dir().join(format!("forn-anim-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let init_off = tmp.join("off.lua");
        fs::write(
            &init_off,
            "local forn = require('forn')\nforn.animations = false\n",
        )
        .unwrap();
        let (_, cfg_off) = LuaHost::load(Some(&init_off), true).unwrap();
        assert!(!cfg_off.animations.enabled);

        let init_named = tmp.join("named.lua");
        fs::write(
            &init_named,
            "local forn = require('forn')\n\
             forn.animations.overlay_ms = 200\n\
             forn.animations.bell_ms = 0\n\
             forn.animations.cursor.preset = 'jelly'\n\
             forn.animations.cursor.smear = false\n\
             forn.animations.cursor.max_stretch = 4.5\n",
        )
        .unwrap();
        let (_, cfg_named) = LuaHost::load(Some(&init_named), true).unwrap();
        assert!(cfg_named.animations.enabled);
        assert_eq!(cfg_named.animations.overlay_ms, 200);
        assert_eq!(cfg_named.animations.bell_ms, 0);
        assert_eq!(
            cfg_named.animations.cursor.preset,
            kine::config::SpringPreset::Jelly
        );
        assert!(!cfg_named.animations.cursor.smear);
        assert!((cfg_named.animations.cursor.max_stretch - 4.5).abs() < 1e-6);

        let init_custom = tmp.join("custom.lua");
        fs::write(
            &init_custom,
            "local forn = require('forn')\n\
             forn.animations = { cursor = { preset = { stiffness = 320, damping = 24 }, duration_ms = 120 } }\n",
        )
        .unwrap();
        let (_, cfg_custom) = LuaHost::load(Some(&init_custom), true).unwrap();
        assert_eq!(
            cfg_custom.animations.cursor.preset,
            kine::config::SpringPreset::Custom {
                stiffness: 320.0,
                damping: 24.0,
            }
        );
        assert_eq!(cfg_custom.animations.cursor.duration_ms, 120);

        let _ = fs::remove_dir_all(&tmp);
    }
}
