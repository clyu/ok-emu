//! Thin safe wrapper over the parts of SDL3 the backend uses: initialization, one window,
//! events, gamepads, an audio output stream and Vulkan surface creation.
//!
//! All functions except the audio stream methods and the waker must be called on the main
//! thread.

use std::cell::Cell;
use std::ffi::{CStr, CString, c_char};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ash::vk;
use sdl3_sys::audio::*;
use sdl3_sys::clipboard::SDL_GetClipboardText;
use sdl3_sys::error::SDL_GetError;
use sdl3_sys::events::{
    SDL_Event, SDL_PollEvent, SDL_PushEvent, SDL_RegisterEvents, SDL_UserEvent, SDL_WaitEvent, SDL_WaitEventTimeout,
};
use sdl3_sys::gamepad::{
    SDL_AddGamepadMapping, SDL_CloseGamepad, SDL_Gamepad, SDL_GetGamepadMappingForGUID, SDL_GetGamepadMappingForID,
    SDL_GetGamepadName, SDL_OpenGamepad,
};
use sdl3_sys::guid::SDL_GUID;
use sdl3_sys::hints::{SDL_GetHint, SDL_SetHint};
use sdl3_sys::init::*;
use sdl3_sys::joystick::{SDL_GetJoystickGUIDForID, SDL_GetJoystickNameForID, SDL_JoystickID, SDL_UpdateJoysticks};
use sdl3_sys::mouse::{
    SDL_CreateSystemCursor, SDL_Cursor, SDL_DestroyCursor, SDL_GetDefaultCursor, SDL_SYSTEM_CURSOR_CROSSHAIR,
    SDL_SetCursor,
};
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
    wake: Arc<Wake>,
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
            SDL_SetHint(sdl3_sys::hints::SDL_HINT_APP_ID, c"ok-emu".as_ptr());
            // SDL reads the gamepads, which nothing tells of a change, as it waits for events:
            // with one open it would wake every millisecond. They are read when the loop
            // wakes instead (see `update_joysticks`).
            SDL_SetHint(sdl3_sys::hints::SDL_HINT_AUTO_UPDATE_JOYSTICKS, c"0".as_ptr());
            if !SDL_Init(SDL_INIT_VIDEO | SDL_INIT_GAMEPAD | SDL_INIT_EVENTS) {
                anyhow::bail!("SDL_Init (video) failed: {}", error());
            }
            // Audio is optional: run silently if no device can be opened.
            if !SDL_InitSubSystem(SDL_INIT_AUDIO) {
                tracing::warn!("SDL audio unavailable: {}", error());
            }
        }
        // SAFETY: SDL is initialized.
        let event = unsafe { SDL_RegisterEvents(1) };
        if event == 0 {
            anyhow::bail!("SDL_RegisterEvents failed: {}", error());
        }
        let wake = Arc::new(Wake { event, pending: AtomicBool::new(false), open: Mutex::new(true) });
        Ok(Self { wake, _not_send: std::marker::PhantomData })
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

    /// Wait for the next event, until `until` if given (`None` then if none came).
    pub fn wait_event(&self, until: Option<Instant>) -> Option<SDL_Event> {
        let mut ev = std::mem::MaybeUninit::<SDL_Event>::uninit();
        // SAFETY: both fully initialize the event when they return true.
        unsafe {
            let got = match until {
                None => SDL_WaitEvent(ev.as_mut_ptr()),
                Some(until) => {
                    // Rounded up: waking before `until` would only wait again.
                    let nanos = until.saturating_duration_since(Instant::now()).as_nanos();
                    let millis = i32::try_from(nanos.div_ceil(1_000_000)).unwrap_or(i32::MAX);
                    SDL_WaitEventTimeout(ev.as_mut_ptr(), millis)
                }
            };
            got.then(|| ev.assume_init())
        }
    }

    /// Read the gamepads, queueing events for what changed.
    pub fn update_joysticks(&self) {
        // SAFETY: SDL is initialized.
        unsafe { SDL_UpdateJoysticks() };
    }

    /// Whether `ev` is the event of a [`Wake`]; the next wake then sends one again.
    pub fn is_wake(&self, ev: &SDL_Event) -> bool {
        // SAFETY: every SDL_Event variant starts with the 32-bit event type.
        let ours = unsafe { ev.r#type } == self.wake.event;
        if ours {
            self.wake.pending.swap(false, Ordering::AcqRel);
        }
        ours
    }
}

impl Drop for Sdl {
    fn drop(&mut self) {
        *self.wake.open.lock().unwrap() = false;
        // SAFETY: all SDL objects owned by the backend and the app are dropped before `Sdl`.
        unsafe { SDL_Quit() };
    }
}

/// Ends [`Sdl::wait_event`] from another thread with an event of its own type.
#[derive(Debug)]
struct Wake {
    event: u32,
    /// An event of this wake is queued and not taken yet (see [`Sdl::is_wake`]): what has
    /// changed before is seen when it is.
    pending: AtomicBool,
    /// SDL has not shut down.
    open: Mutex<bool>,
}

impl Wake {
    fn wake(&self) {
        if self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let open = self.open.lock().unwrap();
        let mut ev = SDL_Event { user: SDL_UserEvent { r#type: self.event, ..Default::default() } };
        // SAFETY: SDL is initialized while `open` holds; SDL_PushEvent may be called from any
        // thread, and it ends a wait on the main thread.
        if !*open || !unsafe { SDL_PushEvent(&mut ev) } {
            self.pending.store(false, Ordering::Release);
        }
    }
}

/// A Vulkan-capable window.
#[derive(Debug)]
pub struct Window {
    raw: *mut SDL_Window,
    wake: Arc<Wake>,
    /// The crosshair pointer, once it was shown; null before.
    crosshair: Cell<*mut SDL_Cursor>,
}

impl Window {
    pub fn new(sdl: &Sdl, title: &str, width: u32, height: u32) -> anyhow::Result<Self> {
        let title = CString::new(title)?;
        let flags = SDL_WINDOW_VULKAN | SDL_WINDOW_RESIZABLE | SDL_WINDOW_HIGH_PIXEL_DENSITY;
        // SAFETY: valid title string; SDL is initialized.
        let raw = unsafe { SDL_CreateWindow(title.as_ptr(), width as i32, height as i32, flags) };
        if raw.is_null() {
            anyhow::bail!("SDL_CreateWindow failed: {}", error());
        }
        Ok(Self { raw, wake: sdl.wake.clone(), crosshair: Cell::new(std::ptr::null_mut()) })
    }

    /// Pixels to a unit of the coordinates in which mouse events come.
    pub fn pixel_density(&self) -> f32 {
        // SAFETY: valid window.
        let density = unsafe { SDL_GetWindowPixelDensity(self.raw) };
        if density > 0.0 { density } else { 1.0 }
    }
}

impl ok_ui::Window for Window {
    fn size_in_pixels(&self) -> (u32, u32) {
        let (mut w, mut h) = (0, 0);
        // SAFETY: valid window and out pointers.
        unsafe { SDL_GetWindowSizeInPixels(self.raw, &mut w, &mut h) };
        (w.max(0) as u32, h.max(0) as u32)
    }

    fn set_title(&self, title: &str) {
        if let Ok(t) = CString::new(title) {
            // SAFETY: valid window and string.
            unsafe { SDL_SetWindowTitle(self.raw, t.as_ptr()) };
        }
    }

    fn is_fullscreen(&self) -> bool {
        // SAFETY: valid window.
        unsafe { SDL_GetWindowFlags(self.raw) & SDL_WINDOW_FULLSCREEN != 0 }
    }

    fn set_fullscreen(&self, on: bool) {
        // SAFETY: valid window.
        unsafe { SDL_SetWindowFullscreen(self.raw, on) };
    }

    fn set_crosshair(&self, on: bool) {
        let cursor = if on {
            if self.crosshair.get().is_null() {
                // SAFETY: SDL is initialized; the cursor is freed with the window.
                self.crosshair.set(unsafe { SDL_CreateSystemCursor(SDL_SYSTEM_CURSOR_CROSSHAIR) });
            }
            self.crosshair.get()
        } else {
            // SAFETY: SDL is initialized; the default cursor is SDL's own.
            unsafe { SDL_GetDefaultCursor() }
        };
        if !cursor.is_null() {
            // SAFETY: a valid cursor.
            unsafe { SDL_SetCursor(cursor) };
        }
    }

    fn clipboard_text(&self) -> Option<String> {
        // SAFETY: the result is a string we must free (empty when there is no text), or NULL.
        take_sdl_string(unsafe { SDL_GetClipboardText() }).filter(|s| !s.is_empty())
    }

    fn vulkan_instance_extensions(&self) -> anyhow::Result<Vec<*const c_char>> {
        let mut count = 0u32;
        // SAFETY: SDL returns an array of `count` static C strings, or NULL on error.
        let names = unsafe { SDL_Vulkan_GetInstanceExtensions(&mut count) };
        if names.is_null() {
            anyhow::bail!("SDL_Vulkan_GetInstanceExtensions failed: {}", error());
        }
        // SAFETY: as above.
        Ok(unsafe { std::slice::from_raw_parts(names, count as usize) }.to_vec())
    }

    fn create_vulkan_surface(&self, instance: vk::Instance) -> Result<vk::SurfaceKHR, String> {
        let mut surface = vk::SurfaceKHR::null();
        // SAFETY: valid window (created with SDL_WINDOW_VULKAN) and instance.
        let ok = unsafe { SDL_Vulkan_CreateSurface(self.raw, instance, std::ptr::null(), &mut surface) };
        if ok { Ok(surface) } else { Err(error()) }
    }

    fn open_audio(&self, sample_rate: u32, channels: u32) -> anyhow::Result<Box<dyn ok_ui::AudioOut>> {
        Ok(Box::new(AudioOut::open(sample_rate, channels)?))
    }

    fn waker(&self) -> ok_ui::Waker {
        let wake = self.wake.clone();
        ok_ui::Waker::new(move || wake.wake())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let crosshair = self.crosshair.get();
        if !crosshair.is_null() {
            // SAFETY: the cursor is owned by self; SDL shows the default one in its place.
            unsafe { SDL_DestroyCursor(crosshair) };
        }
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

/// An f32 playback stream on the default device. SDL audio streams are internally locked, and
/// the device functions may be called from any thread, so this handle can be used from another
/// thread than the window's.
#[derive(Debug)]
pub struct AudioOut {
    stream: *mut SDL_AudioStream,
    /// The logical device the stream is bound to while it plays.
    device: Option<SDL_AudioDeviceID>,
    /// Playing was asked for last, whether or not the device opened.
    playing: bool,
    sample_rate: u32,
    channels: u32,
}

// SAFETY: SDL_AudioStream functions are thread-safe (each stream has its own lock), and so are
// those that open, bind and close devices.
unsafe impl Send for AudioOut {}
// SAFETY: as above.
unsafe impl Sync for AudioOut {}

impl AudioOut {
    /// Open a stream and start playing it; SDL's audio must be initialized, as it is while a
    /// window exists.
    fn open(sample_rate: u32, channels: u32) -> anyhow::Result<Self> {
        let spec = Self::spec(sample_rate, channels);
        // SAFETY: valid specs. Binding the stream to a device sets its output format.
        let stream = unsafe { SDL_CreateAudioStream(&spec, &spec) };
        if stream.is_null() {
            anyhow::bail!("SDL_CreateAudioStream failed: {}", error());
        }
        let mut out = Self { stream, device: None, playing: false, sample_rate, channels };
        ok_ui::AudioOut::set_playing(&mut out, true)?;
        Ok(out)
    }

    fn spec(sample_rate: u32, channels: u32) -> SDL_AudioSpec {
        SDL_AudioSpec { format: SDL_AUDIO_F32, channels: channels as i32, freq: sample_rate as i32 }
    }

    fn close_device(&mut self) {
        if let Some(device) = self.device.take() {
            // SAFETY: the logical device was opened by self; closing it unbinds the stream,
            // and closing the last one on its physical device closes that, ending its thread.
            unsafe { SDL_CloseAudioDevice(device) };
        }
    }
}

impl ok_ui::AudioOut for AudioOut {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn push(&self, samples: &[f32]) {
        // Nothing would take samples from an unbound stream.
        if samples.is_empty() || self.device.is_none() {
            return;
        }
        // SAFETY: valid stream; the slice is valid for the given byte length.
        unsafe { SDL_PutAudioStreamData(self.stream, samples.as_ptr().cast(), std::mem::size_of_val(samples) as i32) };
    }

    fn queued(&self) -> usize {
        // SAFETY: valid stream.
        let bytes = unsafe { SDL_GetAudioStreamQueued(self.stream) };
        bytes.max(0) as usize / (4 * self.channels as usize)
    }

    fn set_ratio(&self, ratio: f32) {
        // SAFETY: valid stream.
        unsafe { SDL_SetAudioStreamFrequencyRatio(self.stream, ratio) };
    }

    fn clear(&self) {
        // SAFETY: valid stream.
        unsafe { SDL_ClearAudioStream(self.stream) };
    }

    fn set_playing(&mut self, on: bool) -> anyhow::Result<()> {
        if on == self.playing {
            return Ok(());
        }
        self.playing = on;
        if !on {
            self.close_device();
            return Ok(());
        }
        let spec = Self::spec(self.sample_rate, self.channels);
        // SAFETY: valid spec, a hint for the format of the physical device if it opens now.
        // A logical device opened so starts unpaused.
        let device = unsafe { SDL_OpenAudioDevice(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK, &spec) };
        if device == 0 {
            anyhow::bail!("SDL_OpenAudioDevice failed: {}", error());
        }
        self.device = Some(device);
        // SAFETY: valid device and stream, which no device holds.
        if !unsafe { SDL_BindAudioStream(device, self.stream) } {
            let e = error();
            self.close_device();
            anyhow::bail!("SDL_BindAudioStream failed: {e}");
        }
        Ok(())
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        self.close_device();
        // SAFETY: the stream is owned by self.
        unsafe { SDL_DestroyAudioStream(self.stream) };
    }
}
