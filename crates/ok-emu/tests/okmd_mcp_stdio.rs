//! End-to-end MCP test with the okmd core: spawn `ok-emu run --headless --mcp stdio` on a
//! small ROM of its own and talk JSON-RPC to it.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A directory of the test's own (the ROM, the data directory), removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("okmd-{name}-{}", std::process::id()));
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

/// An image whose program turns the picture and the vertical interrupt on, clears the word at
/// $FF0020 and waits; the interrupt's handler counts frames there.
fn write_rom(dir: &Path) -> PathBuf {
    let mut rom = vec![0u8; 0x2_0000];
    let mut put = |at: usize, words: &[u16]| {
        for (i, word) in words.iter().enumerate() {
            rom[at + 2 * i..][..2].copy_from_slice(&word.to_be_bytes());
        }
    };
    put(0, &[0x00FF, 0xFF00, 0, 0x0200]);
    put(0x78, &[0, 0x0300]);
    put(
        0x200,
        &[
            0x33FC, 0x8174, 0x00C0, 0x0004, // move.w #$8174,$C00004
            0x4279, 0x00FF, 0x0020, // clr.w $FF0020
            0x46FC, 0x2000, // move #$2000,sr
            0x60FE, // bra.s *
        ],
    );
    put(
        0x300,
        &[
            0x5279, 0x00FF, 0x0020, // addq.w #1,$FF0020
            0x4A79, 0x00C0, 0x0004, // tst.w $C00004
            0x4E73, // rte
        ],
    );
    rom[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
    let path = dir.join("mcp-test.md");
    std::fs::write(&path, rom).unwrap();
    path
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    fn spawn(rom: &Path, data: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ok-emu"))
            .args(["run", "--headless", "--mcp", "stdio"])
            .arg(rom)
            .env("XDG_DATA_HOME", data)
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

    /// Call a tool; whether it failed, and its content blocks.
    fn call(&mut self, name: &str, args: Value) -> (bool, Vec<Value>) {
        let reply = self.request("tools/call", json!({ "name": name, "arguments": args }));
        let result = &reply["result"];
        assert!(result.is_object(), "{name}: {reply}");
        (result["isError"] == true, result["content"].as_array().cloned().unwrap_or_default())
    }

    /// Call a tool that must succeed; its first text block.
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

#[test]
fn stdio_session() {
    let dir = TempDir::new("mcp-stdio");
    let rom = write_rom(&dir.0);
    let mut c = Client::spawn(&rom, &dir.0.join("data"));
    let init = c.request(
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "okmd-test", "version": "1" } }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "ok-emu", "{init}");
    assert!(init["result"]["instructions"].as_str().unwrap().starts_with("OK-MD"));
    c.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let list = c.request("tools/list", json!({}));
    let names: Vec<&str> =
        list["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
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
        "get_vdp_state",
        "get_sprites",
        "get_z80_state",
        "get_sound_state",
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
        "render_tiles",
        "render_plane",
        "render_palette",
        "silence",
        "save_state",
        "load_state",
        "cheat_add",
        "cheat_list",
        "cheat_remove",
        "cheat_toggle",
        "get_counters",
        "jit_block_info",
        "jit_flush",
    ] {
        assert!(names.contains(&expected), "{expected} missing from {names:?}");
    }

    let status = c.json("get_status", json!({}));
    assert_eq!((status["paused"].as_bool(), status["frame"].as_u64()), (Some(true), Some(0)), "{status}");

    // A search finds the frame counter; filtering takes the values as the next snapshot.
    c.json("step_frame", json!({ "count": 2 }));
    c.json("memsearch_start", json!({ "type": "u16" }));
    for _ in 0..3 {
        c.json("step_frame", json!({}));
        c.json("memsearch_filter", json!({ "op": "increased_by", "value": 1 }));
    }
    let found = c.json("memsearch_results", json!({}));
    let results = found["results"].as_array().unwrap();
    assert!(results.len() == 1 && results[0]["addr"] == "$FF0020", "{found}");
    let count = results[0]["value"].as_u64().unwrap();

    // Counters: the difference of two calls is the work in between, a frame of 224 lines drawn.
    let before = c.json("get_counters", json!({}));
    c.json("step_frame", json!({}));
    let after = c.json("get_counters", json!({}));
    let delta = |name: &str| after["counts"][name].as_u64().unwrap() - before["counts"][name].as_u64().unwrap();
    assert!((127_900..=128_100).contains(&delta("cycles")), "{before}\n{after}");
    if after["counters_kept"] == true {
        assert_eq!(delta("lines"), 224, "{before}\n{after}");
    }

    // A write breakpoint stops after the handler's ADDQ.
    let id = c.json("breakpoint_add", json!({ "kind": "write", "address": "$FF0020" }))["id"].clone();
    let out = c.json("step_frame", json!({}));
    assert_eq!(out["outcome"]["stop"], "breakpoint", "{out}");
    assert_eq!(out["outcome"]["pc"], "$000306", "{out}");
    c.json("breakpoint_remove", json!({ "id": id }));
    let dis = c.text("disassemble", json!({ "count": 2 }));
    assert!(dis.starts_with(">000306  4A79 00C0 0004            tst.w ($C00004).l"), "{dis}");

    // Memory, a watch, a cheat, a state.
    let word = |text: String| text.split_whitespace().skip(1).collect::<String>();
    assert_eq!(word(c.text("read_memory", json!({ "address": "FF0020", "length": 2 }))), format!("{:04X}", count + 2));
    c.text("write_memory", json!({ "space": "ram", "address": "20", "data": "0110" }));
    c.json("watch_add", json!({ "address": "FF0020", "type": "u16", "label": "frames" }));
    let watches = c.json("watch_list", json!({}));
    assert!(watches[0]["label"] == "frames" && watches[0]["value"] == 0x110, "{watches}");
    // A value below $0100 is a byte: the high one of the word here.
    let cheat = c.json("cheat_add", json!({ "code": "FF00200040" }));
    assert_eq!((cheat["effect"].as_str(), cheat["addr"].as_str()), (Some("freeze"), Some("$FF0020")), "{cheat}");
    let state = dir.0.join("state.okst");
    c.json("save_state", json!({ "path": state }));
    c.json("step_frame", json!({ "count": 2 }));
    // The handler ran at the start of the second: the first was the rest of its last one.
    assert_eq!(word(c.text("read_memory", json!({ "space": "ram", "address": 32, "length": 2 }))), "4011");
    c.json("load_state", json!({ "path": state }));

    for tool in ["get_cpu_state", "get_vdp_state", "get_z80_state", "get_sound_state"] {
        assert!(c.json(tool, json!({})).is_object(), "{tool}");
    }
    assert!(c.json("get_sprites", json!({})).is_array());
    for (tool, arguments) in [
        ("screenshot", json!({})),
        ("render_tiles", json!({})),
        ("render_plane", json!({ "plane": "b" })),
        ("render_palette", json!({})),
    ] {
        let (err, content) = c.call(tool, arguments);
        assert!(!err && content.iter().any(|b| b["type"] == "image"), "{tool}: {content:?}");
    }
    let (err, _) = c.call("render_plane", json!({ "plane": "c" }));
    assert!(err, "plane C");

    let status = c.json("get_status", json!({}));
    if status["engine"] == "jit" {
        let block = c.text("jit_block_info", json!({ "address": "$000300" }));
        assert!(block.starts_with("block $000300: ") && block.contains("addq.w #1,($FF0020).l"), "{block}");
    }
    c.text("jit_flush", json!({}));

    let cpu = c.json("set_cpu_registers", json!({ "d3": "12345678", "sr": "2700" }));
    assert_eq!((cpu["d"][3].as_str(), cpu["sr"].as_str()), (Some("$12345678"), Some("$2700")), "{cpu}");
    c.finish();
}
