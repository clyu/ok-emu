//! Thin safe wrapper over the parts of SDL3 the frontend uses: initialization, one window,
//! events, gamepads, an audio output stream and Vulkan surface creation.
//!
//! All functions except the audio stream methods must be called on the main thread.

use std::ffi::{CStr, CString, c_char};

use okfc_gfx::ash::{self, vk};
use sdl3_sys::audio::*;
use sdl3_sys::clipboard::SDL_GetClipboardText;
use sdl3_sys::error::SDL_GetError;
use sdl3_sys::events::{SDL_Event, SDL_PollEvent};
use sdl3_sys::gamepad::{
    SDL_AddGamepadMapping, SDL_CloseGamepad, SDL_Gamepad, SDL_GetGamepadMappingForGUID, SDL_GetGamepadMappingForID,
    SDL_GetGamepadName, SDL_OpenGamepad,
};
use sdl3_sys::guid::SDL_GUID;
use sdl3_sys::hints::{SDL_GetHint, SDL_SetHint};
use sdl3_sys::init::*;
use sdl3_sys::joystick::{SDL_GetJoystickGUIDForID, SDL_GetJoystickNameForID, SDL_JoystickID};
use sdl3_sys::platform::SDL_GetPlatform;
use sdl3_sys::stdinc::SDL_free;
use sdl3_sys::video::*;
use sdl3_sys::vulkan::{SDL_Vulkan_CreateSurface, SDL_Vulkan_GetInstanceExtensions};

/// Copy a C string returned by SDL, or use `fallback` for NULL.
fn c_string_or(p: *const c_char, fallback: &str) -> String {
    if p.is_null() {
        fallback.into()
    } else {
        // SAFETY: SDL returns valid NUL-terminated strings that live at least until the next
        // call into the same API; we copy immediately.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// The last SDL error message.
pub fn error() -> String {
    // SAFETY: SDL_GetError always returns a valid (possibly empty) C string.
    unsafe { CStr::from_ptr(SDL_GetError()) }.to_string_lossy().into_owned()
}

/// Initialized SDL subsystems; `SDL_Quit` on drop.
#[derive(Debug)]
pub struct Sdl {
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Sdl {
    /// Initialize video, audio, gamepad and events.
    ///
    /// Wayland is preferred; `SDL_VIDEO_DRIVER` in the environment still wins.
    pub fn init() -> anyhow::Result<Self> {
        // SAFETY: hints are plain C strings; SDL_Init is called once on the main thread.
        unsafe {
            if std::env::var_os("SDL_VIDEO_DRIVER").is_none() {
                SDL_SetHint(sdl3_sys::hints::SDL_HINT_VIDEO_DRIVER, c"wayland,x11".as_ptr());
            }
            SDL_SetHint(sdl3_sys::hints::SDL_HINT_APP_ID, c"okfc".as_ptr());
            if !SDL_Init(SDL_INIT_VIDEO | SDL_INIT_GAMEPAD | SDL_INIT_EVENTS) {
                anyhow::bail!("SDL_Init (video) failed: {}", error());
            }
            // Audio is optional: run silently if no device can be opened.
            if !SDL_InitSubSystem(SDL_INIT_AUDIO) {
                tracing::warn!("SDL audio unavailable: {}", error());
            }
        }
        Ok(Self { _not_send: std::marker::PhantomData })
    }

    /// Name of the active video driver (e.g. "wayland").
    pub fn video_driver(&self) -> String {
        // SAFETY: returns a static string or NULL.
        let p = unsafe { SDL_GetCurrentVideoDriver() };
        c_string_or(p, "none")
    }

    /// Next pending event, if any.
    pub fn poll_event(&self) -> Option<SDL_Event> {
        let mut ev = std::mem::MaybeUninit::<SDL_Event>::uninit();
        // SAFETY: SDL_PollEvent fully initializes the event when it returns true.
        unsafe { SDL_PollEvent(ev.as_mut_ptr()).then(|| ev.assume_init()) }
    }
}

impl Drop for Sdl {
    fn drop(&mut self) {
        // SAFETY: all SDL objects owned by the frontend are dropped before `Sdl`.
        unsafe { SDL_Quit() };
    }
}

/// A Vulkan-capable window.
#[derive(Debug)]
pub struct Window {
    raw: *mut SDL_Window,
}

impl Window {
    pub fn new(_sdl: &Sdl, title: &str, width: u32, height: u32) -> anyhow::Result<Self> {
        let title = CString::new(title)?;
        let flags = SDL_WINDOW_VULKAN | SDL_WINDOW_RESIZABLE | SDL_WINDOW_HIGH_PIXEL_DENSITY;
        // SAFETY: valid title string; SDL is initialized.
        let raw = unsafe { SDL_CreateWindow(title.as_ptr(), width as i32, height as i32, flags) };
        if raw.is_null() {
            anyhow::bail!("SDL_CreateWindow failed: {}", error());
        }
        Ok(Self { raw })
    }

    /// Drawable size in pixels.
    pub fn size_in_pixels(&self) -> (u32, u32) {
        let (mut w, mut h) = (0, 0);
        // SAFETY: valid window and out pointers.
        unsafe { SDL_GetWindowSizeInPixels(self.raw, &mut w, &mut h) };
        (w.max(0) as u32, h.max(0) as u32)
    }

    pub fn set_title(&self, title: &str) {
        if let Ok(t) = CString::new(title) {
            // SAFETY: valid window and string.
            unsafe { SDL_SetWindowTitle(self.raw, t.as_ptr()) };
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        // SAFETY: valid window.
        unsafe { SDL_GetWindowFlags(self.raw) & SDL_WINDOW_FULLSCREEN != 0 }
    }

    pub fn set_fullscreen(&self, on: bool) {
        // SAFETY: valid window.
        unsafe { SDL_SetWindowFullscreen(self.raw, on) };
    }

    /// Instance extensions SDL needs to create a surface for this window system.
    pub fn vulkan_instance_extensions(&self) -> anyhow::Result<Vec<*const c_char>> {
        let mut count = 0u32;
        // SAFETY: SDL returns an array of `count` static C strings, or NULL on error.
        let names = unsafe { SDL_Vulkan_GetInstanceExtensions(&mut count) };
        if names.is_null() {
            anyhow::bail!("SDL_Vulkan_GetInstanceExtensions failed: {}", error());
        }
        // SAFETY: as above.
        Ok(unsafe { std::slice::from_raw_parts(names, count as usize) }.to_vec())
    }

    /// Create a surface for this window on `instance`.
    pub fn create_vulkan_surface(&self, instance: &ash::Instance) -> Result<vk::SurfaceKHR, String> {
        let mut surface = vk::SurfaceKHR::null();
        // SAFETY: valid window (created with SDL_WINDOW_VULKAN) and instance.
        let ok = unsafe { SDL_Vulkan_CreateSurface(self.raw, instance.handle(), std::ptr::null(), &mut surface) };
        if ok { Ok(surface) } else { Err(error()) }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: the window is owned by self.
        unsafe { SDL_DestroyWindow(self.raw) };
    }
}

/// Value of an SDL hint; unset hints fall back to the environment variable of the same name.
pub fn hint(name: &CStr) -> Option<String> {
    // SAFETY: valid C string; the result is copied before the hint can change.
    let p = unsafe { SDL_GetHint(name.as_ptr()) };
    Some(c_string_or(p, "")).filter(|s| !s.is_empty())
}

/// Platform name as used by `platform:` fields of gamepad mappings (e.g. "Linux").
pub fn platform() -> String {
    // SAFETY: returns a static string.
    c_string_or(unsafe { SDL_GetPlatform() }, "")
}

/// Name of a connected joystick (gamepad or not).
pub fn joystick_name(id: SDL_JoystickID) -> String {
    // SAFETY: SDL validates the id; the name may be NULL.
    c_string_or(unsafe { SDL_GetJoystickNameForID(id) }, "joystick")
}

/// GUID of a connected joystick (all zero for an invalid id).
pub fn joystick_guid(id: SDL_JoystickID) -> [u8; 16] {
    // SAFETY: SDL validates the id.
    unsafe { SDL_GetJoystickGUIDForID(id) }.data
}

/// Copy and free a string SDL allocated for us.
fn take_sdl_string(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = c_string_or(p, "");
    // SAFETY: allocated by SDL and no longer used.
    unsafe { SDL_free(p.cast()) };
    Some(s)
}

/// The text on the clipboard, if any.
pub fn clipboard_text() -> Option<String> {
    // SAFETY: the result is a string we must free (empty when there is no text), or NULL.
    take_sdl_string(unsafe { SDL_GetClipboardText() }).filter(|s| !s.is_empty())
}

/// The mapping SDL uses for a joystick, as `GUID,name,mapping`.
pub fn gamepad_mapping(id: SDL_JoystickID) -> Option<String> {
    // SAFETY: SDL validates the id; the result is NULL or a string we must free.
    take_sdl_string(unsafe { SDL_GetGamepadMappingForID(id) })
}

/// The mapping SDL has for joysticks with this GUID, as `GUID,name,mapping`.
pub fn gamepad_mapping_for_guid(guid: [u8; 16]) -> Option<String> {
    // SAFETY: plain value argument; the result is NULL or a string we must free.
    take_sdl_string(unsafe { SDL_GetGamepadMappingForGUID(SDL_GUID { data: guid }) })
}

/// Add one gamepad mapping (`GUID,name,mapping`). SDL sends `SDL_EVENT_GAMEPAD_ADDED` for
/// connected joysticks that become gamepads through it.
pub fn add_gamepad_mapping(mapping: &str) -> Result<(), String> {
    let c = CString::new(mapping).map_err(|_| "mapping contains a NUL byte".to_owned())?;
    // SAFETY: valid C string.
    if unsafe { SDL_AddGamepadMapping(c.as_ptr()) } < 0 { Err(error()) } else { Ok(()) }
}

/// An open gamepad.
#[derive(Debug)]
pub struct Gamepad {
    raw: *mut SDL_Gamepad,
    pub id: SDL_JoystickID,
}

impl Gamepad {
    pub fn open(id: SDL_JoystickID) -> Option<Self> {
        // SAFETY: SDL validates the id.
        let raw = unsafe { SDL_OpenGamepad(id) };
        (!raw.is_null()).then_some(Self { raw, id })
    }

    pub fn name(&self) -> String {
        // SAFETY: valid gamepad; the name may be NULL.
        let p = unsafe { SDL_GetGamepadName(self.raw) };
        c_string_or(p, "gamepad")
    }
}

impl Drop for Gamepad {
    fn drop(&mut self) {
        // SAFETY: the gamepad is owned by self.
        unsafe { SDL_CloseGamepad(self.raw) };
    }
}

/// A mono f32 playback stream on the default device. SDL audio streams are internally
/// locked, so this handle can be used from the emulation thread.
#[derive(Debug)]
pub struct AudioOut {
    stream: *mut SDL_AudioStream,
    sample_rate: u32,
}

// SAFETY: SDL_AudioStream functions are thread-safe (each stream has its own lock).
unsafe impl Send for AudioOut {}
// SAFETY: as above.
unsafe impl Sync for AudioOut {}

impl AudioOut {
    pub fn open(_sdl: &Sdl, sample_rate: u32) -> anyhow::Result<Self> {
        let spec = SDL_AudioSpec { format: SDL_AUDIO_F32, channels: 1, freq: sample_rate as i32 };
        // SAFETY: valid spec; no callback (push mode).
        let stream =
            unsafe { SDL_OpenAudioDeviceStream(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK, &spec, None, std::ptr::null_mut()) };
        if stream.is_null() {
            anyhow::bail!("SDL_OpenAudioDeviceStream failed: {}", error());
        }
        // SAFETY: valid stream.
        unsafe { SDL_ResumeAudioStreamDevice(stream) };
        Ok(Self { stream, sample_rate })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Queue samples for playback.
    pub fn push(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        // SAFETY: valid stream; the slice is valid for the given byte length.
        unsafe { SDL_PutAudioStreamData(self.stream, samples.as_ptr().cast(), std::mem::size_of_val(samples) as i32) };
    }

    /// Samples queued but not yet played.
    pub fn queued(&self) -> usize {
        // SAFETY: valid stream.
        let bytes = unsafe { SDL_GetAudioStreamQueued(self.stream) };
        bytes.max(0) as usize / 4
    }

    /// Playback speed relative to the nominal rate (dynamic rate control).
    pub fn set_ratio(&self, ratio: f32) {
        // SAFETY: valid stream.
        unsafe { SDL_SetAudioStreamFrequencyRatio(self.stream, ratio) };
    }

    /// Drop queued audio (e.g. after loading a state).
    pub fn clear(&self) {
        // SAFETY: valid stream.
        unsafe { SDL_ClearAudioStream(self.stream) };
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        // SAFETY: the stream (and its device) are owned by self.
        unsafe { SDL_DestroyAudioStream(self.stream) };
    }
}
