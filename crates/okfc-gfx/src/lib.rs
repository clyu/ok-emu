//! Vulkan renderer for OK-FC.
//!
//! The renderer is window-system agnostic: the frontend passes the instance extensions its
//! window system needs and a callback that creates the `VkSurfaceKHR`. An offscreen mode
//! (no surface) is used for tests and GPU screenshots.

pub mod layout;
mod renderer;

pub use ash;
pub use layout::{
    DEFAULT_OVERSCAN, MAX_OVERSCAN, Rect, SIDE_CROP, Scale, picture_rect, visible_columns, visible_lines, window_size,
};
pub use renderer::{Filter, GfxError, PresentMode, Renderer, RendererConfig};
