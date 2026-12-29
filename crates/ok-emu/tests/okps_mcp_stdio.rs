//! End-to-end MCP test with the okps core: spawn `ok-emu run --headless --mcp stdio` on a
//! small program of its own and talk JSON-RPC to it.

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A directory of the test's own (the ROM, the data directory), removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("okps-{name}-{}", std::process::id()));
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

/// A program that counts the vertical blankings in the word at $80020000.
fn write_program(dir: &Path) -> PathBuf {
    let code: [u32; 14] = [
        0x3C10_1F80, // lui s0, 0x1F80
        0x3C11_8002, // lui s1, 0x8002
        0x8E08_1070, // lw t0, 0x1070(s0)       the interrupts' status
        0x0000_0000, // nop
        0x3108_0001, // andi t0, t0, 1
        0x1100_FFFC, // beq t0, zero, 0x80010008
        0x0000_0000, // nop
        0x2409_FFFE, // li t1, -2
        0xAE09_1070, // sw t1, 0x1070(s0)
        0x8E2A_0000, // lw t2, 0x0(s1)
        0x0000_0000, // nop
        0x254A_0001, // addiu t2, t2, 1
        0x0800_4002, // j 0x80010008
        0xAE2A_0000, // sw t2, 0x0(s1)
    ];
    let mut file = vec![0; 0x1000];
    let mut put = |at: usize, words: &[u32]| {
        for (i, word) in words.iter().enumerate() {
            file[at + 4 * i..][..4].copy_from_slice(&word.to_le_bytes());
        }
    };
    put(0x10, &[0x8001_0000, 0, 0x8001_0000, 0x800]);
    put(0x30, &[0x801F_FF00]);
    put(0x800, &code);
    file[..8].copy_from_slice(b"PS-X EXE");
    file[0x4C..][..26].copy_from_slice(b"Licensed for North America");
    let path = dir.join("mcp-test.exe");
    std::fs::write(&path, file).unwrap();
    path
}

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    fn spawn(rom: &Path, dir: &Path) -> Self {
        Self::spawn_with(&[rom.as_os_str()], dir)
    }

    /// In the directory `dir`, with the user's directories `data` and `config` there.
    fn spawn_with(args: &[&OsStr], dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ok-emu"))
            .args(["--core", "okps", "run", "--headless", "--mcp", "stdio"])
            .args(args)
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

    /// Start the session; what the server says of itself.
    fn initialize(&mut self) -> Value {
        let client = json!({ "name": "okps-test", "version": "1" });
        let init = self.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client }),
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
    let rom = write_program(&dir.0);
    let mut c = Client::spawn(&rom, &dir.0);
    let init = c.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "ok-emu", "{init}");
    assert!(init["result"]["instructions"].as_str().unwrap().starts_with("OK-PS"));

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
        "get_gte_state",
        "get_gpu_state",
        "get_spu_state",
        "get_io_state",
        "get_drive_state",
        "drive",
        "list_files",
        "get_output",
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
        "render_vram",
        "mute_voices",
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
    assert_eq!(
        (status["region"].as_str(), status["bios"].as_str()),
        (Some("america"), Some("replacement")),
        "{status}"
    );

    // A search finds the counter; filtering takes the values as the next snapshot.
    c.json("step_frame", json!({ "count": 2 }));
    c.json("memsearch_start", json!({ "type": "u16" }));
    for _ in 0..3 {
        c.json("step_frame", json!({}));
        c.json("memsearch_filter", json!({ "op": "increased_by", "value": 1 }));
    }
    let found = c.json("memsearch_results", json!({}));
    let results = found["results"].as_array().unwrap();
    assert!(results.len() == 1 && results[0]["addr"] == "$80020000", "{found}");
    let count = results[0]["value"].as_u64().unwrap();

    // Counters: the difference of two calls is the work in between.
    let before = c.json("get_counters", json!({}));
    c.json("step_frame", json!({}));
    let after = c.json("get_counters", json!({}));
    let delta = |name: &str| after["counts"][name].as_u64().unwrap() - before["counts"][name].as_u64().unwrap();
    // 263 lines of 3413 clocks, 11 of which are 7 cycles.
    assert!((566_000..=566_400).contains(&delta("cycles")), "{before}\n{after}");

    // A write breakpoint stops after the jump with the store in its delay slot.
    let id = c.json("breakpoint_add", json!({ "kind": "write", "address": "$80020000" }))["id"].clone();
    let out = c.json("step_frame", json!({}));
    assert_eq!(out["outcome"]["stop"], "breakpoint", "{out}");
    assert_eq!(out["outcome"]["pc"], "$80010008", "{out}");
    c.json("breakpoint_remove", json!({ "id": id }));
    let dis = c.text("disassemble", json!({ "count": 2 }));
    assert!(dis.starts_with(">80010008  8E081070  lw      t0, 0x1070(s0)"), "{dis}");

    // Memory, a watch, a cheat, a state.
    let bytes = |text: String| text.split_whitespace().skip(1).collect::<String>();
    let counter = json!({ "address": "80020000", "length": 2 });
    assert_eq!(bytes(c.text("read_memory", counter.clone())), format!("{:02X}00", count + 2));
    c.text("write_memory", json!({ "space": "ram", "address": "20000", "data": "1001" }));
    c.json("watch_add", json!({ "address": "80020000", "type": "u16", "label": "frames" }));
    let watches = c.json("watch_list", json!({}));
    assert!(watches[0]["label"] == "frames" && watches[0]["value"] == 0x110, "{watches}");
    let state = dir.0.join("state.okst");
    c.json("save_state", json!({ "path": state }));
    let cheat = c.json("cheat_add", json!({ "code": "80020000 4000" }));
    assert_eq!(cheat["steps"], json!(["halfword at $80020000 = $4000"]), "{cheat}");
    c.json("step_frame", json!({ "count": 2 }));
    // The rest of the frame, which stopped at the store, and a frame after which it counted.
    assert_eq!(bytes(c.text("read_memory", counter.clone())), "0140");
    c.json("load_state", json!({ "path": state }));
    assert_eq!(bytes(c.text("read_memory", counter)), "1001");

    for tool in ["get_cpu_state", "get_gte_state", "get_gpu_state", "get_spu_state", "get_io_state", "get_drive_state"]
    {
        assert!(c.json(tool, json!({})).is_object(), "{tool}");
    }
    for (tool, arguments) in [("screenshot", json!({})), ("render_vram", json!({ "width": 256, "bits": "4" }))] {
        let (err, content) = c.call(tool, arguments);
        assert!(!err && content.iter().any(|b| b["type"] == "image"), "{tool}: {content:?}");
    }
    let (err, content) = c.call("drive", json!({ "action": "open" }));
    assert!(err, "a program has no disc: {content:?}");

    let status = c.json("get_status", json!({}));
    if status["engine"] == "jit" {
        let block = c.text("jit_block_info", json!({ "address": "$80010008" }));
        assert!(block.starts_with("block $80010008: ") && block.contains("beq     t0, zero, 0x80010008"), "{block}");
    }
    c.text("jit_flush", json!({}));

    let cpu = c.json("set_cpu_registers", json!({ "registers": { "s7": "12345678" } }));
    assert_eq!(cpu["registers"]["s7"], "$12345678", "{cpu}");
    c.finish();
}

/// A BIOS of an American console that waits.
fn write_bios(path: &Path) {
    let mut rom = vec![0; 1 << 19];
    rom[..4].copy_from_slice(&0x1000_FFFF_u32.to_le_bytes());
    rom[0x108..][..4].copy_from_slice(b"Sony");
    let version = b"System ROM Version 4.1 12/16/97 A";
    rom[0x7FF32..][..version.len()].copy_from_slice(version);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, rom).unwrap();
}

/// A dump of the BIOS is found in the directories that do not depend on the game.
#[test]
fn a_bios_is_found_in_the_users_directories() {
    for place in ["bios", "config/ok-emu/bios"] {
        let dir = TempDir::new("mcp-bios-search");
        let games = dir.0.join("games");
        std::fs::create_dir(&games).unwrap();
        let rom = write_program(&games);
        write_bios(&dir.0.join(place).join("dump.bin"));
        let mut c = Client::spawn(&rom, &dir.0);
        c.initialize();
        let status = c.json("get_status", json!({}));
        assert_eq!(status["bios"], "dump", "{place}: {status}");
        c.finish();
    }
}

/// `--bios` without a game runs the BIOS.
#[test]
fn a_bios_takes_the_place_of_a_game() {
    let dir = TempDir::new("mcp-bios");
    let path = dir.0.join("bios.bin");
    write_bios(&path);
    let mut c = Client::spawn_with(&[OsStr::new("--bios"), path.as_os_str()], &dir.0);
    c.initialize();
    c.json("step_frame", json!({ "count": 2 }));
    let status = c.json("get_status", json!({}));
    assert_eq!(status["rom"], path.to_str().unwrap(), "{status}");
    assert_eq!((&status["bios"], &status["disc"]), (&json!("dump"), &Value::Null), "{status}");
    c.finish();
}
