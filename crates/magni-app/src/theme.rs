use serde::{Deserialize, Serialize};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::Dark,
        }
    }

    pub const fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }

    pub const fn palette(self) -> ThemePalette {
        match self {
            Self::Dark => ThemePalette::dark(),
            Self::Light => ThemePalette::light(),
        }
    }
}

impl FromStr for ThemeMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            other => Err(format!("unsupported theme '{other}' (expected 'dark' or 'light')")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    // Primary surfaces
    pub bg_window: u32,
    pub bg_panel: u32,
    pub bg_filter_bar: u32,
    pub bg_status_bar: u32,
    pub bg_input: u32,
    pub bg_control: u32,
    pub bg_button_elevated: u32,
    pub bg_selected: u32,
    pub bg_hover: u32,
    pub bg_snippet: u32,
    pub bg_dropdown: u32,
    pub bg_dropdown_header: u32,
    pub bg_dropdown_hover: u32,
    pub bg_match_line: u32,
    pub bg_meta_pill: u32,
    pub bg_progress_bar: u32,
    pub bg_progress_track: u32,
    pub bg_clear_hover: u32,
    pub bg_splitter_hover: u32,
    pub bg_modal_backdrop: u32, // RGBA

    // Tinted semantic surfaces
    pub bg_accent_blue_tint: u32,
    pub border_accent_blue_tint: u32,
    pub bg_accent_amber_tint: u32,
    pub bg_accent_emerald_tint: u32,
    pub bg_danger_tint: u32,
    pub border_danger: u32,
    pub border_danger_hover: u32,
    pub text_danger: u32,

    // Borders
    pub border_subtle: u32,
    pub border_strong: u32,
    pub border_row_divider: u32,

    // Accents
    pub accent_blue: u32,
    pub accent_violet: u32,
    pub accent_emerald: u32,
    pub accent_amber: u32,

    // Text
    pub text_primary: u32,
    pub text_secondary: u32,
    pub text_muted: u32,
    pub text_on_accent: u32,
    pub text_line_num: u32,
    pub text_tpn_divider: u32,

    // Selection & Match Highlights
    pub selection_bg: u32,   // RGBA
    pub highlight_text: u32, // RGB
    pub highlight_bg: u32,   // RGBA
}

impl ThemePalette {
    /// Dark Obsidian / Tokyo-Night inspired palette.
    pub const fn dark() -> Self {
        Self {
            bg_window: 0x0F1117,
            bg_panel: 0x151922,
            bg_filter_bar: 0x12161F,
            bg_status_bar: 0x0B0D12,
            bg_input: 0x1B202C,
            bg_control: 0x1B202C,
            bg_button_elevated: 0x1E293B,
            bg_selected: 0x1F283D,
            bg_hover: 0x1A202E,
            bg_snippet: 0x11151F,
            bg_dropdown: 0x181D29,
            bg_dropdown_header: 0x131822,
            bg_dropdown_hover: 0x252E42,
            bg_match_line: 0x1E2638,
            bg_meta_pill: 0x1B2233,
            bg_progress_bar: 0x131926,
            bg_progress_track: 0x232B3E,
            bg_clear_hover: 0x2D3548,
            bg_splitter_hover: 0x1B263B,
            bg_modal_backdrop: 0x05070DC8,

            bg_accent_blue_tint: 0x1E2E4A,
            border_accent_blue_tint: 0x2F4670,
            bg_accent_amber_tint: 0x3B2F14,
            bg_accent_emerald_tint: 0x163329,
            bg_danger_tint: 0x2C1820,
            border_danger: 0x7F1D1D,
            border_danger_hover: 0xEF4444,
            text_danger: 0xFCA5A5,

            border_subtle: 0x262D3F,
            border_strong: 0x323B52,
            border_row_divider: 0x22293A,

            accent_blue: 0x3B82F6,
            accent_violet: 0x8B5CF6,
            accent_emerald: 0x10B981,
            accent_amber: 0xF59E0B,

            text_primary: 0xE6EAF2,
            text_secondary: 0x94A0B8,
            text_muted: 0x5C667D,
            text_on_accent: 0xFFFFFF,
            text_line_num: 0x4ADE80,
            text_tpn_divider: 0x3B455E,

            selection_bg: 0x3B82F644,
            highlight_text: 0xF59E0B,
            highlight_bg: 0xF59E0B33,
        }
    }

    /// Clean daylight Slate/Alabaster light palette with high-contrast text & accents.
    pub const fn light() -> Self {
        Self {
            bg_window: 0xF8FAFC,
            bg_panel: 0xFFFFFF,
            bg_filter_bar: 0xF1F5F9,
            bg_status_bar: 0xF1F5F9,
            bg_input: 0xF1F5F9,
            bg_control: 0xFFFFFF,
            bg_button_elevated: 0xF1F5F9,
            bg_selected: 0xDBEAFE,
            bg_hover: 0xF1F5F9,
            bg_snippet: 0xEEF2F6,
            bg_dropdown: 0xFFFFFF,
            bg_dropdown_header: 0xF8FAFC,
            bg_dropdown_hover: 0xF1F5F9,
            bg_match_line: 0xEFF6FF,
            bg_meta_pill: 0xE2E8F0,
            bg_progress_bar: 0xEFF6FF,
            bg_progress_track: 0xCBD5E1,
            bg_clear_hover: 0xE2E8F0,
            bg_splitter_hover: 0xDBEAFE,
            bg_modal_backdrop: 0x0F172A66,

            bg_accent_blue_tint: 0xDBEAFE,
            border_accent_blue_tint: 0x93C5FD,
            bg_accent_amber_tint: 0xFEF3C7,
            bg_accent_emerald_tint: 0xD1FAE5,
            bg_danger_tint: 0xFEE2E2,
            border_danger: 0xFCA5A5,
            border_danger_hover: 0xDC2626,
            text_danger: 0xB91C1C,

            border_subtle: 0xE2E8F0,
            border_strong: 0xCBD5E1,
            border_row_divider: 0xE2E8F0,

            accent_blue: 0x2563EB,
            accent_violet: 0x7C3AED,
            accent_emerald: 0x059669,
            accent_amber: 0xB45309,

            text_primary: 0x0F172A,
            text_secondary: 0x475569,
            text_muted: 0x64748B,
            text_on_accent: 0xFFFFFF,
            text_line_num: 0x059669,
            text_tpn_divider: 0xCBD5E1,

            selection_bg: 0x2563EB33,
            highlight_text: 0x92400E,
            highlight_bg: 0xFDE68A99,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_toggle_and_parse() {
        assert_eq!(ThemeMode::Dark.toggle(), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.toggle(), ThemeMode::Dark);
        assert_eq!(ThemeMode::from_str("light").unwrap(), ThemeMode::Light);
        assert_eq!(ThemeMode::from_str("DARK").unwrap(), ThemeMode::Dark);
        assert!(ThemeMode::from_str("sepia").is_err());
    }

    #[test]
    fn dark_and_light_palettes_differ_on_surfaces_and_text() {
        let dark = ThemeMode::Dark.palette();
        let light = ThemeMode::Light.palette();
        assert_ne!(dark.bg_window, light.bg_window);
        assert_ne!(dark.bg_panel, light.bg_panel);
        assert_ne!(dark.text_primary, light.text_primary);
        assert_ne!(dark.border_subtle, light.border_subtle);
    }
}
