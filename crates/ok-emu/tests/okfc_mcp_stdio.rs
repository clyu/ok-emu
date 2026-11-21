//! End-to-end MCP tests with the okfc core: spawn `ok-emu run --headless --mcp ...` and talk
//! JSON-RPC to it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// nestest.nes from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const ROM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cores/okfc/tests/roms/external/visual/other/nestest.nes");

/// Is the test ROM available? Prints a note when it is not.
fn rom_available() -> bool {
    let ok = std::path::Path::new(ROM).exists();
    if !ok {
        eprintln!("skipping: {ROM} not found (run scripts/fetch-test-roms.sh)");
    }
    ok
}

/// A private data directory (cheats, states) removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("okfc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    fn spawn(data: &TempDir) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ok-emu"))
            .args(["run", "--headless", "--mcp", "stdio", ROM])
            .env("XDG_DATA_HOME", &data.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn ok-emu");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout, next_id: 0 }
    }

    fn send(&mut self, msg: &Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad reply {line:?}: {e}"));
        assert_eq!(reply["id"], id, "reply to the wrong request: {reply}");
        reply
    }

    /// Call a tool; returns (is_error, content blocks).
    fn call(&mut self, name: &str, args: Value) -> (bool, Vec<Value>) {
        let reply = self.request("tools/call", json!({ "name": name, "arguments": args }));
        let result = &reply["result"];
        assert!(result.is_object(), "{name}: {reply}");
        (result["isError"] == true, result["content"].as_array().cloned().unwrap_or_default())
    }

    /// Call a tool that must succeed and return its first text block.
    fn text(&mut self, name: &str, args: Value) -> String {
        let (err, content) = self.call(name, args.clone());
        let text = content.iter().find_map(|c| c["text"].as_str()).unwrap_or_default().to_string();
        assert!(!err, "{name} {args} failed: {text}");
        text
    }

    fn json(&mut self, name: &str, args: Value) -> Value {
        let text = self.text(name, args);
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{name} returned non-JSON {text:?}: {e}"))
    }

    /// Close stdin (the client disconnects) and wait for a clean exit.
    fn finish(mut self) {
        drop(self.stdin.take());
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "ok-emu exited with {status}");
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "ok-emu did not exit after stdin closed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn initialize(c: &mut Client) {
    let init = c.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "okfc-test", "version": "1" },
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "ok-emu", "{init}");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    c.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
}

#[test]
fn stdio_session() {
    if !rom_available() {
        return;
    }
    let data = TempDir::new("mcp-stdio");
    let mut c = Client::spawn(&data);
    initialize(&mut c);

    // tools/list advertises the whole tool set with input schemas.
    let list = c.request("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().expect("tool list");
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    for expected in [
        "load_rom",
        "reset",
        "pause",
        "resume",
        "step_instruction",
        "step_frame",
        "run_until",
        "get_status",
        "get_cpu_state",
        "set_cpu_registers",
        "get_ppu_state",
        "get_apu_state",
        "read_memory",
        "write_memory",
        "disassemble",
        "memsearch_start",
        "memsearch_filter",
        "memsearch_results",
        "watch_add",
        "watch_list",
        "watch_remove",
        "breakpoint_add",
        "breakpoint_list",
        "breakpoint_remove",
        "get_trace",
        "set_input",
        "screenshot",
        "render_nametables",
        "render_pattern_tables",
        "save_state",
        "load_state",
        "cheat_add",
        "cheat_list",
        "cheat_remove",
        "cheat_toggle",
        "get_counters",
        "jit_stats",
        "jit_block_info",
        "jit_flush",
    ] {
        assert!(names.contains(&expected), "missing tool {expected}: {names:?}");
    }
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));

    // Headless MCP starts paused at the reset vector.
    let status = c.json("get_status", json!({}));
    assert_eq!(status["paused"], true);
    assert_eq!(status["frame"], 0);
    assert_eq!(status["engine"], "jit");
    assert!(status["display"].is_null(), "no window, no display: {status}");

    // Single instruction step.
    let step = c.json("step_instruction", json!({}));
    assert_eq!(step["outcome"]["stop"], "stepped");
    assert_eq!(step["cpu"]["pc"], "$C005", "{step}");

    // Frames.
    let frames = c.json("step_frame", json!({ "count": 20 }));
    assert_eq!(frames["frames_run"], 20);
    assert_eq!(frames["frame"], 20);

    // Counters: the difference of two calls is the work in between.
    let before = c.json("get_counters", json!({}));
    c.json("step_frame", json!({}));
    let after = c.json("get_counters", json!({}));
    let delta = |name: &str| after["counts"][name].as_u64().unwrap() - before["counts"][name].as_u64().unwrap();
    // About a frame: step_frame stops between instructions, and an OAM DMA takes 513 cycles.
    assert!((29_780 - 600..=29_781 + 600).contains(&delta("cycles")), "{before}\n{after}");
    assert_eq!(after["frame"], 21);
    if after["counters_kept"] == true {
        assert!(delta("catch_ups") > 0, "{before}\n{after}");
    } else {
        assert!(after["counts"].get("catch_ups").is_none(), "{after}");
        assert!(after["note"].is_string(), "{after}");
    }

    // Memory: hex strings and decimal numbers both work as addresses.
    c.text("write_memory", json!({ "address": "$0300", "data": "DE AD BE EF" }));
    assert_eq!(c.text("read_memory", json!({ "address": 768, "length": 4 })).trim(), "0300: DE AD BE EF");
    let (err, content) = c.call("read_memory", json!({ "address": "0xFFFF", "length": 2 }));
    assert!(err, "out-of-range read must fail: {content:?}");

    // Disassembly marks the PC, and unofficial opcodes ($EF at $0303 above).
    let dis = c.text("disassemble", json!({ "count": 3 }));
    assert!(dis.starts_with('>'), "{dis}");
    let dis = c.text("disassemble", json!({ "address": "$0300", "count": 2 }));
    assert!(dis.contains(" DEC $BEAD,X") && dis.contains("*ISB "), "{dis}");

    // Screenshot: one PNG image block.
    let (err, content) = c.call("screenshot", json!({}));
    assert!(!err);
    let img = content.iter().find(|b| b["type"] == "image").expect("image block");
    assert_eq!(img["mimeType"], "image/png");
    assert!(img["data"].as_str().unwrap().starts_with("iVBORw0KGgo"), "PNG signature");

    // Cheats: a RAM freeze applies on the next frame and the list is saved per ROM.
    let cheat = c.json("cheat_add", json!({ "code": "0300:42", "description": "test" }));
    assert_eq!(cheat["effect"], "freeze");
    assert_eq!(cheat["addr"], "$0300");
    c.json("step_frame", json!({}));
    assert!(c.text("read_memory", json!({ "address": "0300", "length": 1 })).contains("42"));
    let gg = c.json("cheat_add", json!({ "code": "SXIOPO" }));
    assert_eq!(gg["effect"], "rom_patch");
    let saved_dir = data.0.join("ok-emu/okfc/cheats");
    let saved = std::fs::read_dir(&saved_dir).unwrap().next().unwrap().unwrap().path();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(saved).unwrap()).unwrap();
    assert_eq!(saved.as_array().unwrap().len(), 2);
    let list = c.json("cheat_toggle", json!({ "id": cheat["id"], "enabled": false }));
    assert_eq!(list[0]["enabled"], false);

    // Breakpoints: a write breakpoint on $0300 stops step_frame early.
    let bp = c.json("breakpoint_add", json!({ "kind": "write", "address": "$0300" }));
    c.text("write_memory", json!({ "address": "$C000", "data": "8D 00 03" })); // STA $0300
    c.json("set_cpu_registers", json!({ "pc": "C000" }));
    let hit = c.json("step_frame", json!({ "count": 2 }));
    assert_eq!(hit["outcome"]["stop"], "breakpoint", "{hit}");
    assert_eq!(hit["outcome"]["breakpoint"], bp["id"]);
    assert_eq!(hit["outcome"]["addr"], "$0300");
    assert!(hit["outcome"]["ppu"]["dot"].is_u64(), "no PPU position of the write: {hit}");
    c.json("breakpoint_remove", json!({ "id": bp["id"] }));

    // run_until a PC.
    c.json("set_cpu_registers", json!({ "pc": "C000" }));
    let until = c.json("run_until", json!({ "pc": "$C003" }));
    assert_eq!(until["outcome"]["stop"], "reached", "{until}");
    assert_eq!(until["cpu"]["pc"], "$C003");

    // Errors are reported as tool errors.
    let (err, content) = c.call("load_rom", json!({ "path": "/nonexistent.nes" }));
    assert!(err, "{content:?}");
    let (err, _) = c.call("run_until", json!({ "pc": 1, "frame": 2 }));
    assert!(err);

    c.finish();
}

/// The transcript of a session that calls every tool, compared with `golden/okfc_mcp.txt`:
/// the tool list with its schemas and every reply, whole. Images are given by a hash of their
/// data, and what changes from run to run (the data directory, JIT host addresses) is masked.
/// `OK_EMU_BLESS=1` writes the file anew.
#[test]
fn replies_match_the_golden_transcript() {
    if !rom_available() {
        return;
    }
    let data = TempDir::new("mcp-golden");
    let mut c = Client::spawn(&data);
    initialize(&mut c);
    let mut out = String::new();
    let list = c.request("tools/list", json!({}));
    out.push_str(&serde_json::to_string_pretty(&list["result"]).unwrap());
    out.push('\n');
    let state = data.0.join("golden.okst");
    let state = state.to_str().unwrap();
    let calls: &[(&str, Value)] = &[
        ("get_status", json!({})),
        ("step_instruction", json!({ "count": 3 })),
        ("get_cpu_state", json!({})),
        ("step_frame", json!({ "count": 10 })),
        ("get_ppu_state", json!({})),
        ("get_apu_state", json!({})),
        ("set_cpu_registers", json!({ "a": "12", "x": 34, "p": "$24" })),
        ("write_memory", json!({ "address": "$0300", "data": "DE AD BE EF" })),
        ("read_memory", json!({ "address": "$02F8", "length": 24 })),
        ("read_memory", json!({ "space": "ppu", "address": "$3F00", "length": 32 })),
        ("read_memory", json!({ "space": "prg_rom", "address": "0", "length": 16 })),
        ("read_memory", json!({ "address": "0xFFFF", "length": 2 })),
        ("disassemble", json!({ "count": 4 })),
        ("disassemble", json!({ "address": "$0300", "count": 2 })),
        ("memsearch_start", json!({})),
        ("memsearch_filter", json!({ "op": "eq", "value": 0xDE })),
        ("memsearch_results", json!({ "limit": 5 })),
        ("memsearch_start", json!({ "type": "u16", "start": "$0300", "end": "$0307" })),
        ("write_memory", json!({ "address": "$0300", "data": "00 01" })),
        ("memsearch_filter", json!({ "op": "changed" })),
        ("memsearch_results", json!({})),
        ("watch_add", json!({ "address": "$0300", "label": "w", "type": "u16" })),
        ("watch_add", json!({ "address": "$0302", "freeze": 7 })),
        ("watch_list", json!({})),
        ("step_frame", json!({})),
        ("watch_remove", json!({ "id": 1 })),
        ("watch_list", json!({})),
        ("breakpoint_add", json!({ "kind": "write", "address": "$0300", "end": "$0301" })),
        ("breakpoint_add", json!({ "kind": "exec", "address": "$C000", "condition": "a == 1 && x > 2" })),
        ("breakpoint_list", json!({})),
        ("write_memory", json!({ "address": "$C000", "data": "8D 00 03" })),
        ("set_cpu_registers", json!({ "pc": "C000" })),
        ("step_frame", json!({ "count": 2 })),
        ("breakpoint_remove", json!({ "id": 1 })),
        ("breakpoint_remove", json!({ "id": 2 })),
        ("breakpoint_list", json!({})),
        ("run_until", json!({ "pc": "$C003" })),
        // JAM in RAM, so that the stop below does not depend on the program's timing, followed by
        // an instruction for `jit_block_info` to show as a block in writable memory.
        ("write_memory", json!({ "address": "$0400", "data": "02 85 10" })),
        ("set_cpu_registers", json!({ "pc": "0400" })),
        ("run_until", json!({ "frame": 20 })),
        ("run_until", json!({ "pc": 1, "frame": 2 })),
        ("get_trace", json!({ "enable": 16 })),
        ("step_instruction", json!({ "count": 5 })),
        ("get_trace", json!({ "count": 5 })),
        ("set_input", json!({ "buttons": ["a", "start"], "frames": 2 })),
        ("set_input", json!({ "buttons": ["jump"] })),
        ("screenshot", json!({})),
        ("screenshot", json!({ "scale": 2 })),
        ("render_nametables", json!({})),
        ("render_pattern_tables", json!({ "palette": 1 })),
        ("save_state", json!({ "path": state })),
        ("step_frame", json!({ "count": 3 })),
        ("load_state", json!({ "path": state })),
        ("get_status", json!({})),
        ("cheat_add", json!({ "code": "0300:42", "description": "freeze" })),
        ("cheat_add", json!({ "code": "0301:00:05" })),
        ("cheat_add", json!({ "code": "SXIOPO" })),
        ("cheat_add", json!({ "code": "nonsense" })),
        ("cheat_toggle", json!({ "id": 3, "enabled": false })),
        ("cheat_list", json!({})),
        ("cheat_remove", json!({ "id": 4 })),
        ("cheat_list", json!({})),
        ("swipe_barcode", json!({ "code": "4006381333931" })),
        ("jit_stats", json!({})),
        ("jit_block_info", json!({})),
        ("jit_flush", json!({})),
        ("reset", json!({})),
        ("reset", json!({ "hard": true })),
        ("pause", json!({})),
        ("load_rom", json!({ "path": "/nonexistent.nes" })),
        ("load_rom", json!({ "path": ROM, "engine": "interp" })),
        ("get_status", json!({})),
    ];
    for (name, args) in calls {
        let (err, content) = c.call(name, args.clone());
        out.push_str(&format!("\n> {name} {args}\n"));
        if err {
            out.push_str("error\n");
        }
        for block in content {
            match block["type"].as_str() {
                Some("image") => {
                    let data = block["data"].as_str().unwrap_or_default();
                    let hash = data
                        .bytes()
                        .fold(0xCBF2_9CE4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01B3));
                    out.push_str(&format!("image {} {} bytes, hash {hash:016x}\n", block["mimeType"], data.len()));
                }
                _ => {
                    out.push_str(block["text"].as_str().unwrap_or_default());
                    out.push('\n');
                }
            }
        }
    }
    c.finish();

    let out = out.replace(data.0.to_str().unwrap(), "<data>").replace(ROM, "<rom>");
    // Where the JIT's code lies in the host's memory.
    let out = match out.find("host code at ") {
        Some(at) => {
            let end = out[at..].find("\n\n>").map_or(out.len(), |e| at + e);
            format!("{}host code ...{}", &out[..at], &out[end..])
        }
        None => out,
    };
    let golden = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/okfc_mcp.txt"));
    if std::env::var_os("OK_EMU_BLESS").is_some() {
        std::fs::create_dir_all(golden.parent().unwrap()).unwrap();
        std::fs::write(&golden, &out).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&golden).unwrap_or_default();
    if out != expected {
        let actual = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("okfc_mcp.txt");
        std::fs::write(&actual, &out).unwrap();
        panic!(
            "the replies differ from {}: see `diff {} {}`, and write the file anew with OK_EMU_BLESS=1 if \
             the change is meant",
            golden.display(),
            golden.display(),
            actual.display()
        );
    }
}

#[test]
fn ppu_state_is_as_of_the_cpu_cycle() {
    if !rom_available() {
        return;
    }
    let data = TempDir::new("mcp-ppu");
    let mut c = Client::spawn(&data);
    initialize(&mut c);
    // A loop that does not touch the PPU, which runs lazily and so would stay where it was.
    c.text("write_memory", json!({ "address": "$0400", "data": "4C 00 04" })); // JMP $0400
    c.json("set_cpu_registers", json!({ "pc": "0400" }));
    // Dots since power-on, and CPU cycles. Rendering is off, so every frame has 262 lines.
    let now = |c: &mut Client| {
        let ppu = c.json("get_ppu_state", json!({}));
        let cpu = c.json("get_cpu_state", json!({}));
        let n = |v: &Value| v.as_u64().unwrap_or_else(|| panic!("not a number: {ppu} {cpu}"));
        ((n(&ppu["frame"]) * 262 + n(&ppu["scanline"])) * 341 + n(&ppu["dot"]), n(&cpu["cycles"]))
    };
    let (dot, cycle) = now(&mut c);
    c.json("step_instruction", json!({ "count": 1000 }));
    let (dot2, cycle2) = now(&mut c);
    assert_eq!(dot2 - dot, 3 * (cycle2 - cycle), "get_ppu_state is not as of the CPU's cycle (3 dots each)");
    c.finish();
}

#[test]
fn http_session() {
    if !rom_available() {
        return;
    }
    let data = TempDir::new("mcp-http");
    // Find a free port (released again before the server binds it).
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ok-emu"))
        .args(["run", "--headless", "--mcp", &format!("http:{port}"), ROM])
        .env("XDG_DATA_HOME", &data.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let post = |host: &str, body: &str| -> String {
        let start = Instant::now();
        let mut stream = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => break s,
                Err(e) => {
                    assert!(start.elapsed() < Duration::from_secs(10), "server did not come up: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        let _ = stream.read_to_string(&mut out);
        out
    };
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } },
    })
    .to_string();
    let reply = post(&format!("127.0.0.1:{port}"), &init);
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(reply.contains(r#""name":"ok-emu""#), "{reply}");
    // DNS-rebinding protection: foreign Host headers are refused.
    let reply = post("evil.example", &init);
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");

    // Ctrl+C shuts the server down cleanly.
    // SAFETY: plain kill(2) on our own child process.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "ok-emu exited with {status}");
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no exit after SIGINT");
        std::thread::sleep(Duration::from_millis(20));
    }
}
