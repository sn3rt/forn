# Lua configuration and plugins

Forn loads `$XDG_CONFIG_HOME/forn/init.lua`, falling back to
`~/.config/forn/init.lua`. Use `local forn = require("forn")` at the top
of each file. Assign settings and register handlers without returning a table.
The [example](../config/init.lua) demonstrates the API.

## Settings

Each entry below is a field of `forn`. Assign a whole table, such as
`forn.font = { size = 15 }`, to override selected defaults.

| Field | Defaults and options |
| --- | --- |
| `font` | `family = "monospace"`, `size = 13` (4–96 pt), `line_height = 1.15`, `thicken = 0.25`, `gamma = 1.7`, `box_drawing = true`, `ligatures = true` |
| `font.fallback` | Ordered family names. Defaults to JetBrains Mono, DejaVu Sans Mono and Noto Color Emoji |
| `font.symbol_map` | Unicode range to font family, e.g. `{ ["U+E000-U+F8FF"] = "Symbols Nerd Font Mono" }` |
| `window` | `title = "forn"`, `app_id = "forn"`, `cols = 100`, `rows = 30`, `padding = 8`, `opacity = 1` (0.05–1). Use `padding_x` and `padding_y` to override individual axes |
| `window.drop_picker` | `"always"` by default. `"shell"` skips the picker on the alternate screen. `"never"` pastes escaped paths |
| `window.layer` | Omit for a regular window. A table enables layer shell with defaults `anchor = "top"`, `width = 0`, `height = 420`, `margin = 8`. Other anchors are bottom, left, right and center |
| `window.shader` | Optional WGSL file. Relative paths resolve from the config directory. See below |
| `cursor` | `style = "block"` (also bar or underline), `blink = false`. Programs may override the cursor |
| `selection` | `copy_on_select = true` copies to the Wayland clipboard on release |
| `colors` | Hex RGB strings for `foreground`, `background`, `cursor`, `cursor_text`, `selection_bg`, optional `selection_fg` and a 16-entry `palette` indexed 0–15 or 1–16. See the example for default colors |
| `animations` | `enabled = true`, `overlay_ms = 140`, `bell_ms = 180`. Set either duration to zero to disable that effect. Assign `false` to disable animations |
| `animations.cursor` | `enabled = true`, `preset = "cursor"`, `duration_ms = 140`, `smear = true`, `max_stretch = 3.5`, `velocity_scale = 0.014`. Presets include smooth, snappy, jelly, gentle or a table with stiffness and damping. Cursor settings override top-level animation preset and duration |
| `shell` | `program` defaults to `$SHELL` or `/bin/sh`. Optional `args` list, `env` string map and `working_directory` |
| `scrollback` | Approximately 10,000 rows. Set to 0 to disable history |
| `kitty_graphics_limit` | Image storage in bytes, default 67,108,864 (64 MiB). Set to 0 to disable Kitty graphics |
| `ipc` | `enabled = true`. See [IPC](ipc.md) |

Use a new window for shell settings, initial geometry, layer mode, app ID,
IPC and graphics storage limit changes. Reload recreates the Lua VM, restores
the live title, working directory and grid, reapplies CLI overrides and updates
fonts, colors, cursor, shaders, bindings, security options and scrollback.
The working directory is populated from terminal reports such as OSC 7.

## Security

```lua
local forn = require("forn")
forn.security = {
  confirm_paste = true,
  confirm_close = true,
  osc52_write = "ask",
  kitty_file = false,
  kitty_shm = false,
}
```

These are the defaults. Approve with **Ctrl+Shift+Y** or cancel with **Esc**.
Paste confirmation includes tabs and newlines, even in bracketed paste mode.
Text clipboard and drop offers are limited to 8 MiB each. The PTY accepts
up to 16 MiB of queued input. The file picker accepts local file URIs only
and rejects control characters and invalid UTF-8.

Set `osc52_write` to `"deny"` to ignore application clipboard writes or
`"allow"` to accept them automatically. OSC 52 reads are unsupported.
Enabling `kitty_file` or `kitty_shm` lets programs emitting terminal output
request local file or shared-memory image transfers. Prefer direct transfers
when working with untrusted output. Temporary-file transfers are disabled.

Lua scripts are trusted code. They can read files, call programs and send
input directly to the PTY. The paste prompt does not intercept Lua
`send_text` actions or hook responses.

## Keys and events

```lua
local forn = require("forn")
forn.keys["ctrl+shift+f"] = forn.action.search()
forn.keys["ctrl+shift+g"] = false
forn.key({"ctrl", "shift", "o"}, function(live)
  live.set_opacity(live.window().opacity < 1 and 1 or 0.92)
end)
```

Assigning `false` removes a binding. The no-argument constructors under
`forn.action` are `copy`, `paste`, `reload`, `quit`, `font_reset`, `scroll_page_up`,
`scroll_page_down`, `scroll_bottom`, `search`, `jump_prev_prompt`, `jump_next_prompt`,
`copy_last_output`, `open_scrollback`, `hint_mode` and `help`. Other constructors
are `font_size(delta)`, `scroll_lines(count)` and `send_text(text)`.

Register multiple handlers with `forn.on.event_name(function(ev) ... end)`.
Handlers run in registration order. A handler error is logged and later
handlers can still run.

| Event | Fields and behavior |
| --- | --- |
| `title` | `title` from the program |
| `resize` | `cols`, `rows`, `width`, `height` |
| `bell`, `reload` | Empty event table |
| `color_scheme` | `mode` is dark or light when reported by the desktop portal |
| `notify` | `title`, `body`, `focused`. Return true to suppress the desktop notification |
| `key` | `key`, optional `text`, modifier flags |
| `drop` | `paths`, `alt_screen`, `cwd`, modifier flags |

Modifier flags are `ctrl`, `shift`, `alt` and `super`. A key or drop handler
can return nil or false to continue, true to consume, or `{ send = "..." }`
to send bytes directly. Keep callbacks short because they run on the event loop.

## Plugins

Place this example in `~/.config/forn/plugin/theme.lua`.

```lua
local forn = require("forn")
forn.on.color_scheme(function(ev)
  local dark = ev.mode == "dark"
  forn.live.set_colors({
    background = dark and "#1a1b26" or "#fafafa",
    foreground = dark and "#c0caf5" or "#202030",
  })
end)
```

After init.lua, Forn loads `plugin/**/*.lua` in directory order from
`/etc/xdg/forn`, the user configuration directory, sorted
`pack/*/start/*` packages and the optional built-in runtime (`$FORN_RUNTIME`).
Overrides under `after/plugin/` run last. Put modules under `lua/name.lua`
or `lua/name/init.lua` and call `require("name")`. Use `--noplugin` to isolate
the main configuration.

## Shaders

Start with [cursor-trail.wgsl](../examples/cursor-trail.wgsl) and point
`forn.window.shader` at your copy. Supply the fragment entry point `fs_main`.
Forn injects the fullscreen vertex stage, screen texture and sampler,
`post` uniforms and Kine helpers. The example lists the available inputs.
Reload to recompile. Check stderr for shader errors. The Lua configuration
check does not create a Vulkan device or compile shaders.
