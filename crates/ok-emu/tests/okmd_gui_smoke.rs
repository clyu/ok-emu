//! Start the windowed frontend with an OK-MD ROM, SDL's offscreen video driver and dummy
//! audio, run a few frames and quit. Skipped when no Vulkan device or SDL video is available.

use std::process::Command;

#[test]
fn windowed_frontend_runs_a_mega_drive_rom() {
    // An image of nothing but a header and a program that waits.
    let mut rom = vec![0u8; 0x2_0000];
    rom[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x02, 0x00]);
    rom[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
    rom[0x200..0x202].copy_from_slice(&[0x60, 0xFE]); // bra.s *
    let path = std::env::temp_dir().join(format!("okmd-gui-smoke-{}.md", std::process::id()));
    std::fs::write(&path, rom).unwrap();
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
