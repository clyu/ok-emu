#!/usr/bin/env python3
"""Command-line MCP client for ok-emu's Streamable HTTP server (standard library only, but for
sheets of pictures, which take Pillow).

It connects only for the duration of a call, so an emulator can be driven without
registering it as an MCP server in the MCP client (which would connect at startup).

Command line (the options may also follow the command):
    ok_emu_mcp.py [--port N | --url URL] tools [NAME ...]
    ok_emu_mcp.py [--port N | --url URL] call TOOL [key=value ... | '{"key": ...}']
    ok_emu_mcp.py [--port N] start [ROM] [--core NAME] [--play MOVIE] [--engine E]
                  [--ok-emu PATH]
    ok_emu_mcp.py [--port N] stop
    ok_emu_mcp.py batch ROM STEP... [--core NAME] [--play MOVIE] [--engine E] [--ok-emu PATH]
    ok_emu_mcp.py sheet PICTURE... --to PATH [--cols N] [--crop X,Y,W,H] [--scale N]

`start` runs a headless ok-emu of your own (port 6503 by default, as 6502 is normally the
user's window) and `stop` ends it. While one runs, a call without a port is refused rather
than sent to 6502. The ROM's file name chooses the core, whose tools the instance then
serves; `--core` names it for an instance without a ROM. It runs target/debug/ok-emu, the
build of code being changed (`cargo build`), unless `--ok-emu` names another.

`batch` runs an ok-emu of its own over stdio for its steps and ends it, so it uses no port and
any number can run side by side. It starts paused at power-on, with a new cartridge's saves
whatever lies next to the ROM, and leaves that file alone: only a state it saves outlasts it.
Each STEP is one argument, a tool and its arguments as for `call`, plus `to=PATH` to write the
result's image there. The steps stop at the first error, and the last line of the output gives
how many ran and the exit status:

    ok_emu_mcp.py batch game.sfc 'load_state path=a.state' 'set_input buttons=a frames=5' \\
        'step_frame count=60' 'screenshot to=f.png' 'save_state path=b.state'

That explores a game in a fraction of a second per try, where `ok-emu run --headless --press ...`
starts at power-on each time. A movie gives the first state, and any number of its frames in one
pass, the same pictures as `ok-emu run --play a.okmv --frames N --screenshot` makes:

    ok-emu run game.sfc --headless --frames 6000 --press start@400 --record a.okmv
    ok_emu_mcp.py batch game.sfc --play a.okmv 'run_until frame=3000 max_frames=36000' \\
        'screenshot to=f3000.png' 'run_until frame=6000 max_frames=36000' 'save_state path=a.state'

A state keeps the frame number, so what is tried from it can be added to the presses: at frame
F, `set_input buttons=a frames=5` is `--press a@F-(F+4)`, `reset` is `--press reset@F` and `reset
hard=true` is `--press power@F`, after which the tools count frames from 0 again. `set_input`'s
`frames` count down at every `step_frame`, also at one that a breakpoint stops within the frame:
with breakpoints, hold without `frames` and release at a frame number.

A sheet, many small pictures side by side in one, shows at a glance how a scene scrolls, where a
picture breaks or how two builds differ. In `batch`, the step `sheet` makes one of the game's
frames: it runs `every` frames and takes a screenshot, `count` times, and writes the frame's
number above each. The end of the movie or a breakpoint ends it early, with the picture there:

    ok_emu_mcp.py batch game.sfc --play a.okmv 'sheet every=300 count=100 to=play.png'

The command `sheet` puts pictures that exist side by side, under their names, each cut to `--crop`
and enlarged `--scale` times first: those of two builds, of several ROMs, or without some layers.

    ok_emu_mcp.py sheet {old,new}-{100,200,300}.png --cols 3 --to pairs.png

Pictures that do not fit in one sheet of 2000x2000, above which Claude Code shrinks what it
reads, go on in the next: `play-0.png`, `play-1.png`...

To examine a moment of the user's game, have them record it in their window with F6, which
starts and stops. The movie goes to $XDG_DATA_HOME/ok-emu/<core>/movies/<sha1>.okmv, by default
in ~/.local/share: ask for a copy if a sandbox hides that. Emulation is deterministic, so
`start ROM --play MOVIE`, or `batch` with it, brings the same moment back; when the movie runs out,
the input is yours.

To find a variable of a game, narrow its address down with `memsearch_start` and
`memsearch_filter` while the value changes in the game, then confirm it from the game's own code,
with a write breakpoint, or for an NES game with `ok-emu disasm ROM --writes 079F`, which lists the
instructions in PRG-ROM that write it.

Paths given to a tool (`save_state`, `load_state`, `load_rom`) are read by ok-emu, from the
directory it was started in: for the user's window that is usually the repository's root.

Values are read by the type of their parameter (see `parse_args`): addresses and register
values are hex (`address=6000` is $6000; the shell expands a `$` outside single quotes, so
`address=$6000` arrives as `address=000`, which is $0000), lists take names joined by `+` or
`,` (`buttons=a+right`), strings stay as given (`path=1.sav`), and other values are JSON
when they parse (`count=16`, `hard=true`). A single JSON object passes as it is, its
integers decimal. Image results are written as PNG files and their paths printed.

From Python:
    sys.path.insert(0, "scripts")
    from ok_emu_mcp import Client
    with Client(port=6503) as c:
        print(c.text("get_status"))
        print(c.save_images(c.call("screenshot", scale=2), "title"))

`StdioClient(rom, play=movie)` is the same with an ok-emu of its own, as `batch` runs it.

`Client.call` writes the images of a result to files under target/ok-emu-mcp/ and returns
their paths in place of the base64 data; `save_images`, a method and a function of the
module, renames them after a chosen stem. `write_sheets` makes sheets.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

from console_roms import companions

DEFAULT_PORT = 6502
PROTOCOL_VERSION = "2025-06-18"
INVALID_PARAMS = -32602  # JSON-RPC error code
REPO = Path(__file__).resolve().parent.parent
# Under target/ so it is ignored by git and not on a RAM-backed /tmp.
IMAGE_DIR = REPO / "target" / "ok-emu-mcp"
# `start`: the PID and log of each instance, by port, and its data directory (cheats, saved
# states), apart from the window's, whose per-ROM cheat lists it would otherwise change.
RUN_DIR = IMAGE_DIR
OWN_PORT = 6503
OK_EMU = REPO / "target" / "debug" / "ok-emu"
SHEET_SIDE = 2000  # the longest side of a picture that Claude Code's Read does not shrink


class McpError(Exception):
    """Transport or protocol failure (server not running, bad response, ...)."""

    def __init__(self, message: str, code: int | None = None):
        super().__init__(message)
        self.code = code  # the JSON-RPC error code, if the server sent one


class ToolError(Exception):
    """The tool ran and reported an error (isError)."""


class Client:
    """One MCP session with an ok-emu HTTP server; closes the session on exit."""

    def __init__(
        self,
        url: str | int | None = None,
        port: int | None = None,
        timeout: float = 600,
        image_dir: Path = IMAGE_DIR,
    ):
        """Connects to `url`, or to `port` on this machine (6502 if neither is given)."""
        if isinstance(url, int):  # Client(6503)
            url, port = None, url
        if url is None and port is None:
            port = _default_port()
        self.url = url or f"http://127.0.0.1:{port}/mcp"
        self.timeout = timeout
        self.image_dir = image_dir
        self.session_id: str | None = None
        self.protocol = PROTOCOL_VERSION
        self._next_id = 0
        self._tools: list[dict] | None = None
        init = self._request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "ok_emu_mcp.py", "version": "1"},
            },
        )
        self.protocol = init.get("protocolVersion", PROTOCOL_VERSION)
        self.server_info = init.get("serverInfo", {})
        self.instructions = init.get("instructions", "")
        self._post({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def __enter__(self) -> Client:
        return self

    def __exit__(self, *exc) -> None:
        self.close()

    def close(self) -> None:
        """End the server-side session (best effort)."""
        if self.session_id is None:
            return
        req = urllib.request.Request(self.url, method="DELETE", headers=self._headers())
        try:
            urllib.request.urlopen(req, timeout=5).close()
        except (urllib.error.URLError, OSError):
            pass
        self.session_id = None

    # --- tools ---

    def tools(self) -> list[dict]:
        out, cursor = [], None
        while True:
            res = self._request("tools/list", {"cursor": cursor} if cursor else {})
            out += res.get("tools", [])
            cursor = res.get("nextCursor")
            if not cursor:
                self._tools = out
                return out

    def tool(self, name: str) -> dict:
        """The tool called `name`, with its input schema; raises ToolError if there is none."""
        tools = self.tools() if self._tools is None else self._tools
        for t in tools:
            if t["name"] == name:
                return t
        names = ", ".join(sorted(t["name"] for t in tools))
        raise ToolError(f"{name}: no such tool; the core has {names}")

    def call(self, tool: str, args: dict | None = None, /, **kwargs) -> list[dict]:
        """Call `tool` and return its content blocks.

        Arguments go as keywords, as a dict, or both: `call("step_frame", count=2)` and
        `call("step_frame", {"count": 2})`. Raises ToolError when the tool reports an error,
        such as an argument it does not take, or does not exist. Image blocks come back with
        the `path` of a file in `image_dir`, named after the tool, in place of their base64
        `data`.
        """
        arguments = {**(args or {}), **kwargs}
        try:
            res = self._request("tools/call", {"name": tool, "arguments": arguments})
        except McpError as e:
            # The server reports an unknown tool as invalid parameters, without its name.
            if e.code == INVALID_PARAMS:
                self.tool(tool)
            raise
        content = res.get("content", [])
        if res.get("isError"):
            raise ToolError(f"{tool}: {_joined_text(content)}")
        return _write_images(content, tool, self.image_dir)

    def text(self, tool: str, args: dict | None = None, /, **kwargs) -> str:
        """Call `tool` like `call` and return its text blocks joined by newlines."""
        return _joined_text(self.call(tool, args, **kwargs))

    def save_images(
        self, content: list[dict], stem: str | None = None, directory: Path | None = None
    ) -> list[Path]:
        """The module's `save_images`, in this client's `image_dir` by default."""
        return save_images(content, stem, self.image_dir if directory is None else directory)

    # --- transport ---

    def _headers(self) -> dict[str, str]:
        h = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            "MCP-Protocol-Version": self.protocol,
        }
        if self.session_id:
            h["Mcp-Session-Id"] = self.session_id
        return h

    def _request(self, method: str, params: dict) -> dict:
        self._next_id += 1
        rid = self._next_id
        msg = self._post({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}, rid)
        if msg is None:
            raise McpError(f"{method}: no response from {self.url}")
        if "error" in msg:
            err = msg["error"]
            raise McpError(f"{method}: {err.get('message')} ({err.get('code')})", err.get("code"))
        return msg.get("result", {})

    def _post(self, msg: dict, rid: int | None = None) -> dict | None:
        req = urllib.request.Request(
            self.url, data=json.dumps(msg).encode(), headers=self._headers(), method="POST"
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as r:
                self.session_id = self.session_id or r.headers.get("Mcp-Session-Id")
                ctype = r.headers.get("Content-Type", "")
                body = r.read().decode()
        except urllib.error.HTTPError as e:
            detail = e.read().decode(errors="replace").strip()
            raise McpError(f"HTTP {e.code} from {self.url}: {detail or e.reason}") from None
        except (urllib.error.URLError, OSError) as e:
            reason = getattr(e, "reason", e)
            raise McpError(
                f"cannot reach an ok-emu MCP server at {self.url} ({reason}). The user's window"
                " serves port 6502 when started with `ok-emu run <rom> --mcp http`; start one of"
                " your own with `ok_emu_mcp.py start [<rom>]` (port 6503)."
            ) from None
        if rid is None or not body.strip():
            return None
        messages = _sse_messages(body) if "text/event-stream" in ctype else [json.loads(body)]
        # Skip server-initiated notifications/requests; keep the response to this request.
        return next((m for m in messages if m.get("id") == rid), None)


class StdioClient(Client):
    """One MCP session with an ok-emu of its own over stdio, which ends with the session.

    The ROM is loaded through a symlink in a private directory, where the instance looks for
    its battery save and writes it, and which goes with the session.
    """

    def __init__(
        self,
        rom: str | Path,
        play: str | None = None,
        engine: str | None = None,
        ok_emu: Path = OK_EMU,
        core: str | None = None,
        timeout: float = 600,
        image_dir: Path = IMAGE_DIR,
    ):
        if not os.access(ok_emu, os.X_OK):
            raise McpError(f"{ok_emu} is not an executable; build it with `cargo build`")
        rom = Path(rom).resolve()
        if not rom.is_file():
            raise McpError(f"{rom}: no such file")
        RUN_DIR.mkdir(parents=True, exist_ok=True)
        self._dir = tempfile.TemporaryDirectory(prefix="stdio-", dir=RUN_DIR)
        link = Path(self._dir.name) / rom.name
        link.symlink_to(rom)
        for file in companions(rom):
            if file.is_relative_to(rom.parent):
                beside = link.parent / file.relative_to(rom.parent)
                beside.parent.mkdir(parents=True, exist_ok=True)
                beside.symlink_to(file)
        cmd = [str(ok_emu)] + (["--core", core] if core else [])
        cmd += ["run", "--headless", "--mcp", "stdio"]
        cmd += ["--play", play] if play else []
        cmd += ["--engine", engine] if engine else []
        cmd += [str(link)]
        env = {**os.environ, "XDG_DATA_HOME": str(RUN_DIR / "xdg")}
        self._stderr = tempfile.TemporaryFile()
        self._received = b""
        # A socket rather than pipes: `main` leaves SIGPIPE at its default, which would end this
        # process without a word when writing to an ok-emu that has died.
        self._sock, theirs = socket.socketpair()
        self._proc: subprocess.Popen | None = subprocess.Popen(
            cmd, stdin=theirs, stdout=theirs, stderr=self._stderr, env=env
        )
        theirs.close()
        try:
            super().__init__(url=f"stdio of {ok_emu}", timeout=timeout, image_dir=image_dir)
        except BaseException:
            self.close()
            raise

    def close(self) -> None:
        """Close its input, on which it exits, and remove the private directory."""
        if self._proc is None:
            return
        proc, self._proc = self._proc, None
        try:
            self._sock.shutdown(socket.SHUT_WR)
        except OSError:
            pass  # it has already exited
        try:
            proc.wait(5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        self._sock.close()
        self._stderr.close()
        self._dir.cleanup()

    def _post(self, msg: dict, rid: int | None = None) -> dict | None:
        deadline = time.monotonic() + self.timeout
        try:
            self._sock.settimeout(self.timeout)
            self._sock.sendall(json.dumps(msg).encode() + b"\n", getattr(socket, "MSG_NOSIGNAL", 0))
            while rid is not None:
                reply = json.loads(self._line(deadline))
                # Skip server-initiated notifications/requests, as over HTTP.
                if reply.get("id") == rid:
                    return reply
        except socket.timeout:
            raise McpError(f"ok-emu did not answer within {self.timeout} s") from None
        except OSError:
            raise self._exited() from None
        return None

    def _line(self, deadline: float) -> bytes:
        while (end := self._received.find(b"\n")) < 0:
            self._sock.settimeout(max(deadline - time.monotonic(), 0.001))
            chunk = self._sock.recv(1 << 16)
            if not chunk:
                raise self._exited()
            self._received += chunk
        line, self._received = self._received[:end], self._received[end + 1 :]
        return line

    def _exited(self) -> McpError:
        try:
            status = self._proc.wait(5)
        except subprocess.TimeoutExpired:
            status = "unknown"
        self._stderr.seek(0)
        tail = self._stderr.read()[-2000:].decode(errors="replace").strip()
        return McpError(f"ok-emu exited with status {status}: {tail}")


def _default_port() -> int:
    """6502, unless instances of our own run: then the caller has to say which it means."""
    own = own_instances()
    if not own:
        return DEFAULT_PORT
    ports = ", ".join(f"{port} (pid {pid})" for port, pid in sorted(own.items()))
    raise McpError(
        f"no port given, and ok_emu_mcp.py started instances on {ports}: pass --port (port= from"
        f" Python) with one of them, or {DEFAULT_PORT} for the user's window"
    )


# --- instances of our own ---


def _pid_file(port: int) -> Path:
    return RUN_DIR / f"{port}.pid"


def _serves(pid: int, port: int) -> bool:
    """Whether process `pid` runs and serves MCP on `port`: once a process ends, its PID can
    go to another one."""
    try:
        args = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
    except FileNotFoundError:
        if Path("/proc/self").exists():
            return False
        try:  # no /proc: the PID alone
            os.kill(pid, 0)
            return True
        except OSError:
            return False
    except OSError:
        return False
    return b"--mcp" in args and f"http:{port}".encode() in args


def _accepts(port: int) -> bool:
    """Whether something accepts connections on `port` of this machine."""
    try:
        socket.create_connection(("127.0.0.1", port), 1).close()
        return True
    except OSError:
        return False


def own_instances() -> dict[int, int]:
    """The ports and PIDs of the instances `start` started that still run; forgets the rest."""
    out = {}
    for f in RUN_DIR.glob("*.pid"):
        try:
            port, pid = int(f.stem), int(f.read_text())
        except ValueError:
            continue
        if _serves(pid, port):
            out[port] = pid
        else:
            f.unlink(missing_ok=True)
    return out


def start_instance(
    port: int = OWN_PORT,
    rom: str | None = None,
    play: str | None = None,
    engine: str | None = None,
    ok_emu: Path = OK_EMU,
    wait: float = 10,
    core: str | None = None,
) -> tuple[int, int | None]:
    """Start a headless ok-emu serving MCP on `port` and wait until it answers.

    An instance started here before on `port` is stopped first. Returns the new PID and the
    PID it replaced, if any. Paths are
    relative to the current directory, which the instance keeps, also for the paths given to
    its tools later. The instance writes the battery save of `rom` next to it, as the window
    does (`save_file`).
    """
    if not os.access(ok_emu, os.X_OK):
        raise McpError(f"{ok_emu} is not an executable; build it with `cargo build`")
    replaced = stop_instance(port)
    if _accepts(port):
        raise McpError(
            f"port {port} is in use by a program ok_emu_mcp.py did not start, perhaps the user's"
            f" window; choose another --port, or find it with: ss -ltnp 'sport = :{port}'"
        )
    # ok-emu's own option comes before the command; the others are the core's.
    cmd = [str(ok_emu)] + (["--core", core] if core else [])
    cmd += ["run", "--headless", "--mcp", f"http:{port}"]
    cmd += ["--play", play] if play else []
    cmd += ["--engine", engine] if engine else []
    cmd += [rom] if rom else []
    RUN_DIR.mkdir(parents=True, exist_ok=True)
    log = RUN_DIR / f"{port}.log"
    env = {**os.environ, "XDG_DATA_HOME": str(RUN_DIR / "xdg")}
    with open(log, "wb") as out:
        # A session of its own: it outlives this process and the shell that ran it.
        proc = subprocess.Popen(
            cmd, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT, env=env,
            start_new_session=True,
        )
    _pid_file(port).write_text(f"{proc.pid}\n")
    deadline = time.monotonic() + wait
    while True:
        if proc.poll() is not None:
            _pid_file(port).unlink(missing_ok=True)
            tail = log.read_text(errors="replace")[-2000:].strip()
            raise McpError(f"ok-emu exited with status {proc.returncode}: {tail}")
        try:
            Client(port=port, timeout=2).close()
            return proc.pid, replaced
        except McpError:
            if time.monotonic() > deadline:
                stop_instance(port)
                raise McpError(f"ok-emu did not answer on port {port} within {wait} s; see {log}")
            time.sleep(0.05)


def save_file(port: int) -> str | None:
    """The file the instance on `port` writes the cartridge's battery-backed RAM to, if the
    loaded cartridge has some: the ROM's path with `.sav`."""
    with Client(port=port, timeout=10) as c:
        return json.loads(c.text("get_status")).get("save_file")


def stop_instance(port: int = OWN_PORT) -> int | None:
    """Stop the instance `start` started on `port`; returns its PID once the port is free
    again, or None if none ran.

    It goes by the PID that `start` saved, as a pattern for `pkill -f` would also match the
    shell running pkill, whose own command line contains the pattern.
    """
    pid = own_instances().get(port)
    if pid is None:
        return None
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            pass
        deadline = time.monotonic() + 5
        while _serves(pid, port) and time.monotonic() < deadline:
            time.sleep(0.02)
        if not _serves(pid, port):
            _pid_file(port).unlink(missing_ok=True)
            # A dying process stops being `_serves` as soon as its address space is released,
            # while its other threads still hold the listening socket for a moment.
            deadline = time.monotonic() + 5
            while _accepts(port) and time.monotonic() < deadline:
                time.sleep(0.02)
            return pid
    raise McpError(f"ok-emu (pid {pid}) on port {port} did not stop")


def _sse_messages(body: str) -> list[dict]:
    out = []
    for event in body.replace("\r\n", "\n").split("\n\n"):
        data = "\n".join(
            line[5:].removeprefix(" ") for line in event.split("\n") if line.startswith("data:")
        )
        if data.strip():
            out.append(json.loads(data))
    return out


def _joined_text(content: list[dict]) -> str:
    return "\n".join(b["text"] for b in content if b.get("type") == "text")


def _image_paths(images: list[dict], stem: str, directory: Path) -> list[Path]:
    """New file names in `directory` for the image blocks of one result, after `stem`."""
    directory.mkdir(parents=True, exist_ok=True)
    stamp = f"{time.strftime('%Y%m%d-%H%M%S')}-{time.time_ns() % 10**6:06d}"
    paths = []
    for i, block in enumerate(images):
        ext = block.get("mimeType", "image/png").split("/")[-1]
        suffix = f"-{i}" if len(images) > 1 else ""
        paths.append(directory / f"{stem}-{stamp}{suffix}.{ext}")
    return paths


def _write_images(content: list[dict], stem: str, directory: Path) -> list[dict]:
    """`content` with each image's base64 `data` written to a file and replaced by its `path`."""
    images = [b for b in content if b.get("type") == "image" and "data" in b]
    if not images:
        return content
    paths = iter(_image_paths(images, stem, directory))
    out = []
    for block in content:
        if block.get("type") == "image" and "data" in block:
            path = next(paths)
            path.write_bytes(base64.b64decode(block["data"]))
            block = {k: v for k, v in block.items() if k != "data"} | {"path": str(path)}
        out.append(block)
    return out


def save_images(
    content: list[dict], stem: str | None = None, directory: Path = IMAGE_DIR
) -> list[Path]:
    """Name the images of a tool result after `stem`, in `directory`; returns the file paths.

    A `stem` with a directory part, such as target/shots/title, is a path like any other,
    relative to the current directory rather than to `directory`. Images that `Client.call`
    wrote (with a `path`) are moved, and their blocks updated to the new path; blocks with
    base64 `data` are written. Without a `stem`, images already written stay where they are.
    """
    images = [b for b in content if b.get("type") == "image"]
    if stem is None:
        images = [b for b in images if "path" not in b]
        stem = "image"
    elif Path(stem).parent != Path("."):
        directory, stem = Path(stem).parent, Path(stem).name
    paths = _image_paths(images, stem, Path(directory)) if images else []
    for block, path in zip(images, paths):
        if "path" in block:
            shutil.move(block["path"], path)
        else:
            path.write_bytes(base64.b64decode(block["data"]))
            del block["data"]
        block["path"] = str(path)
    return [Path(b["path"]) for b in content if b.get("type") == "image"]


# --- command line ---


def parse_args(items: list[str], schema: dict | None = None) -> dict:
    """`key=value` pairs, read by the tool's input schema, or a single JSON object.

    On a command line every value is text, so its type comes from its parameter:
    - addresses and register values (an integer or a hex string): hex, with or without `$` or
      `0x`, as NES addresses are written. Read as JSON, digits alone would be decimal, and
      `address=6000` would be $1770 while `address=600A` is $600A.
    - lists of strings: a JSON list, or names joined by `+` or `,` (`buttons=a+right`;
      `buttons=` holds none).
    - strings: the text as given, so that `path=1.sav` or `label=10` stays a string.
    - anything else, and parameters the schema lacks: JSON when it parses (`count=16`,
      `hard=true`, `data=[169,0]`), else the text, which the server may take (`data=A900`);
      integers also take `$` or `0x` hex.
    A JSON object passes as it is, so its integers are decimal.
    """
    if len(items) == 1 and items[0].lstrip().startswith("{"):
        return json.loads(items[0])
    schema = schema or {}
    props, defs = schema.get("properties", {}), schema.get("$defs", {})
    args = {}
    for item in items:
        key, sep, text = item.partition("=")
        if not sep:
            raise SystemExit(f"argument '{item}' is not key=value")
        types, item_types = _json_types(props[key], defs) if key in props else (set(), set())
        args[key] = _value(key, text, types, item_types)
    return args


def _value(key: str, text: str, types: set[str], item_types: set[str]):
    """The value of `key=text` for a parameter of JSON `types` (empty if unknown), whose lists
    hold `item_types`."""
    if not text and "array" not in types:
        # Unquoted, `address=$C000` reaches us as `address=`: the shell expands $C000.
        raise SystemExit(
            f"{key}= has no value; if it was written with a $, the shell took it for a"
            f" variable: leave the $ out ({key}=C000) or quote the argument ('{key}=$C000')"
        )
    as_json = _json_or_none(text)
    if {"integer", "string"} <= types:
        return as_json if isinstance(as_json, str) else text  # the server reads it as hex
    if "array" in types and item_types <= {"string"} and not isinstance(as_json, list):
        return [b for b in re.split(r"[+,\s]+", text) if b]
    if types == {"string"}:
        return as_json if isinstance(as_json, str) else text
    kinds = {bool: "boolean", int: "integer", float: "number", list: "array", dict: "object"}
    if as_json is not None and kinds.get(type(as_json)) not in types and "string" in types:
        return text  # data=10 is the byte $10, not the number 10
    if "integer" in types and re.fullmatch(r"(\$|0[xX])[0-9a-fA-F]+", text):
        return int(re.sub(r"^(\$|0[xX])", "", text), 16)
    return text if as_json is None else as_json


def _json_or_none(text: str):
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        return None


def _json_types(prop: dict, defs: dict) -> tuple[set[str], set[str]]:
    """The JSON types a schema property allows (null aside), and those of its list items."""
    types, items = set(), set()
    subs = [defs.get(prop["$ref"].rsplit("/", 1)[-1], {})] if "$ref" in prop else []
    subs += prop.get("anyOf", []) + prop.get("oneOf", []) + prop.get("allOf", [])
    for s in subs:
        t, i = _json_types(s, defs)
        types |= t
        items |= i
    typ = prop.get("type", [])
    types |= set(typ if isinstance(typ, list) else [typ])
    if "items" in prop:
        items |= _json_types(prop["items"], defs)[0]
    for v in prop.get("enum", []) + ([prop["const"]] if "const" in prop else []):
        types.add("string" if isinstance(v, str) else "integer")
    types.discard("null")
    return types, items


def _type_name(prop: dict, defs: dict) -> str:
    """Short type of a JSON schema property: `hex`, `integer`, `[string]`, `cpu|ppu|...`."""
    ref = prop.get("$ref")
    if ref is None:
        # Optional enums come out as anyOf/allOf [{"$ref": ...}, {"type": "null"}].
        refs = [p["$ref"] for p in prop.get("anyOf", []) + prop.get("allOf", []) if "$ref" in p]
        ref = refs[0] if refs else None
    if ref is not None:
        prop = defs.get(ref.rsplit("/", 1)[-1], {})
    if "enum" in prop:
        return "|".join(str(v) for v in prop["enum"])
    if "const" in prop:
        return str(prop["const"])
    variants = [v for v in prop.get("oneOf") or prop.get("anyOf") or [] if v.get("type") != "null"]
    if variants:
        return "|".join(_type_name(v, defs) for v in variants)
    typ = prop.get("type", "any")
    if isinstance(typ, list):
        typ = "|".join(t for t in typ if t != "null")
    if typ == "integer|string":
        return "hex"  # an address or register value, which parse_args reads as hex
    if typ == "array":
        return f"[{_type_name(prop.get('items', {}), defs)}]"
    return typ


def describe(tool: dict) -> str:
    schema = tool.get("inputSchema", {})
    defs = schema.get("$defs", {})
    required = set(schema.get("required", []))
    params = [
        f"{name}{'' if name in required else '?'}:{_type_name(prop, defs)}"
        for name, prop in schema.get("properties", {}).items()
    ]
    summary = (tool.get("description") or "").strip().split("\n")[0]
    return f"{tool['name']}({', '.join(params)})\n    {summary}"


def _numbered(path: Path, count: int) -> list[Path]:
    """The paths of `count` files that go to `path`: `path-0`, `path-1`... if several."""
    return [path] if count == 1 else [path.with_stem(f"{path.stem}-{i}") for i in range(count)]


def _move_images(content: list[dict], path: Path) -> None:
    """Move the images of a result to `path` (`path-0`, `path-1`... if it has several)."""
    images = [b for b in content if b.get("type") == "image"]
    if not images:
        raise ToolError(f"to={path}: the result has no image")
    path.parent.mkdir(parents=True, exist_ok=True)
    for block, target in zip(images, _numbered(path, len(images))):
        shutil.move(block["path"], target)
        block["path"] = str(target)


def write_sheets(
    pictures: list[tuple[str, Path]],
    path: Path,
    cols: int | None = None,
    crop: tuple[int, int, int, int] | None = None,
    scale: int = 1,
) -> list[Path]:
    """Put `pictures`, each a label and a file, side by side in `path`; returns the files.

    There are several, `path-0`, `path-1`..., if the pictures do not fit in a square of
    SHEET_SIDE. `crop` is the left, top, width and height of the part to show of each.
    """
    try:
        from PIL import Image, ImageDraw
    except ImportError:
        raise ToolError("a sheet takes Pillow, which is not installed (python3-pil)") from None
    images = []
    for _, file in pictures:
        with Image.open(file) as image:
            image = image.convert("RGB")
        if crop:
            x, y, width, height = crop
            image = image.crop((x, y, x + width, y + height))
        size = (image.width * scale, image.height * scale)
        images.append(image.resize(size, Image.Resampling.NEAREST))
    gap, title = 4, 18
    width = max(i.width for i in images) + gap
    height = max(i.height for i in images) + title
    fit_cols, fit_rows = max(SHEET_SIDE // width, 1), max(SHEET_SIDE // height, 1)
    if cols is None:  # as many as rows, or more where those do not fit
        fewer = range(1, fit_cols)
        cols = next((c for c in fewer if c * min(c, fit_rows) >= len(images)), fit_cols)
    cells = [(label, image) for (label, _), image in zip(pictures, images)]
    sheets = [cells[i : i + cols * fit_rows] for i in range(0, len(cells), cols * fit_rows)]
    paths = _numbered(Path(path), len(sheets))
    for cells, target in zip(sheets, paths):
        rows = -(-len(cells) // cols)
        # No picture's black or white, so that the edges of each show.
        sheet = Image.new("RGB", (min(cols, len(cells)) * width, rows * height), (60, 0, 60))
        draw = ImageDraw.Draw(sheet)
        for i, (label, image) in enumerate(cells):
            x, y = i % cols * width, i // cols * height
            while draw.textlength(label, font_size=14) > width - gap:
                label = label[1:]
            draw.text((x + 1, y), label, fill=(255, 255, 0), font_size=14)
            sheet.paste(image, (x, y + title))
        target.parent.mkdir(parents=True, exist_ok=True)
        sheet.save(target)
    return paths


def _file_labels(files: list[Path]) -> list[tuple[str, Path]]:
    """Each file with its name, from where the files' paths part."""
    common = os.path.commonpath([f.absolute().parent for f in files])
    return [(str(f.absolute().relative_to(common).with_suffix("")), f) for f in files]


def _sheet_of_frames(client: Client, args: dict, path: Path | None) -> list[dict]:
    """The step `sheet` of `batch`: its result, as a tool's."""
    counts = [args.get("every"), args.get("count")]
    if len(args) != 2 or not all(type(n) is int and n > 0 for n in counts):
        raise ToolError("sheet takes every=FRAMES count=PICTURES [to=PATH]")
    every, count = counts
    pictures, end = [], ""
    try:
        while len(pictures) < count and not end:
            ran = json.loads(client.text("step_frame", count=every))
            if ran["outcome"]["stop"] != "frame":
                end = f", ended by {json.dumps(ran['outcome'])}"
            shot = client.call("screenshot")
            image = next(b for b in shot if b.get("type") == "image")
            pictures.append((str(ran["frame"]), Path(image["path"])))
        if path is None:
            path = _image_paths([{}], "sheet", client.image_dir)[0]
        sheets = write_sheets(pictures, path)
    finally:
        for _, file in pictures:
            file.unlink()
    frames = f"from frame {pictures[0][0]} to {pictures[-1][0]}"
    text = {"type": "text", "text": f"pictures: {len(pictures)}, {frames}{end}"}
    return [text] + [{"type": "image", "path": str(p)} for p in sheets]


def run_batch(steps: list[str], **instance) -> int:
    """Run `steps` on a `StdioClient(**instance)`, printing what each returns, and end with a
    line giving how many ran and the exit status (0, 1 for a step that failed, 2 for ok-emu)."""
    done, status, why, step = 0, 0, "", "the start of ok-emu"
    try:
        with StdioClient(**instance) as client:
            for step in steps:
                tool, *items = shlex.split(step)
                to = [Path(i.removeprefix("to=")) for i in items if i.startswith("to=")]
                items = [i for i in items if not i.startswith("to=")]
                if tool == "sheet":
                    content = _sheet_of_frames(client, parse_args(items), to[-1] if to else None)
                else:
                    schema = client.tool(tool).get("inputSchema")
                    content = client.call(tool, parse_args(items, schema))
                    if to:
                        _move_images(content, to[-1])
                print(f"> {step}")
                text = _joined_text(content).rstrip("\n")
                if text:
                    print(text)
                for block in content:
                    if block.get("type") == "image":
                        print(f"image: {block['path']}")
                done += 1
    except McpError as e:
        status, why = 2, f", stopped at `{step}`: {e}"
    except (ToolError, SystemExit, ValueError, OSError) as e:  # SystemExit: from parse_args
        status, why = 1, f", stopped at `{step}`: {e}"
    print(f"batch: {done} of {len(steps)} steps done{why}; exit status {status}")
    return status


def _positive(text: str) -> int:
    n = int(text)
    if n < 1:
        raise ValueError
    return n


def _rectangle(text: str) -> tuple[int, int, int, int]:
    x, y, w, h = map(int, text.split(","))
    return x, y, _positive(str(w)), _positive(str(h))


def main() -> int:
    # `ok_emu_mcp.py call ... | head` closes the pipe early; that is not an error.
    signal.signal(signal.SIGPIPE, signal.SIG_DFL)
    # The options go before or after the command, so they are given to both parsers, without
    # defaults: a default from the command's parser would override a value given before it.
    common = argparse.ArgumentParser(add_help=False)
    where = common.add_mutually_exclusive_group()
    where.add_argument(
        "--port",
        type=int,
        default=argparse.SUPPRESS,
        help=f"default {DEFAULT_PORT}, or {OWN_PORT} for start and stop",
    )
    where.add_argument(
        "--url", default=argparse.SUPPRESS, help="full endpoint, e.g. http://127.0.0.1:6502/mcp"
    )
    common.add_argument(
        "--timeout", type=float, default=argparse.SUPPRESS, help="seconds per call (default 600)"
    )
    common.add_argument(
        "--image-dir", type=Path, default=argparse.SUPPRESS, help=f"default {IMAGE_DIR}"
    )
    ap = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        parents=[common],
    )
    sub = ap.add_subparsers(dest="cmd", required=True)
    t = sub.add_parser(
        "tools", parents=[common], help="list tools; with names, print their schemas"
    )
    t.add_argument("names", nargs="*")
    c = sub.add_parser("call", parents=[common], help="call a tool")
    c.add_argument("tool")
    c.add_argument("args", nargs="*", metavar="key=value")
    s = sub.add_parser(
        "start",
        parents=[common],
        help="start a headless ok-emu of your own, replacing the one started before on its port",
    )
    s.add_argument("rom", nargs="?", help="ROM to load (else load one with load_rom)")
    sub.add_parser("stop", parents=[common], help="stop the ok-emu that start started")
    b = sub.add_parser(
        "batch", parents=[common], help="run tool calls on an ok-emu of their own, over stdio"
    )
    b.add_argument("rom", help="ROM to load")
    b.add_argument(
        "steps",
        nargs="+",
        metavar="STEP",
        help="'tool key=value ... [to=PATH]', or 'sheet every=FRAMES count=PICTURES [to=PATH]'",
    )
    for p in (s, b):
        p.add_argument("--play", metavar="MOVIE", help="input movie to play from its start state")
        p.add_argument("--engine", help="the core's --engine option")
        p.add_argument("--ok-emu", type=Path, default=OK_EMU, help="binary (default %(default)s)")
        p.add_argument(
            "--core", help="core whose tools to serve (default: the one that takes the ROM)"
        )
    h = sub.add_parser("sheet", help="put pictures side by side in one, under their names")
    h.add_argument("pictures", nargs="+", type=Path, metavar="PICTURE")
    h.add_argument("--to", type=Path, required=True, metavar="PATH", help="the sheet to write")
    h.add_argument("--cols", type=_positive, metavar="N", help="columns (default: as many as rows)")
    h.add_argument(
        "--crop", type=_rectangle, metavar="X,Y,W,H", help="the part to show of each picture"
    )
    h.add_argument("--scale", type=_positive, default=1, metavar="N", help="enlarge N times")
    opts = vars(ap.parse_args())

    if opts["cmd"] == "sheet":
        try:
            pictures = _file_labels(opts["pictures"])
            sheets = write_sheets(pictures, opts["to"], opts["cols"], opts["crop"], opts["scale"])
        except (ToolError, ValueError, OSError) as e:  # not a picture, or --to without .png
            print(f"sheet: {e}", file=sys.stderr)
            return 1
        print("\n".join(f"image: {p}" for p in sheets))
        return 0

    try:
        if opts["cmd"] == "batch":
            if "port" in opts or "url" in opts:
                ap.error("batch runs an ok-emu of its own over stdio: it takes no --port or --url")
            return run_batch(
                opts["steps"],
                rom=opts["rom"],
                play=opts["play"],
                engine=opts["engine"],
                ok_emu=opts["ok_emu"],
                core=opts["core"],
                timeout=opts.get("timeout", 600),
                image_dir=opts.get("image_dir", IMAGE_DIR),
            )
        if opts["cmd"] in ("start", "stop"):
            if "url" in opts:
                ap.error(f"{opts['cmd']} takes --port, not --url")
            port = opts.get("port", OWN_PORT)
            if opts["cmd"] == "stop":
                pid = stop_instance(port)
                if pid:
                    print(f"stopped ok-emu (pid {pid}) on port {port}")
                else:
                    others = ", ".join(map(str, sorted(own_instances())))
                    print(f"no ok-emu started by ok_emu_mcp.py runs on port {port}"
                          + (f"; some run on {others}" if others else ""))
                return 0
            pid, replaced = start_instance(
                port, opts["rom"], opts["play"], opts["engine"], opts["ok_emu"], core=opts["core"]
            )
            if replaced:
                print(f"stopped ok-emu (pid {replaced}), which ran on port {port}")
            print(f"started ok-emu (pid {pid}) on port {port}, log in {RUN_DIR / f'{port}.log'};"
                  f" pass --port {port}, and stop it with: ok_emu_mcp.py --port {port} stop")
            sav = save_file(port) if opts["rom"] else None
            if sav:
                print(f"the cartridge keeps RAM on a battery: this instance writes it to {sav}"
                      " about a second after the game changes it (not while a movie plays),"
                      " and the user's window reads and writes the same file when it runs"
                      " this ROM file")
            return 0
        with Client(
            url=opts.get("url"),
            port=opts.get("port"),
            timeout=opts.get("timeout", 600),
            image_dir=opts.get("image_dir", IMAGE_DIR),
        ) as client:
            if opts["cmd"] == "tools":
                tools = client.tools()
                if opts["names"]:
                    wanted = [x for x in tools if x["name"] in opts["names"]]
                    missing = set(opts["names"]) - {x["name"] for x in wanted}
                    if missing:
                        print(f"unknown tools: {', '.join(sorted(missing))}", file=sys.stderr)
                        return 1
                    print(json.dumps(wanted, indent=2))
                else:
                    print("\n".join(describe(x) for x in tools))
                return 0
            try:
                schema = client.tool(opts["tool"]).get("inputSchema")
                content = client.call(opts["tool"], parse_args(opts["args"], schema))
            except ToolError as e:
                print(e, file=sys.stderr)
                return 1
            text = _joined_text(content).rstrip("\n")
            if text:
                print(text)
            for block in content:
                if block.get("type") == "image":
                    print(f"image: {block['path']}")
            return 0
    except McpError as e:
        print(e, file=sys.stderr)
        return 2

if __name__ == "__main__":
    sys.exit(main())
