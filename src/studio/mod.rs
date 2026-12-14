//! Shared rendering contracts for the five independent studio regions.
pub mod actions;
pub mod chrome;
pub mod geom;
pub mod grid_pixel;
pub mod layout;
pub mod text_ui;

pub const SLOT_TOP: usize = 0;
pub const SLOT_LEFT: usize = 1;
pub const SLOT_GRID: usize = 2;
pub const SLOT_SHEET_TABS: usize = 3;
pub const SLOT_STATUS: usize = 4;
pub const SLOT_KITTY_BASES: [u32; 5] = [15000, 15200, 4300, 15400, 15600];

/// Reuse the shaping and glyph caches across regions and frames.
pub struct StudioFonts {
    pub fonts: cosmic_text::FontSystem,
    pub swash: cosmic_text::SwashCache,
}

impl Default for StudioFonts {
    fn default() -> Self {
        Self {
            fonts: cosmic_text::FontSystem::new(),
            swash: cosmic_text::SwashCache::new(),
        }
    }
}
