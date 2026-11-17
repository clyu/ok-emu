//! Start the windowed frontend with an OK-SFC ROM, SDL's offscreen video driver and dummy
//! audio, run a few frames and quit. Skipped when no Vulkan device or SDL video is available.

use std::process::Command;

#[test]
fn windowed_frontend_runs_a_snes_rom() {
    // gilyon's cputest from the third-party test ROM set (see scripts/fetch-test-roms.sh).
    let rom = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cores/oksfc/tests/roms/external/gilyon/cputest-basic.sfc");
    if !std::path::Path::new(rom).exists() {
        eprintln!("skipping: {rom} not found (run scripts/fetch-test-roms.sh)");
        return;
    }
    let out = Command::new(env!("CARGO_BIN_EXE_ok-emu"))
        .args(["run", rom, "--exit-after-frames", "90"])
        .env("SDL_VIDEO_DRIVER", "offscreen")
        .env("SDL_AUDIO_DRIVER", "dummy")
        .env("RUST_LOG", "info")
        .output()
        .expect("spawn ok-emu");
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() && (stderr.contains("Vulkan") || stderr.contains("SDL_")) {
        eprintln!("skipping: environment lacks SDL/Vulkan support:\n{stderr}");
        return;
    }
    assert!(out.status.success(), "ok-emu failed:\n{stderr}");
    assert!(stderr.contains("swapchain created"), "no swapchain:\n{stderr}");
}
