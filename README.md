# forn

Lightweight, GPU-accelerated native Wayland terminal emulator written in Rust, powered by **`libghostty-vt`** for terminal emulation, **`wgpu` (Vulkan)** for rendering, and embedded **Lua 5.4** for configuration.

## Design

- **Native Wayland only** — `smithay-client-toolkit` + `calloop` single-threaded event loop (no X11 libraries), fractional HiDPI scaling (`wp-fractional-scale-v1` + `wp-viewporter`), and native clipboard (`wl_data_device`).
- **`libghostty-vt` VT engine** — pinned to `vt-1.0.2` (same Ghostty commit as `hexe`), statically linked via Nix `pkg-config`, including Kitty keyboard protocol, SGR mouse tracking, OSC 52 clipboard, semantic selection, and Kitty graphics protocol (with built-in PNG decoding).
- **Minimal Vulkan renderer** — `wgpu` with `vulkan` + `wgsl` only, instanced cell/glyph/cursor passes, pure-Rust `fontdb` + `swash` RGBA8 glyph & color-emoji atlas, and z-layered Kitty image rendering.
- **Registration-style Lua 5.4 API** — assign settings onto `forn.*`, register keybindings (`forn.keys[combo]`) and repeatable event hooks (`forn.on.<event>(fn)`), return nothing from `~/.config/forn/init.lua`, and load neovim-style `runtimepath` plugins (`plugin/**/*.lua`, `lua/*.lua`, `after/plugin/**/*.lua`). Live queries and mutations sit under `forn.live` so a future cross-process Unix socket (`forn lua-api`) can dispatch directly into the same functions.

## Development Setup (Nix Flake + direnv)

```bash
direnv allow
```

`.envrc` runs a pure `use flake` devShell with Rust 1.100, `mold`, `clang`, `pkg-config`, `libghostty-vt`, native Wayland/Vulkan libraries, and a `nixVulkan` wrapper that automatically handles NixOS, non-NixOS NVIDIA (using the host Vulkan ICD without glibc conflicts), and non-NixOS Intel/AMD (`nixVulkanIntel`).

Without `direnv`:

```bash
nix develop
```

### Build & Run

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -- --check-config -c config/init.lua

# Run natively on Wayland (use nixVulkan on non-NixOS hosts):
nixVulkan cargo run
```

Build the Nix package directly:

```bash
nix build
./result/bin/forn --help
```

## Configuration

Copy [config/init.lua](config/init.lua) to `~/.config/forn/init.lua`:

```lua
local forn = require("forn")

forn.font = { family = "JetBrains Mono", size = 13.0 }
forn.window = { padding = 8, opacity = 0.95 }
forn.cursor = { style = "block", blink = false }
forn.colors = { background = "#1a1b26", foreground = "#c0caf5" }

forn.keys["ctrl+shift+c"] = forn.action.copy()
forn.keys["ctrl+shift+v"] = forn.action.paste()
forn.keys["ctrl+shift+r"] = forn.action.reload()

forn.on.title(function(ev)
  -- runs on OSC title updates
end)
```

- **Live reload:** press `Ctrl+Shift+R` or send `kill -USR1 <pid>`.
- **Plugins:** drop `.lua` files into `~/.config/forn/plugin/`, helper modules in `~/.config/forn/lua/`, packages in `~/.config/forn/pack/*/start/*/`, or overrides in `~/.config/forn/after/plugin/`. Pass `--noplugin` to start without plugins.
- **Validate config:** `forn --check-config` (or `forn --check-config -c path/to/init.lua`).
