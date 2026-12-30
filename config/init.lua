-- Example configuration for forn (~/.config/forn/init.lua)
--
-- Registration style: assign settings onto `forn`, register behaviour on
-- `forn.keys` / `forn.on.*`, and return nothing. Any setting left unmentioned
-- keeps its default.

local forn = require("forn")

---------------------------------------------------------------------- settings

forn.font = {
  family = "JetBrains Mono",
  fallback = { "DejaVu Sans Mono", "Noto Color Emoji" },
  size = 13.0,
  line_height = 1.15,
  thicken = 0.25,     -- subtle stem darkening (0.0 = raw outlines)
  gamma = 1.7,        -- Kitty-style alpha gamma for monochrome text
  box_drawing = true, -- pixel-exact procedural borders, blocks & Powerline
  ligatures = true,   -- OpenType programming ligatures via swash::shape
  symbol_map = {
    -- ["U+E000-U+F8FF"] = "Symbols Nerd Font Mono",
  },
}

-- Approve requests with Ctrl+Shift+Y or dismiss them with Escape.
forn.security = {
  confirm_paste = true, -- multiline text and control characters
  confirm_close = true, -- shell foreground jobs and explicit -e commands
  osc52_write = "ask",  -- "ask" | "allow" | "deny" (reads unsupported)
  kitty_file = false,   -- opt in to file-backed image transfers
  kitty_shm = false,    -- opt in to shared-memory image transfers
}

forn.ipc = {
  enabled = true,     -- per-window Unix socket ($FORN_SOCKET) for buff / siblings
}

forn.window = {
  title = "forn",
  cols = 100,
  rows = 30,
  padding = 8,
  opacity = 1.0,
  drop_picker = "always", -- "always" | "shell" | "never" (GPU Copy/Move/Symlink/Paste/cd menu)
}

forn.cursor = {
  style = "block", -- "block" | "bar" | "underline"
  blink = false,
}

forn.selection = {
  copy_on_select = true, -- auto-copy selected text to clipboard on mouse release
}

forn.animations = {
  enabled = true,
  preset = "cursor", -- "smooth" | "snappy" | "jelly" | "gentle" | "cursor" | { stiffness = 500, damping = 40 }
  overlay_ms = 140,  -- fade/slide duration for drop picker & HUD toasts (0 = instant)
  bell_ms = 180,     -- subtle GPU visual-bell pulse duration (0 = off)
  cursor = {
    enabled = true,
    smear = true,    -- velocity-stretched Neovide-style cursor quad
    max_stretch = 3.5,
  },
}

forn.scrollback = 10000

forn.colors = {
  foreground = "#c0caf5",
  background = "#1a1b26",
  cursor = "#c0caf5",
  cursor_text = "#1a1b26",
  selection_bg = "#33467c",
  palette = {
    [0] = "#15161e",
    [1] = "#f7768e",
    [2] = "#9ece6a",
    [3] = "#e0af68",
    [4] = "#7aa2f7",
    [5] = "#bb9af7",
    [6] = "#7dcfff",
    [7] = "#a9b1d6",
    [8] = "#414868",
    [9] = "#f7768e",
    [10] = "#9ece6a",
    [11] = "#e0af68",
    [12] = "#7aa2f7",
    [13] = "#bb9af7",
    [14] = "#7dcfff",
    [15] = "#c0caf5",
  },
}

------------------------------------------------------------------ keybindings

-- Keyed registration is idempotent; assigning `false` unbinds a default.
forn.keys["ctrl+shift+c"] = forn.action.copy()
forn.keys["ctrl+shift+v"] = forn.action.paste()
forn.keys["ctrl+shift+r"] = forn.action.reload()
forn.keys["ctrl+shift+equal"] = forn.action.font_size(1.0)
forn.keys["ctrl+shift+minus"] = forn.action.font_size(-1.0)
forn.keys["ctrl+shift+0"] = forn.action.font_reset()
forn.keys["shift+pageup"] = forn.action.scroll_page_up()
forn.keys["shift+pagedown"] = forn.action.scroll_page_down()
forn.keys["ctrl+shift+f"] = forn.action.search()
forn.keys["ctrl+shift+up"] = forn.action.jump_prev_prompt()
forn.keys["ctrl+shift+down"] = forn.action.jump_next_prompt()
forn.keys["ctrl+shift+g"] = forn.action.copy_last_output()
forn.keys["ctrl+shift+e"] = forn.action.open_scrollback()
forn.keys["ctrl+shift+h"] = forn.action.hint_mode()
forn.keys["ctrl+shift+?"] = forn.action.help()

-- Custom Lua keybinding using `forn.live` (the same surface future remote
-- socket clients will call into):
forn.keys["ctrl+shift+o"] = function(live)
  local w = live.window()
  live.set_opacity(w.opacity < 0.99 and 1.0 or 0.90)
end

------------------------------------------------------------------------ hooks

-- Repeatable event handlers. One raising does not stop the others.
forn.on.bell(function()
  -- e.g. trigger visual feedback or log
end)

forn.on.title(function(_ev)
  -- `_ev.title` carries the updated OSC title
end)

forn.on.color_scheme(function(_ev)
  -- `_ev.mode` is "dark" or "light" from the XDG Desktop Portal; call
  -- `forn.live.set_colors(...)` here to flip themes live.
end)

forn.on.notify(function(_ev)
  -- `_ev` has `{ title, body, focused }`. Return `true` to suppress `notify-send`.
end)

forn.on.drop(function(_ev)
  -- `_ev` has `{ paths, alt_screen, cwd, ctrl, shift, alt, super }`.
  -- Return `{ send = "..." }` or `true` to handle the drop yourself; return `nil`
  -- to let `forn` open the GPU drop picker (or bracketed-paste paths).
end)
