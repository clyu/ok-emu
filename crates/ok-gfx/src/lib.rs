//! Vulkan renderer of ok-emu: draws the pictures of any core, which gives their size, their
//! colours and the part of them to show.
//!
//! The renderer is window-system agnostic: the frontend passes the instance extensions its
//! window system needs and a callback that creates the `VkSurfaceKHR`. An offscreen mode
//! (no surface) is used for tests and GPU screenshots.

pub mod layout;
mod renderer;

pub use ash;
pub use layout::{Rect, Scale, View, picture_point, picture_rect, window_size};
pub use renderer::{Filter, Frame, GfxError, PALETTE_ENTRIES, PresentMode, Renderer, RendererConfig, Source};
