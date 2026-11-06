#!/usr/bin/env python3
"""Command-line MCP client for okfc's Streamable HTTP server (standard library only).

It connects only for the duration of a call, so an emulator can be driven without
registering it as an MCP server in the MCP client (which would connect at startup).

Command line:
    okfc_mcp.py [--port N | --url URL] tools [NAME ...]
    okfc_mcp.py [--port N | --url URL] call TOOL [key=value ... | '{"key": ...}']

Argument values are parsed as JSON when possible and passed as strings otherwise, so
`length=16` is the number 16 while `address=C000` and `address='$10'` are the hex strings
the server expects. Image results are written as PNG files and their paths printed.

From Python:
    sys.path.insert(0, "scripts")
    from okfc_mcp import Client
    with Client(port=6503) as c:
        print(c.text("get_status"))
        print(c.save_images(c.call("screenshot", scale=2), "title"))

`Client.call` writes the images of a result to files under target/okfc-mcp/ and returns
their paths in place of the base64 data, so that a printed result stays short (one
screenshot is tens of KB of base64); `save_images`, a method and a function of the module,
renames them after a chosen stem.
"""

from __future__ import annotations

import argparse
import base64
import json
import shutil
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

DEFAULT_PORT = 6502
PROTOCOL_VERSION = "2025-06-18"
INVALID_PARAMS = -32602  # JSON-RPC error code
# Under target/ so it is ignored by git and not on a RAM-backed /tmp.
IMAGE_DIR = Path(__file__).resolve().parent.parent / "target" / "okfc-mcp"


class McpError(Exception):
    """Transport or protocol failure (server not running, bad response, ...)."""

    def __init__(self, message: str, code: int | None = None):
        super().__init__(message)
        self.code = code  # the JSON-RPC error code, if the server sent one


class ToolError(Exception):
    """The tool ran and reported an error (isError)."""


class Client:
    """One MCP session with an okfc HTTP server; closes the session on exit."""

    def __init__(
        self,
        url: str | int | None = None,
        port: int = DEFAULT_PORT,
        timeout: float = 600,
        image_dir: Path = IMAGE_DIR,
    ):
        if isinstance(url, int):  # Client(6503)
            url, port = None, url
        self.url = url or f"http://127.0.0.1:{port}/mcp"
        self.timeout = timeout
        self.image_dir = image_dir
        self.session_id: str | None = None
        self.protocol = PROTOCOL_VERSION
        self._next_id = 0
        init = self._request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "okfc_mcp.py", "version": "1"},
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
                return out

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
            names = sorted(t["name"] for t in self.tools()) if e.code == INVALID_PARAMS else []
            if names and tool not in names:
                raise ToolError(f"{tool}: no such tool; okfc has {', '.join(names)}") from None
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
                f"cannot reach an okfc MCP server at {self.url} ({reason}). Start one with "
                "`okfc run <rom> --mcp http` (window) or "
                "`okfc run --headless --mcp http:PORT` (headless)."
            ) from None
        if rid is None or not body.strip():
            return None
        messages = _sse_messages(body) if "text/event-stream" in ctype else [json.loads(body)]
        # Skip server-initiated notifications/requests; keep the response to this request.
        return next((m for m in messages if m.get("id") == rid), None)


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


def parse_args(items: list[str]) -> dict:
    """`key=value` pairs (value as JSON, else a string) or a single JSON object."""
    if len(items) == 1 and items[0].lstrip().startswith("{"):
        return json.loads(items[0])
    args = {}
    for item in items:
        key, sep, value = item.partition("=")
        if not sep:
            raise SystemExit(f"argument '{item}' is not key=value")
        try:
            args[key] = json.loads(value)
        except json.JSONDecodeError:
            args[key] = value
    return args


def _type_name(prop: dict, defs: dict) -> str:
    """Short type of a JSON schema property: `integer|string`, `[string]`, `cpu|ppu|...`."""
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


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Call tools on an okfc MCP HTTP server.",
        epilog="Values are JSON when they parse (16, true, [\"A\"]) and strings otherwise "
        "(C000, $10); the server reads JSON integers as decimal and strings as hex.",
    )
    where = ap.add_mutually_exclusive_group()
    where.add_argument("--port", type=int, default=DEFAULT_PORT, help="default %(default)s")
    where.add_argument("--url", help="full endpoint, e.g. http://127.0.0.1:6502/mcp")
    ap.add_argument("--timeout", type=float, default=600, help="seconds per call")
    ap.add_argument("--image-dir", type=Path, default=IMAGE_DIR, help="default %(default)s")
    sub = ap.add_subparsers(dest="cmd", required=True)
    t = sub.add_parser("tools", help="list tools; with names, print their full schemas")
    t.add_argument("names", nargs="*")
    c = sub.add_parser("call", help="call a tool")
    c.add_argument("tool")
    c.add_argument("args", nargs="*", metavar="key=value")
    opts = ap.parse_args()

    try:
        with Client(
            url=opts.url, port=opts.port, timeout=opts.timeout, image_dir=opts.image_dir
        ) as client:
            if opts.cmd == "tools":
                tools = client.tools()
                if opts.names:
                    wanted = [x for x in tools if x["name"] in opts.names]
                    missing = set(opts.names) - {x["name"] for x in wanted}
                    if missing:
                        print(f"unknown tools: {', '.join(sorted(missing))}", file=sys.stderr)
                        return 1
                    print(json.dumps(wanted, indent=2))
                else:
                    print("\n".join(describe(x) for x in tools))
                return 0
            try:
                content = client.call(opts.tool, **parse_args(opts.args))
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
