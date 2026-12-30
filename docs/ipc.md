# Window IPC

Each window listens on `$XDG_RUNTIME_DIR/forn/forn-<pid>.sock`, falling back
to `/tmp/forn-<uid>/` if the runtime variable is empty. The child receives
the socket path in `$FORN_SOCKET`. The directory must be private and owned by
the current user. Forn creates it with mode 0700, sets the socket to 0600
and checks peer credentials. Any process running as the same user can read
the screen and change display settings. Disable the listener with
`forn.ipc = { enabled = false }` before launching a window.

## Lua

In a config or plugin use `require("forn").live` directly. For a separate Lua
host, export the client with `forn lua-api > forn-client.lua` and provide a
stream transport with `connect(path, timeout_ms)`. Its connection must
implement `:send(bytes)`, `:recv(count)` and `:close()`.

```lua
local client = assert(loadfile("forn-client.lua"))(transport)
local window = assert(client.connect({ path = os.getenv("FORN_SOCKET") }))
print(window.screen_text({ format = "plain", max_bytes = 4096 }))
window:close()
```

The client refuses connections to its own host window to avoid blocking its
event loop. Close a session after a batch and reconnect after idle expiry.

| Local live function and remote verb | Result or effect |
| --- | --- |
| `window()` | cols, rows, title, cwd, opacity and font_size |
| `title()`, `cwd()` | Current reported title or working directory |
| `screen_text(opts)` | Screen contents. Format defaults to `"vt"`, or use `"plain"`. Default limit is 1 MiB, maximum 4 MiB |
| `colors()` | Current foreground, background, cursor colors, selection background and palette |
| `set_colors(table)` | Apply color overrides |
| `set_font_size(points)`, `set_opacity(value)` | Set an absolute size or opacity |
| `reload()` | Queue configuration reload |
| `verbs()`, `client()` | List permitted remote calls or return the Lua client source |

Only in-process Lua can call `live.send_text(text)` and `live.quit()`.
Mutations are queued and processed by the Wayland event loop.

## Wire format

Each message starts with a four-byte unsigned big-endian byte count followed
by that many bytes of UTF-8 JSON. Requests and replies use the same framing.
For example, the following lines show a request and its response without
the length prefixes.

```json
{"call":"title","args":[]}
{"ok":true,"n":1,"result":["forn"]}
```

Pass a single argument with `"arg"` or positional arguments with `"args"`.
Errors have `"ok":false` and an `"error"` string. See the
[Python smoke test](../tests/headless.py) for a complete client.

Each window accepts up to eight connections, with a two-second idle timeout.
The server limits request bodies to 64 KiB, JSON nesting to 24 levels and
encoded replies to 4 MiB. JSON escaping adds overhead, so request smaller
screen captures when needed. The server may disconnect clients that exceed
the queued response limit or pipeline more than 64 requests in one dispatch.
