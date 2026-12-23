-- forn's plain-Lua client library: what another program requires to talk to a
-- running forn window over its cross-process Unix socket ($FORN_SOCKET).
--
--   local forn = load(src)(my_transport)
--   local term = forn.connect()
--   print(term.screen_text({ format = "vt" }))
--   term:close()
--
-- Plain Lua on purpose — zero host JSON dependencies, identical 4-byte
-- big-endian length-prefixed JSON wire format to hexe and oslo.

local transport = ...

local HOSTS = { "forn", "krax", "oxin", "hexe", "oslo" }

if not transport then
  for _, name in ipairs(HOSTS) do
    local h = _G[name]
    if h and h.stream then
      transport = h.stream
      break
    end
  end
  transport = transport or _G.__stream
end

local M = { _NAME = "forn", _VERSION = 1 }

-- ---------------------------------------------------------------- JSON, in Lua

local ESCAPES = {
  ['"'] = '\\"', ['\\'] = '\\\\', ['\b'] = '\\b',
  ['\f'] = '\\f', ['\n'] = '\\n', ['\r'] = '\\r', ['\t'] = '\\t',
}

local function quote(s)
  return '"' .. s:gsub('[%c"\\]', function(c)
    return ESCAPES[c] or string.format('\\u%04x', c:byte())
  end) .. '"'
end

local function is_list(t)
  local n = 0
  for _ in pairs(t) do n = n + 1 end
  return n == #t
end

local function encode(v, depth)
  depth = (depth or 0) + 1
  if depth > 24 then error("forn: value nested too deeply to send", 0) end

  local kind = type(v)
  if v == nil then return "null" end
  if kind == "boolean" then return tostring(v) end
  if kind == "string" then return quote(v) end
  if kind == "number" then
    if v ~= v or v == math.huge or v == -math.huge then
      error("forn: " .. tostring(v) .. " cannot be sent", 0)
    end
    return (math.type and math.type(v) == "integer") and string.format("%d", v) or tostring(v)
  end
  if kind ~= "table" then error("forn: cannot send a " .. kind, 0) end

  local out = {}
  if is_list(v) then
    for i = 1, #v do out[#out + 1] = encode(v[i], depth) end
    return "[" .. table.concat(out, ",") .. "]"
  end
  for key, value in pairs(v) do
    if type(key) ~= "string" then error("forn: only string keys can be sent", 0) end
    out[#out + 1] = quote(key) .. ":" .. encode(value, depth)
  end
  return "{" .. table.concat(out, ",") .. "}"
end

local function decode(s)
  local at = 1

  local function fail(why)
    error("forn: bad reply at " .. at .. ": " .. why, 0)
  end

  local function skip()
    while true do
      local c = s:sub(at, at)
      if c == " " or c == "\t" or c == "\n" or c == "\r" then at = at + 1 else return end
    end
  end

  local function literal(word, val)
    if s:sub(at, at + #word - 1) == word then
      at = at + #word
      return val, true
    end
    return nil, false
  end

  local value

  local function str()
    at = at + 1
    local out = {}
    while true do
      local c = s:sub(at, at)
      if c == "" then fail("unterminated string") end
      if c == '"' then at = at + 1; return table.concat(out) end
      if c == "\\" then
        local e = s:sub(at + 1, at + 1)
        at = at + 2
        if e == "n" then out[#out + 1] = "\n"
        elseif e == "t" then out[#out + 1] = "\t"
        elseif e == "r" then out[#out + 1] = "\r"
        elseif e == "b" then out[#out + 1] = "\b"
        elseif e == "f" then out[#out + 1] = "\f"
        elseif e == "u" then
          local hex = s:sub(at, at + 3)
          at = at + 4
          local code = tonumber(hex, 16) or 0
          out[#out + 1] = (code < 128) and string.char(code) or "?"
        else out[#out + 1] = e end
      else
        out[#out + 1] = c
        at = at + 1
      end
    end
  end

  function value()
    skip()
    local c = s:sub(at, at)
    if c == '"' then return str() end
    if c == "{" then
      at = at + 1
      local out = {}
      skip()
      if s:sub(at, at) == "}" then at = at + 1; return out end
      while true do
        skip()
        if s:sub(at, at) ~= '"' then fail("wanted a key") end
        local key = str()
        skip()
        if s:sub(at, at) ~= ":" then fail("wanted ':'") end
        at = at + 1
        out[key] = value()
        skip()
        local sep = s:sub(at, at)
        at = at + 1
        if sep == "}" then return out end
        if sep ~= "," then fail("wanted ',' or '}'") end
      end
    end
    if c == "[" then
      at = at + 1
      local out = {}
      skip()
      if s:sub(at, at) == "]" then at = at + 1; return out end
      while true do
        out[#out + 1] = value()
        skip()
        local sep = s:sub(at, at)
        at = at + 1
        if sep == "]" then return out end
        if sep ~= "," then fail("wanted ',' or ']'") end
      end
    end
    local got, found = literal("true", true)
    if found then return got end
    got, found = literal("false", false)
    if found then return got end
    got, found = literal("null", nil)
    if found then return got end

    local number = s:match("^-?%d+%.?%d*[eE]?[-+]?%d*", at)
    if number and #number > 0 then
      at = at + #number
      return tonumber(number) or fail("bad number")
    end
    fail("unexpected " .. (c == "" and "end of reply" or ("'" .. c .. "'")))
  end

  return value()
end

-- ------------------------------------------------------------------ the frame

local function frame(body)
  local n = #body
  return string.char(
    math.floor(n / 16777216) % 256,
    math.floor(n / 65536) % 256,
    math.floor(n / 256) % 256,
    n % 256
  ) .. body
end

local function be32(s)
  return s:byte(1) * 16777216 + s:byte(2) * 65536 + s:byte(3) * 256 + s:byte(4)
end

local function exactly(handle, n)
  local parts, have = {}, 0
  while have < n do
    local chunk, why = handle:recv(n - have)
    if not chunk then return nil, why end
    if #chunk == 0 then return nil, "forn closed the connection" end
    parts[#parts + 1] = chunk
    have = have + #chunk
  end
  return table.concat(parts)
end

-- ------------------------------------------------------------------ discovery

local function runtime_dir(tool)
  local base = os.getenv("XDG_RUNTIME_DIR")
  if base and base ~= "" then return base .. "/" .. tool end
  return "/tmp/" .. tool .. "-" .. (os.getenv("UID") or "0")
end

local function host_fs()
  for _, name in ipairs(HOSTS) do
    local h = _G[name]
    if h and h.fs and h.fs.ls then return h.fs end
  end
  return nil
end

local function own_socket_path()
  for _, name in ipairs(HOSTS) do
    local h = _G[name]
    if h and h._socket_path then return h._socket_path end
  end
  return nil
end

local function find(where)
  if type(where) == "table" and type(where.path) == "string" then
    return { where.path }
  end
  if where == nil then
    local env_sock = os.getenv("FORN_SOCKET")
    if env_sock and env_sock ~= "" then return { env_sock } end
  end
  local dir = runtime_dir("forn")
  local fs = host_fs()
  if not fs then return {} end
  local entries = fs.ls(dir) or {}
  local out = {}
  for _, name in ipairs(entries) do
    if name:sub(-5) == ".sock" then
      if type(where) ~= "string" or name == where or name == (where .. ".sock") then
        out[#out + 1] = dir .. "/" .. name
      end
    end
  end
  table.sort(out)
  return out
end

-- ---------------------------------------------------------------- the session

local Session = {}
Session.__index = Session

function Session:call(name, ...)
  if not transport then return nil, "no stream transport available" end
  if not self.handle then
    local h, why = transport.connect(self.path, self.timeout_ms)
    if not h then return nil, why end
    self.handle = h
  end

  local args = { ... }
  local body = { call = name }
  if #args > 0 then body.args = args end

  local sent, gone = self.handle:send(frame(encode(body)))
  if not sent then
    self:close()
    return nil, gone
  end

  local head, cut = exactly(self.handle, 4)
  if not head then
    self:close()
    return nil, cut
  end
  local reply_body, trimmed = exactly(self.handle, be32(head))
  if not reply_body then
    self:close()
    return nil, trimmed
  end

  local reply = decode(reply_body)
  if not reply.ok then return nil, reply.error or "forn refused the call" end
  local values = reply.result or {}
  local unpack_fn = table.unpack or unpack
  return unpack_fn(values, 1, reply.n or #values)
end

function Session:close()
  if self.handle then
    pcall(function() self.handle:close() end)
    self.handle = nil
  end
  return true
end

-- Explicit small exposed surface (audited by reading this table).
local VERBS = {
  "screen_text",
  "window",
  "title",
  "cwd",
  "colors",
  "set_colors",
  "set_opacity",
  "set_font_size",
  "reload",
  "verbs",
  "client",
}

function M.connect(where)
  if not transport then return nil, "no stream transport available" end
  local timeout_ms = (type(where) == "table" and where.timeout_ms) or 1000
  local candidates = find(where)
  local path = candidates[1]
  if not path then return nil, "no running forn socket found" end

  if own_socket_path() == path then
    return nil, "refusing to connect to our own forn instance from inside its event loop"
  end

  local h, why = transport.connect(path, timeout_ms)
  if not h then return nil, why end

  local s = setmetatable({ path = path, timeout_ms = timeout_ms, handle = h }, Session)
  for _, verb in ipairs(VERBS) do
    s[verb] = function(...) return s:call(verb, ...) end
  end
  return s
end

function M.fetch(where, verb, ...)
  if type(verb) ~= "string" then
    return nil, "fetch needs a verb: fetch(where, 'name', ...)"
  end
  local s, why = M.connect(where)
  if not s then return nil, why end
  local pack_fn = table.pack or function(...) return { n = select("#", ...), ... } end
  local unpack_fn = table.unpack or unpack
  local out = pack_fn(s:call(verb, ...))
  s:close()
  return unpack_fn(out, 1, out.n)
end

function M.where(name)
  return find(name)[1]
end

function M.sockets(name)
  return find(name)
end

return M
