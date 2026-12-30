# Forn

Forn is a single-window Linux terminal with Lua 5.4 configuration and plugins.
It runs directly on Wayland, uses libghostty-vt for terminal emulation, and
draws text, images and overlays with wgpu on Vulkan. Each window has its own
PTY and optional Unix socket. Use a compositor or multiplexer for splits and tabs.

## Run it

With Nix and flakes enabled, run these commands from the repository root.

```sh
nix build
./result/bin/forn --help
./result/bin/forn
```

You need a Wayland session, a working Vulkan driver and a monospace font.
On non-NixOS systems the development shell includes a Vulkan wrapper.

```sh
nix develop
nixVulkan cargo run --locked
# Software Vulkan for testing or troubleshooting
FORN_SOFTWARE_VULKAN=1 nixVulkan cargo run --locked
```

Without Nix, use a recent Rust toolchain (tested with 1.100), a C toolchain,
pkg-config, Wayland and xkbcommon development libraries, and the Vulkan loader.
Install libghostty-vt with Kitty graphics and PNG support at the revision
pinned in [flake.nix](flake.nix). Make its pkg-config metadata visible to
the build, then run `cargo build --release --locked`. The binary is
`target/release/forn`. The Nix build is the tested reference environment.

Optional desktop helpers are `xdg-open` for links, `gdbus` for portal theme
changes and `notify-send` for notifications while unfocused.

## First configuration

Forn runs with built-in defaults. To start from the [example](config/init.lua)
without overwriting an existing configuration, run the following.

```sh
dir="${XDG_CONFIG_HOME:-$HOME/.config}/forn"
mkdir -p "$dir"
cp -n config/init.lua "$dir/init.lua"
forn --check-config
```

```lua
local forn = require("forn")
forn.font = { family = "JetBrains Mono", size = 13 }
forn.window = { padding = 8, opacity = 0.96 }
forn.keys["ctrl+shift+o"] = function(live)
  live.set_opacity(live.window().opacity < 0.99 and 1 or 0.90)
end
```

Press **Ctrl+Shift+R** or send `SIGUSR1` to reload. A failed init script
leaves the previous configuration active. Individual plugin errors are logged
during interactive startup and reload. `--check-config` exits unsuccessfully
on a plugin load error. Validation executes Lua, so only check trusted files.

See [Lua configuration and plugins](docs/configuration.md) and
[local IPC](docs/ipc.md) for the full interfaces.

## Everyday use

| Shortcut | Action |
| --- | --- |
| Ctrl+Shift+? | Show the current bindings and mouse tips |
| Ctrl+Shift+C / V | Copy selection / paste clipboard |
| Ctrl+Shift+F | Search scrollback. Enter moves forward, Shift+Enter moves back, Esc closes |
| Ctrl+Shift+E | Open scrollback in a new window using `$VISUAL`, `$EDITOR` or `vi` |
| Ctrl+Shift+H | Type a hint label to copy a path or Git hash, or open and copy a URL. Hold Shift to only copy |
| Ctrl+Shift+Up / Down | Previous / next shell prompt |
| Ctrl+Shift+G | Copy the last command output |
| Ctrl+Shift+= / - / 0 | Increase, decrease or reset font size |
| Shift+PageUp / PageDown | Scroll by a page |
| Shift+drag / Shift+Alt+drag | Select through mouse tracking / select a rectangle |
| Ctrl+click / middle-click | Open a link / paste the clipboard |

Prompt navigation and command output selection need OSC 133 markers from
your shell. Forn does not install shell hooks. The terminal supports the Kitty
keyboard and graphics protocols, animated images, OSC 8 links, synchronized
output, fractional scaling, ligatures, colored underlines and procedural box drawing.

Drop local files to choose copy, move, symlink, paste paths or change directory.
The picker inserts POSIX shell commands for review. Check the command and
destination before pressing Enter, particularly in a remote shell or TUI.

### Security defaults

- **Ctrl+Shift+Y** confirms a pending request and **Esc** cancels. Multiline or
  control-character pastes and OSC 52 clipboard writes ask first. Clipboard
  reads through OSC 52 are unsupported.
- Closing a window asks first when a separate foreground process group is
  active or a command was passed with `-e` or `--`. Background jobs and
  programs sharing the shell's process group may go undetected.
- Inline Kitty images work by default. Local files and shared memory require
  explicit opt-in under [forn.security](docs/configuration.md#security).
- Scrollback export uses a private temporary file, removed on normal editor
  window exit. Editor backups and crash recovery files follow editor settings.
- IPC is enabled by default. Other processes running as your user can read
  screen contents. Set `forn.ipc = { enabled = false }` and restart to disable it.

## Command line

```sh
forn -c config/init.lua --check-config
forn --noplugin -t Project --app-id project -d "$HOME" -e sh -l
forn --layer=top
forn --shader "$PWD/examples/cursor-trail.wgsl"
forn lua-api
```

`-c` selects a configuration file. `--noplugin` skips plugin discovery.
`-t` sets the initial title, `--app-id` sets the Wayland application ID,
and `-d` selects the starting directory. Everything after `-e` or `--` is
the command and its arguments. Layer mode requires a compositor supporting
`zwlr_layer_shell_v1`. Run `forn --help` for aliases and `forn --version` for the version.

## Development

Enter `nix develop` or use `direnv allow` after reviewing the flake.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run --locked -- --check-config -c config/init.lua
```

For the optional Wayland integration test, run `nix develop --command cargo build --locked`
then `bash tests/headless.sh` from your normal shell. It requires Cage, Python 3,
GNU timeout and a populated Nix dev shell. It starts an isolated compositor with
Mesa Lavapipe, queries the terminal over IPC, reloads the config and checks shutdown.
It does not compare pixels or measure hardware performance.
