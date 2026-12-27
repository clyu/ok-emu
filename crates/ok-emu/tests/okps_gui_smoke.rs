//! Start the windowed frontend with an OK-PS program, SDL's offscreen video driver and dummy
//! audio, run a few frames and quit. Skipped when no Vulkan device or SDL video is available.

use std::process::Command;

#[test]
fn windowed_frontend_runs_a_playstation_program() {
    // A program that waits.
    let mut file = vec![0u8; 0x1000];
    for (at, word) in [(0x10, 0x8001_0000_u32), (0x18, 0x8001_0000), (0x1C, 0x800), (0x800, 0x1000_FFFF)] {
        file[at..][..4].copy_from_slice(&word.to_le_bytes());
    }
    file[..8].copy_from_slice(b"PS-X EXE");
    let path = std::env::temp_dir().join(format!("okps-gui-smoke-{}.exe", std::process::id()));
    std::fs::write(&path, file).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ok-emu"))
        .arg("run")
        .arg(&path)
        .args(["--exit-after-frames", "90"])
        .env("SDL_VIDEO_DRIVER", "offscreen")
        .env("SDL_AUDIO_DRIVER", "dummy")
        .env("RUST_LOG", "info")
        .output()
        .expect("spawn ok-emu");
    let _ = std::fs::remove_file(&path);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() && (stderr.contains("Vulkan") || stderr.contains("SDL_")) {
        eprintln!("skipping: environment lacks SDL/Vulkan support:\n{stderr}");
        return;
    }
    assert!(out.status.success(), "ok-emu failed:\n{stderr}");
    assert!(stderr.contains("swapchain created"), "no swapchain:\n{stderr}");
}
