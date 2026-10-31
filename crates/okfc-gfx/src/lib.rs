//! Vulkan renderer for OK-FC.
//!
//! The renderer is window-system agnostic: the frontend passes the instance extensions its
//! window system needs and a callback that creates the `VkSurfaceKHR`. An offscreen mode
//! (no surface) is used for tests and GPU screenshots.

pub mod layout;
mod renderer;

pub use ash;
pub use layout::{Rect, Scale, picture_rect};
pub use renderer::{Filter, GfxError, PresentMode, Renderer, RendererConfig};
