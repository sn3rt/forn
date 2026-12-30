"""Run inside Forn under a headless compositor. See README for the invocation."""
import json
import os
import socket
import struct
import time
from pathlib import Path


def call(stream, verb):
    body = json.dumps({"call": verb}).encode()
    stream.sendall(struct.pack(">I", len(body)) + body)
    size, = struct.unpack(">I", stream.recv(4, socket.MSG_WAITALL))
    reply = json.loads(stream.recv(size, socket.MSG_WAITALL))
    assert reply["ok"], reply
    return reply["result"][0]


print("\033]2;forn-smoke\007\033[4:3;58:2::255:0:0munderlined\033[0m", flush=True)
with socket.socket(socket.AF_UNIX) as client:
    client.settimeout(3)
    client.connect(os.environ["FORN_SOCKET"])
    time.sleep(0.2)
    assert call(client, "title") == "forn-smoke"
    assert "underlined" in call(client, "screen_text")
    assert call(client, "reload")
    time.sleep(0.2)
    assert call(client, "window")["title"] == "forn-smoke"
Path(os.environ["XDG_RUNTIME_DIR"], "forn-smoke-ok").touch()
