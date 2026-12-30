//! End-to-end MCP test with the oksfc core: spawn `ok-emu run --headless --mcp stdio` on a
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
        let dir = std::env::temp_dir().join(format!("oksfc-{name}-{}", std::process::id()));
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

/// A LoROM image whose program clears $0020 (WRAM $7E:0020), turns the picture on and
/// enables the NMI, whose handler counts frames there.
fn write_rom(dir: &Path) -> PathBuf {
    let mut rom = vec![0u8; 0x2_0000];
    rom[..14].copy_from_slice(&[
        0x64, 0x20, // STZ $20
        0xA9, 0x0F, // LDA #$0F
        0x8D, 0x00, 0x21, // STA $2100
        0xA9, 0x80, // LDA #$80
        0x8D, 0x00, 0x42, // STA $4200
        0x80, 0xFE, // BRA *
    ]);
    rom[0x1000..0x1007].copy_from_slice(&[
        0xEE, 0x20, 0x00, // $9000: INC $0020
        0xAD, 0x10, 0x42, // LDA $4210
        0x40, // RTI
    ]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC MCP TEST       ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3A..h + 0x3C].copy_from_slice(&[0x00, 0x90]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    let path = dir.join("mcp-test.sfc");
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
    /// In the directory `dir`, with the user's directories `data` and `config` there.
    fn spawn(rom: &Path, dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ok-emu"))
            .args(["run", "--headless", "--mcp", "stdio"])
            .arg(rom)
            .current_dir(dir)
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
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

    fn initialize(&mut self) -> Value {
        let init = self.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "oksfc-test", "version": "1" } }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        init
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
    let mut c = Client::spawn(&rom, &dir.0);
    let init = c.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "ok-emu", "{init}");
    assert!(init["result"]["instructions"].as_str().unwrap().starts_with("OK-SFC"));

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
        "get_ppu_state",
        "get_dma_state",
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
        "render_tiles",
        "render_bg_layer",
        "render_palette",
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
        assert!(names.contains(&expected), "{expected} missing from {names:?}");
    }

    let status = c.json("get_status", json!({}));
    assert_eq!((status["paused"].as_bool(), status["frame"].as_u64()), (Some(true), Some(0)), "{status}");

    // A search finds the frame counter (the NMI of a frame's end runs in the next frame);
    // filtering takes the values as the next snapshot.
    c.json("step_frame", json!({}));
    assert_eq!(c.json("memsearch_start", json!({}))["candidates"], 0x2_0000);
    for _ in 0..3 {
        c.json("step_frame", json!({}));
        c.json("memsearch_filter", json!({ "op": "increased_by", "value": 1 }));
    }
    let found = c.json("memsearch_results", json!({}));
    assert_eq!(found["results"], json!([{ "addr": "$7E0020", "value": 3, "previous": 3 }]), "{found}");

    // Counters: the difference of two calls is the work in between, a frame of lines 1-224
    // drawn with the picture on.
    let before = c.json("get_counters", json!({}));
    c.json("step_frame", json!({}));
    let after = c.json("get_counters", json!({}));
    let delta = |name: &str| after["counts"][name].as_u64().unwrap() - before["counts"][name].as_u64().unwrap();
    assert!((357_000..=357_400).contains(&delta("cycles")), "{before}\n{after}");
    if after["counters_kept"] == true {
        assert_eq!((delta("lines"), delta("blank_draws"), delta("mode0_draws")), (224, 0, 224), "{before}\n{after}");
    } else {
        assert!(after["counts"].get("lines").is_none(), "{after}");
        assert!(after["note"].is_string(), "{after}");
    }

    // A write breakpoint on the low mirror stops after the handler's INC.
    let id = c.json("breakpoint_add", json!({ "kind": "write", "address": "$000020" }))["id"].clone();
    let out = c.json("step_frame", json!({}));
    assert_eq!(out["outcome"]["stop"], "breakpoint", "{out}");
    assert_eq!((out["outcome"]["pc"].as_str(), out["outcome"]["value"].as_str()), (Some("$009003"), Some("$05")));
    assert_eq!(out["outcome"]["processor"], "cpu", "{out}");
    c.json("breakpoint_remove", json!({ "id": id }));
    let dis = c.text("disassemble", json!({ "count": 2 }));
    assert!(dis.starts_with(">00:9003  AD 10 42    LDA $4210"), "{dis}");
    let (err, msg) = c.call("get_trace", json!({ "enable": 10, "processors": "sa1" }));
    assert!(err && msg[0]["text"].as_str().is_some_and(|t| t.contains("no SA-1")), "{msg:?}");
    let (err, msg) = c.call("breakpoint_add", json!({ "kind": "exec", "address": "C000", "processor": "sa1" }));
    assert!(err && msg[0]["text"].as_str().is_some_and(|t| t.contains("no SA-1")), "{msg:?}");
    let (err, msg) = c.call("step_instruction", json!({ "processor": "sa1" }));
    assert!(err && msg[0]["text"].as_str().is_some_and(|t| t.contains("no SA-1")), "{msg:?}");
    let (err, msg) = c.call("set_cpu_registers", json!({ "processor": "sa1", "a": "12" }));
    assert!(err && msg[0]["text"].as_str().is_some_and(|t| t.contains("no SA-1")), "{msg:?}");
    let (err, msg) = c.call("run_until", json!({ "pc": "C000", "processor": "sa1" }));
    assert!(err && msg[0]["text"].as_str().is_some_and(|t| t.contains("no SA-1")), "{msg:?}");
    let (err, msg) = c.call("run_until", json!({ "frame": 100, "processor": "sa1" }));
    assert!(err && msg[0]["text"].as_str().is_some_and(|t| t.contains("processor goes with pc")), "{msg:?}");

    // Memory, a cheat, a state.
    c.text("write_memory", json!({ "space": "wram", "address": "20", "data": "10" }));
    assert!(c.text("read_memory", json!({ "address": "7E0020", "length": 1 })).contains("10"));
    let cheat = c.json("cheat_add", json!({ "code": "7E002040" }));
    assert_eq!((cheat["effect"].as_str(), cheat["addr"].as_str()), (Some("freeze"), Some("$7E0020")));
    let state = dir.0.join("state.okst");
    c.json("save_state", json!({ "path": state }));
    c.json("step_frame", json!({ "count": 2 }));
    let value = c.text("read_memory", json!({ "space": "wram", "address": 32, "length": 1 }));
    assert!(value.contains("41"), "{value}");
    c.json("load_state", json!({ "path": state }));

    for tool in ["get_cpu_state", "get_ppu_state", "get_dma_state", "get_apu_state"] {
        assert!(c.json(tool, json!({})).is_object(), "{tool}");
    }
    assert_eq!(c.json("get_ppu_state", json!({}))["brightness"], 15);
    let (err, shot) = c.call("screenshot", json!({}));
    assert!(!err && shot.iter().any(|b| b["type"] == "image"), "{shot:?}");
    let (err, tiles) = c.call("render_tiles", json!({ "bpp": 2, "count": 32 }));
    assert!(!err && tiles.iter().any(|b| b["type"] == "image"), "{tiles:?}");
    let (err, _) = c.call("render_tiles", json!({ "bpp": 3 }));
    assert!(err, "3 bits per dot");
    let (err, layer) = c.call("render_bg_layer", json!({ "bg": 1 }));
    assert!(!err && layer.iter().any(|b| b["type"] == "image"), "{layer:?}");
    let (err, _) = c.call("render_bg_layer", json!({ "bg": 5 }));
    assert!(err, "BG5");

    // The program runs in emulation mode, which the JIT leaves to the interpreter.
    let stats = c.json("jit_stats", json!({}));
    if stats["engine"] == "jit" {
        assert_eq!(stats["blocks_compiled"], 0, "{stats}");
        let block = c.text("jit_block_info", json!({ "address": "$008000" }));
        assert!(
            block.starts_with("block $008000 (8-bit A, 8-bit X and Y): 6 instructions, not compiled yet"),
            "{block}"
        );
        assert!(block.contains("00:800C  80 FE        BRA $800C"), "{block}");
    }
    c.text("jit_flush", json!({}));

    // Registers as the processor can hold them: emulation mode keeps M and X set, which
    // leaves X and Y 8 bits wide, and the stack in page 1.
    let cpu = c.json("set_cpu_registers", json!({ "x": "1234", "s": "1FF0", "p": "00" }));
    let regs = [&cpu["x"], &cpu["s"], &cpu["p"]].map(|v| v.as_str().unwrap_or_default().to_owned());
    assert_eq!(regs, ["$0034", "$01F0", "$30"], "{cpu}");
    c.finish();
}

/// The firmware of a cartridge's DSP-1B is found in the directories that do not depend on the
/// game: without it the console does not power on.
#[test]
fn firmware_is_found_in_the_users_directories() {
    for place in ["bios", "config/ok-emu/bios"] {
        let dir = TempDir::new("mcp-firmware-search");
        let games = dir.0.join("games");
        std::fs::create_dir(&games).unwrap();
        let rom = write_rom(&games);
        let mut image = std::fs::read(&rom).unwrap();
        image[0x7FD6] = 0x03;
        std::fs::write(&rom, image).unwrap();
        let place = dir.0.join(place);
        std::fs::create_dir_all(&place).unwrap();
        std::fs::write(place.join("dsp1b.bin"), [0; 0x2000]).unwrap();
        let mut c = Client::spawn(&rom, &dir.0);
        c.initialize();
        let status = c.json("get_status", json!({}));
        assert_eq!(status["rom"], rom.to_str().unwrap(), "{}: {status}", place.display());
        c.finish();
    }
}
