//! regia-desktop：GPUI 桌面客户端。

pub mod assets;
pub mod backend;
pub mod cli;
pub mod i18n;
mod markdown_blocks;
pub mod model;
pub mod state;
pub mod ui;

/// Font family used when the configured interface font lacks CJK glyphs.
pub(crate) const CJK_FALLBACK_FONT: &str = "Noto Sans CJK SC";

/// The kit's Dot icon is a one-unit outline and does not provide a filled
/// status dot at this size; render this shape through the kit Icon component.
pub(crate) const TALLY_DOT_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><circle cx="4" cy="4" r="4" fill="currentColor"/></svg>"#;
