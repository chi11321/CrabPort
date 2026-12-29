//! Runtime-configurable color theme with full RGBA support.
//!
//! Colors live in `crabport_core::config::ThemeConfig` (serialized to
//! `[appearance.theme]` in `config.toml`) as human-readable strings — either
//! 6-digit hex (`#RRGGBB`), 8-digit RGBA hex (`#RRGGBBAA`), or CSS
//! `rgb(r, g, b)` / `rgba(r, g, b, a)`.
//!
//! Every field exposes:
//! - a legacy `u32` accessor (e.g. `color::bg_base()`, returning clean
//!   `0x00RRGGBB` for RGB fields or `0xRRGGBBAA` for RGBA-packed fields so
//!   existing `rgb(...)` / `(c << 8) | alpha` call sites never corrupt channels),
//! - a full [`Rgba`] accessor (e.g. `color::bg_base_rgba()`) honoring the exact
//!   alpha channel configured by the user.
//!
//! `refresh_theme()` reloads the live config into the cached [`Theme`] so
//! changes from the Settings / Theme Editor windows take effect immediately.

use gpui::{Rgba, rgba};
use parking_lot::RwLock;
use std::sync::LazyLock;

use crabport_core::config::{self, ThemeConfig};

// ---------------------------------------------------------------------------
// Color parsing, formatting & HSVA conversion
// ---------------------------------------------------------------------------

/// Parse a hex color string into the `u32` form expected by GPUI's
/// `rgb()` / `rgba()`.
///
/// Accepted forms (case-insensitive):
/// - `"#RRGGBB"`, `"RRGGBB"` → `0x00RRGGBB`
/// - `"#RRGGBBAA"`, `"RRGGBBAA"` → `0xRRGGBBAA`
pub fn parse_hex(s: &str) -> Option<u32> {
    let s = s.trim().trim_start_matches('#');
    if s.len() == 6 || s.len() == 8 {
        u32::from_str_radix(s, 16).ok()
    } else {
        None
    }
}

/// Parse any supported color string into `(r, g, b, a)` bytes (`0..=255`).
///
/// Accepted formats (case-insensitive, surrounding whitespace ignored):
/// - `#RRGGBB` / `RRGGBB` → alpha `255`
/// - `#RRGGBBAA` / `RRGGBBAA` → explicit alpha byte
/// - `rgb(r, g, b)` → channels `0..=255`, alpha `255`
/// - `rgba(r, g, b, a)` → `r,g,b` in `0..=255`, `a` in `0.0..=1.0` or `0%..=100%`
pub fn parse_color_parts(s: &str) -> Option<(u8, u8, u8, u8)> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }

    // CSS `rgba(...)` / `rgb(...)`
    let lower = trimmed.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return None;
        }
        let r = parts[0].parse::<u8>().ok()?;
        let g = parts[1].parse::<u8>().ok()?;
        let b = parts[2].parse::<u8>().ok()?;
        let a_f = if let Some(pct) = parts[3].strip_suffix('%') {
            pct.trim().parse::<f32>().ok()? / 100.0
        } else {
            parts[3].parse::<f32>().ok()?
        };
        if !a_f.is_finite() || !(0.0..=1.0).contains(&a_f) {
            return None;
        }
        let a = (a_f * 255.0).round().clamp(0.0, 255.0) as u8;
        return Some((r, g, b, a));
    }
    if let Some(inner) = lower
        .strip_prefix("rgb(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 3 {
            return None;
        }
        let r = parts[0].parse::<u8>().ok()?;
        let g = parts[1].parse::<u8>().ok()?;
        let b = parts[2].parse::<u8>().ok()?;
        return Some((r, g, b, 255));
    }

    // Hex `#RRGGBB` or `#RRGGBBAA`
    let hex = trimmed.trim_start_matches('#');
    if hex.len() == 6 {
        let v = u32::from_str_radix(hex, 16).ok()?;
        let [_, r, g, b] = v.to_be_bytes();
        Some((r, g, b, 255))
    } else if hex.len() == 8 {
        let v = u32::from_str_radix(hex, 16).ok()?;
        let [r, g, b, a] = v.to_be_bytes();
        Some((r, g, b, a))
    } else {
        None
    }
}

/// Convert `(r, g, b, a)` bytes into GPUI [`Rgba`].
#[inline]
pub fn parts_to_rgba(r: u8, g: u8, b: u8, a: u8) -> Rgba {
    let packed =
        ((r as u32) << 24) | ((g as u32) << 16) | ((b as u32) << 8) | (a as u32);
    rgba(packed)
}

/// Parse any supported color string (`#RRGGBB`, `#RRGGBBAA`, `rgb(...)`,
/// `rgba(...)`) directly into GPUI [`Rgba`].
pub fn parse_color_rgba(s: &str) -> Option<Rgba> {
    let (r, g, b, a) = parse_color_parts(s)?;
    Some(parts_to_rgba(r, g, b, a))
}

/// Format `(r, g, b, a)` as `#rrggbb` when fully opaque (`a == 255`), or
/// `#rrggbbaa` when translucent (`a < 255`).
pub fn format_hex_rgba(r: u8, g: u8, b: u8, a: u8) -> String {
    if a == 255 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
    }
}

/// Format `(r, g, b, a)` as CSS `rgba(r, g, b, a)` (2 decimal places on alpha).
pub fn format_css_rgba(r: u8, g: u8, b: u8, a: u8) -> String {
    let alpha = (a as f32) / 255.0;
    if a == 255 {
        format!("rgba({r}, {g}, {b}, 1)")
    } else if a == 0 {
        format!("rgba({r}, {g}, {b}, 0)")
    } else {
        format!("rgba({r}, {g}, {b}, {alpha:.2})")
    }
}

/// Convert `(r, g, b, a)` bytes into `(h, s, v, a)` with `h` in `0.0..360.0`
/// and `s, v, a` in `0.0..=1.0`.
pub fn rgba_to_hsva(r: u8, g: u8, b: u8, a: u8) -> (f32, f32, f32, f32) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;

    let h = if delta <= f32::EPSILON {
        0.0
    } else if (max - rf).abs() <= f32::EPSILON {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max - gf).abs() <= f32::EPSILON {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    let s = if max <= f32::EPSILON {
        0.0
    } else {
        delta / max
    };
    (h.clamp(0.0, 360.0), s.clamp(0.0, 1.0), max.clamp(0.0, 1.0), a as f32 / 255.0)
}

/// Convert `(h, s, v, a)` (`h` in `0.0..=360.0`, `s, v, a` in `0.0..=1.0`)
/// into `(r, g, b, a)` bytes.
pub fn hsva_to_rgba(h: f32, s: f32, v: f32, a: f32) -> (u8, u8, u8, u8) {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match h {
        h if h < 60.0 => (c, x, 0.0),
        h if h < 120.0 => (x, c, 0.0),
        h if h < 180.0 => (0.0, c, x),
        h if h < 240.0 => (0.0, x, c),
        h if h < 300.0 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let to_u8 = |f: f32| ((f + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    let a_u8 = (a.clamp(0.0, 1.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    (to_u8(r1), to_u8(g1), to_u8(b1), a_u8)
}

#[inline]
fn pack_u32_rgb(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

#[inline]
fn pack_u32_rgba(r: u8, g: u8, b: u8, a: u8) -> u32 {
    ((r as u32) << 24) | ((g as u32) << 16) | ((b as u32) << 8) | (a as u32)
}

// ---------------------------------------------------------------------------
// Parsed theme
// ---------------------------------------------------------------------------

macro_rules! pack_field {
    (rgb, $r:expr, $g:expr, $b:expr, $_a:expr) => {
        pack_u32_rgb($r, $g, $b)
    };
    (rgba, $r:expr, $g:expr, $b:expr, $a:expr) => {
        pack_u32_rgba($r, $g, $b, $a)
    };
}

macro_rules! theme_fields {
    ( $( $kind:ident $name:ident, $rgba_name:ident => $section:ident . $field:ident ),+ $(,)? ) => {
        #[derive(Clone, Copy, Debug)]
        pub struct Theme {
            $( pub $name: u32, )+
            $( pub $rgba_name: Rgba, )+
        }

        impl Theme {
            /// Parse a [`ThemeConfig`] into both legacy `u32` and full [`Rgba`]
            /// values, falling back to `ThemeConfig::modern_dark()` per
            /// malformed or empty field.
            pub fn from_config(cfg: &ThemeConfig) -> Self {
                let fallback = ThemeConfig::modern_dark();
                $(
                    let ($name, $rgba_name) = {
                        let (r, g, b, a) = parse_color_parts(&cfg.$section.$field)
                            .or_else(|| parse_color_parts(&fallback.$section.$field))
                            .expect("modern-dark preset must parse");
                        (pack_field!($kind, r, g, b, a), parts_to_rgba(r, g, b, a))
                    };
                )+
                Self {
                    $( $name, )+
                    $( $rgba_name, )+
                }
            }
        }

        $(
            pub fn $name() -> u32 { theme().$name }
            pub fn $rgba_name() -> Rgba { theme().$rgba_name }
        )+
    };
}

theme_fields!(
    // Base
    rgb bg_base, bg_base_rgba => base.bg_base,
    rgb bg_sidebar, bg_sidebar_rgba => base.bg_sidebar,
    rgb bg_tab_bar, bg_tab_bar_rgba => base.bg_tab_bar,
    // Border
    rgb border, border_rgba => border.border,
    // Surface
    rgb surface_hover, surface_hover_rgba => surface.surface_hover,
    rgb surface_active, surface_active_rgba => surface.surface_active,
    // Text
    rgb text_primary, text_primary_rgba => text.text_primary,
    rgb text_muted, text_muted_rgba => text.text_muted,
    // Tab button
    rgb tab_btn_bg, tab_btn_bg_rgba => tab_button.bg,
    rgb tab_btn_bg_hover, tab_btn_bg_hover_rgba => tab_button.bg_hover,
    rgb tab_btn_bg_selected, tab_btn_bg_selected_rgba => tab_button.bg_selected,
    rgb tab_btn_bg_pressed, tab_btn_bg_pressed_rgba => tab_button.bg_pressed,
    rgb tab_btn_bg_disabled, tab_btn_bg_disabled_rgba => tab_button.bg_disabled,
    rgb tab_btn_border, tab_btn_border_rgba => tab_button.border,
    rgb tab_btn_text_disabled, tab_btn_text_disabled_rgba => tab_button.text_disabled,
    // Button
    rgb btn_bg, btn_bg_rgba => button.bg,
    rgb btn_bg_hover, btn_bg_hover_rgba => button.bg_hover,
    rgb btn_bg_selected, btn_bg_selected_rgba => button.bg_selected,
    rgb btn_bg_pressed, btn_bg_pressed_rgba => button.bg_pressed,
    rgb btn_bg_disabled, btn_bg_disabled_rgba => button.bg_disabled,
    rgb btn_border, btn_border_rgba => button.border,
    rgb btn_text_disabled, btn_text_disabled_rgba => button.text_disabled,
    // Button — primary
    rgb btn_primary_bg, btn_primary_bg_rgba => button_primary.bg,
    rgb btn_primary_bg_hover, btn_primary_bg_hover_rgba => button_primary.bg_hover,
    rgb btn_primary_bg_selected, btn_primary_bg_selected_rgba => button_primary.bg_selected,
    rgb btn_primary_bg_disabled, btn_primary_bg_disabled_rgba => button_primary.bg_disabled,
    rgb btn_primary_border, btn_primary_border_rgba => button_primary.border,
    rgb btn_primary_text_disabled, btn_primary_text_disabled_rgba => button_primary.text_disabled,
    // Button — ghost (8-digit RGBA native)
    rgba btn_ghost_bg, btn_ghost_bg_rgba => button_ghost.bg,
    rgba btn_ghost_bg_hover, btn_ghost_bg_hover_rgba => button_ghost.bg_hover,
    rgba btn_ghost_bg_selected, btn_ghost_bg_selected_rgba => button_ghost.bg_selected,
    rgba btn_ghost_bg_disabled, btn_ghost_bg_disabled_rgba => button_ghost.bg_disabled,
    rgba btn_ghost_border, btn_ghost_border_rgba => button_ghost.border,
    rgba btn_ghost_text_disabled, btn_ghost_text_disabled_rgba => button_ghost.text_disabled,
    // Input
    rgb input_bg, input_bg_rgba => input.bg,
    rgb input_bg_focused, input_bg_focused_rgba => input.bg_focused,
    rgb input_bg_disabled, input_bg_disabled_rgba => input.bg_disabled,
    rgb input_text_disabled, input_text_disabled_rgba => input.text_disabled,
    rgb input_border, input_border_rgba => input.border,
    rgb input_border_hover, input_border_hover_rgba => input.border_hover,
    rgb input_border_focused, input_border_focused_rgba => input.border_focused,
    rgb input_border_error, input_border_error_rgba => input.border_error,
    rgb input_placeholder, input_placeholder_rgba => input.placeholder,
    rgba input_selection, input_selection_rgba => input.selection,
    // Command
    rgba command_overlay, command_overlay_rgba => command.overlay,
    rgb command_bg, command_bg_rgba => command.bg,
    rgb command_border, command_border_rgba => command.border,
    rgb command_item_hover, command_item_hover_rgba => command.item_hover,
    rgb command_item_active, command_item_active_rgba => command.item_active,
    rgb command_group_label, command_group_label_rgba => command.group_label,
    // Terminal ANSI
    rgb term_fg, term_fg_rgba => terminal.fg,
    rgb term_bg, term_bg_rgba => terminal.bg,
    rgb term_cursor, term_cursor_rgba => terminal.cursor,
    rgb term_black, term_black_rgba => terminal.black,
    rgb term_red, term_red_rgba => terminal.red,
    rgb term_green, term_green_rgba => terminal.green,
    rgb term_yellow, term_yellow_rgba => terminal.yellow,
    rgb term_blue, term_blue_rgba => terminal.blue,
    rgb term_magenta, term_magenta_rgba => terminal.magenta,
    rgb term_cyan, term_cyan_rgba => terminal.cyan,
    rgb term_white, term_white_rgba => terminal.white,
    rgb term_bright_black, term_bright_black_rgba => terminal.bright_black,
    rgb term_bright_red, term_bright_red_rgba => terminal.bright_red,
    rgb term_bright_green, term_bright_green_rgba => terminal.bright_green,
    rgb term_bright_yellow, term_bright_yellow_rgba => terminal.bright_yellow,
    rgb term_bright_blue, term_bright_blue_rgba => terminal.bright_blue,
    rgb term_bright_magenta, term_bright_magenta_rgba => terminal.bright_magenta,
    rgb term_bright_cyan, term_bright_cyan_rgba => terminal.bright_cyan,
    rgb term_bright_white, term_bright_white_rgba => terminal.bright_white,
    // Selection
    rgb selection_bg, selection_bg_rgba => selection.bg,
);

// ---------------------------------------------------------------------------
// Cached global theme
// ---------------------------------------------------------------------------

/// Process-wide parsed theme, initialized from `config.toml` on first
/// access. [`refresh_theme`] re-reads the live config into this cache.
static THEME: LazyLock<RwLock<Theme>> =
    LazyLock::new(|| RwLock::new(Theme::from_config(&config::snapshot().appearance.theme)));

/// Take a read lock and return a snapshot of the current theme. Cheap
/// (struct copy) — call freely from render paths.
pub fn theme() -> Theme {
    *THEME.read()
}

/// Load `cfg` into the cached [`Theme`] **without** touching `config.toml`.
/// Used by the Theme Editor for live preview: every window repaints with the
/// in-progress palette, and a later [`refresh_theme`] (e.g. when the editor
/// closes without saving) restores the persisted theme.
pub fn preview_theme(cfg: &ThemeConfig) {
    *THEME.write() = Theme::from_config(cfg);
}

/// Re-read the live `config.toml` theme into the cached [`Theme`]. Call this
/// after mutating `config::update(|cfg| cfg.appearance.theme = ...)` so every
/// subsequent `color::*()` accessor reflects the new values.
pub fn refresh_theme() {
    let snapshot = config::snapshot();
    let mut guard = THEME.write();
    *guard = Theme::from_config(&snapshot.appearance.theme);
}

/// Apply a preset by id and persist it.
pub fn apply_preset(id: &str) -> Theme {
    let _ = config::update(|cfg| {
        cfg.appearance.theme = ThemeConfig::preset(id);
    });
    refresh_theme();
    theme()
}

/// Apply a theme by id (built-in OR custom) and persist it.
pub fn apply_theme(id: &str) -> Theme {
    let cfg = crate::theme::get(id);
    let _ = config::update(|c| {
        c.appearance.theme = cfg;
    });
    refresh_theme();
    theme()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_accepts_6_and_8_digit_forms() {
        assert_eq!(parse_hex("#14161c"), Some(0x0014161c));
        assert_eq!(parse_hex("14161c"), Some(0x0014161c));
        assert_eq!(parse_hex("  #FFAA00  "), Some(0x00ffaa00));
        // 8-digit keeps the alpha byte in the low position (0xRRGGBBAA).
        assert_eq!(parse_hex("#818cf833"), Some(0x818cf833));
        assert_eq!(parse_hex("00000000"), Some(0x00000000));
    }

    #[test]
    fn parse_hex_rejects_everything_else() {
        for bad in [
            "",
            "#",
            "#fff",
            "#12345",
            "#1234567",
            "#123456789",
            "zzzzzz",
            "#gggggg",
        ] {
            assert_eq!(parse_hex(bad), None, "input {bad:?}");
        }
    }

    #[test]
    fn parse_color_parts_supports_hex_rgb_and_rgba() {
        assert_eq!(parse_color_parts("#14161c"), Some((0x14, 0x16, 0x1c, 255)));
        assert_eq!(parse_color_parts("#818cf833"), Some((0x81, 0x8c, 0xf8, 0x33)));
        assert_eq!(parse_color_parts("rgb(10, 20, 30)"), Some((10, 20, 30, 255)));
        assert_eq!(
            parse_color_parts("rgba(255, 128, 0, 0.5)"),
            Some((255, 128, 0, 128))
        );
        assert_eq!(
            parse_color_parts("RGBA(12, 34, 56, 50%)"),
            Some((12, 34, 56, 128))
        );
        assert_eq!(parse_color_parts("rgba(255, 0, 0, 1.5)"), None);
        assert_eq!(parse_color_parts("rgba(300, 0, 0, 0.5)"), None);
        assert_eq!(parse_color_parts("not-a-color"), None);
    }

    #[test]
    fn format_and_hsva_roundtrip() {
        assert_eq!(format_hex_rgba(0x14, 0x16, 0x1c, 255), "#14161c");
        assert_eq!(format_hex_rgba(0x81, 0x8c, 0xf8, 0x33), "#818cf833");
        assert_eq!(format_css_rgba(255, 0, 128, 255), "rgba(255, 0, 128, 1)");
        assert_eq!(format_css_rgba(255, 0, 128, 0), "rgba(255, 0, 128, 0)");

        let (h, s, v, a) = rgba_to_hsva(110, 122, 226, 180);
        let (r2, g2, b2, a2) = hsva_to_rgba(h, s, v, a);
        assert!((r2 as i16 - 110).abs() <= 1);
        assert!((g2 as i16 - 122).abs() <= 1);
        assert!((b2 as i16 - 226).abs() <= 1);
        assert_eq!(a2, 180);
    }

    #[test]
    fn from_config_falls_back_per_field_on_bad_values_and_preserves_rgba() {
        let fallback = Theme::from_config(&ThemeConfig::modern_dark());

        let mut cfg = ThemeConfig::modern_dark();
        cfg.base.bg_base = "not-a-color".into();
        cfg.text.text_primary = String::new();
        cfg.terminal.red = "#ff0000".into();
        cfg.base.bg_sidebar = "rgba(30, 40, 50, 0.5)".into();

        let theme = Theme::from_config(&cfg);
        assert_eq!(theme.bg_base, fallback.bg_base);
        assert_eq!(theme.text_primary, fallback.text_primary);
        assert_eq!(theme.term_red, 0x00ff0000);
        // Legacy u32 keeps clean 0x00RRGGBB while `_rgba` carries full alpha.
        assert_eq!(theme.bg_sidebar, 0x001e2832);
        assert!((theme.bg_sidebar_rgba.a - (128.0 / 255.0)).abs() < 0.01);
        assert_eq!(theme.border, fallback.border);
    }
}
