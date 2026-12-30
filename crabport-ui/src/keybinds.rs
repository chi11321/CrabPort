//! Keybind catalog and registration.
//!
//! This module bridges the string-based keybind config (`config.toml`
//! `[keybinds]` section) with GPUI's typed `KeyBinding` system. Each
//! configurable action is listed in [`CATALOG`] with:
//!
//! - A stable `action_id` string (the config key)
//! - A display label (for the settings UI)
//! - A default keystroke string
//! - An optional key context (e.g. `"CrabPortTerminal"`)
//! - A builder closure that constructs the GPUI `KeyBinding` for a given
//!   keystroke string
//!
//! [`apply_bindings`] reads the config and registers all bindings with GPUI,
//! clearing any previous registrations first so runtime re-binding works.

use std::collections::BTreeMap;
use std::rc::Rc;

use gpui::{App, KeyBinding, KeyBindingContextPredicate, OperatingSystem};

use crabport_core::config;

// ---------------------------------------------------------------------------
// Catalog entry
// ---------------------------------------------------------------------------

/// Grouping of keybinds in the Settings → Keybinds tab.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeybindCategory {
    /// App-wide & classic terminal shortcuts registered with GPUI's global keymap.
    General,
    /// Shortcuts active inside the Blocks Mode composer, dispatched directly by
    /// the Blocks composer key capture so they never collide with normal inputs.
    Blocks,
}

/// One configurable keybind entry.
pub struct CatalogEntry {
    /// Stable identifier stored in `config.toml` under `[keybinds.bindings]`.
    pub action_id: &'static str,
    /// i18n key for the label shown in the Settings → Keybinds tab.
    pub label_key: &'static str,
    /// Default keystroke (used when no config override exists).
    pub default_keystroke: &'static str,
    /// Optional GPUI key context (e.g. `"CrabPortTerminal"`). `None` = global.
    pub context: Option<&'static str>,
    /// Settings UI category (`General` vs `Blocks`).
    pub category: KeybindCategory,
    /// Whether this binding is shown in the Settings → Keybinds tab.
    /// `false` for system shortcuts (Quit, Hide, Minimize, etc.) that are
    /// still registered but not user-configurable.
    pub configurable: bool,
    /// Build a `KeyBinding` for the given keystroke string. Returns `None` for
    /// locally captured bindings (such as Blocks composer shortcuts) that should
    /// not be registered in GPUI's global keymap.
    pub build: fn(&str, &App) -> Option<KeyBinding>,
}

/// A convenient wrapper that bundles the resolved keystroke (after applying
/// config overrides) with the catalog entry, used by the settings UI.
pub struct ResolvedBinding {
    pub entry: CatalogEntry,
    pub keystroke: String,
}

/// Pick the macOS or non-macOS default keystroke at compile time. An empty
/// string means "no default binding" ([`apply_bindings`] skips empties).
fn plat(mac: &'static str, other: &'static str) -> &'static str {
    if cfg!(target_os = "macos") {
        mac
    } else {
        other
    }
}

/// Expands one line per keybind into a full [`CatalogEntry`]:
/// `"id" => ActionType, context, default_keystroke, configurable`.
/// The settings label key is derived from the id
/// (`window.settings.keybinds.action_<id>`), and `context` feeds both the
/// entry field and the `KeyBinding` built by the closure, so the two can't
/// disagree.
macro_rules! entries {
    ( $( $id:literal => $action:path, $ctx:expr, $default:expr, $configurable:expr );+ $(;)? ) => {
        vec![$(
            CatalogEntry {
                action_id: $id,
                label_key: concat!("window.settings.keybinds.action_", $id),
                default_keystroke: $default,
                context: $ctx,
                category: KeybindCategory::General,
                configurable: $configurable,
                build: |ks, cx| {
                    let ctx_pred = $ctx.map(|c: &str| {
                        Rc::new(KeyBindingContextPredicate::parse(c).unwrap())
                    });
                    KeyBinding::load(ks, Box::new($action), ctx_pred, false, None, cx).ok()
                },
            }
        ),+]
    };
}

/// Helper for Blocks-mode composer shortcuts (customizable in Settings →
/// Keybinds, persisted under `[keybinds.bindings]`, and matched directly in
/// the Blocks composer without polluting GPUI's global keymap).
fn blocks_entry(
    action_id: &'static str,
    label_key: &'static str,
    default_keystroke: &'static str,
) -> CatalogEntry {
    CatalogEntry {
        action_id,
        label_key,
        default_keystroke,
        context: Some("BlocksComposer"),
        category: KeybindCategory::Blocks,
        configurable: true,
        build: |_ks, _cx| None,
    }
}

/// GPUI key context for bindings scoped to a focused terminal.
const TERM: Option<&str> = Some("CrabPortTerminal");

/// On Windows/Linux, app shortcuts using `Ctrl` (`ctrl-d`, `ctrl-f`, `ctrl-k`,
/// `ctrl-q`) collide directly with core Vim / TUI shortcuts (`<C-d>` half-page
/// down, `<C-f>` page down, `<C-k>` digraph, `<C-q>` Visual Block mode).
/// Exclude `AltScreen` on non-macOS so those keys pass straight through to Vim,
/// Neovim, Less, Htop, Tmux, etc. On macOS those shortcuts use `Cmd`, which
/// never collides with Vim's `Ctrl` bindings.
const GLOBAL_NO_ALT: Option<&str> = if cfg!(target_os = "macos") {
    None
} else {
    Some("!AltScreen")
};
const TERM_NO_ALT: Option<&str> = if cfg!(target_os = "macos") {
    Some("CrabPortTerminal")
} else {
    Some("CrabPortTerminal && !AltScreen")
};

/// The full list of configurable keybinds. Order is preserved for display.
/// Returned as a `Vec` because the default keystrokes are platform-
/// conditional (cfg!) which can't be used in a `const`/`static` context.
pub fn catalog() -> Vec<CatalogEntry> {
    let mut list = entries!(
        // ---- App-level (configurable) ----
        "toggle_command" => crate::app::ToggleCommand, GLOBAL_NO_ALT, plat("cmd-k", "ctrl-k"), true;
        "toggle_block_mode" => crate::app::ToggleBlockMode, GLOBAL_NO_ALT, plat("cmd-shift-b", "ctrl-shift-b"), true;
        "open_settings" => crate::menus::OpenSettings, None, plat("cmd-,", "ctrl-,"), true;
        "open_about" => crate::menus::OpenAbout, None, plat("cmd-shift-a", "ctrl-shift-a"), true;
        // ---- App-level (not configurable, still registered) ----
        "quit" => crate::menus::Quit, GLOBAL_NO_ALT, plat("cmd-q", "ctrl-q"), false;
        "hide" => crate::menus::Hide, None, plat("cmd-h", ""), false;
        "minimize" => crate::menus::Minimize, None, plat("cmd-m", ""), false;
        "zoom" => crate::menus::Zoom, None, "", false;
        // ---- Terminal context (not configurable) ----
        "terminal_tab" => crate::app::TerminalTab, TERM, "tab", false;
        "terminal_shift_tab" => crate::app::TerminalShiftTab, TERM, "shift-tab", false;
        // ---- Terminal context (configurable) ----
        "terminal_increase_font" => crate::app::TerminalIncreaseFont, TERM, plat("cmd-=", "ctrl-="), true;
        "terminal_decrease_font" => crate::app::TerminalDecreaseFont, TERM, plat("cmd--", "ctrl--"), true;
        "terminal_reset_font" => crate::app::TerminalResetFont, TERM, plat("cmd-0", "ctrl-0"), true;
        "terminal_search" => crate::app::TerminalSearch, TERM_NO_ALT, plat("cmd-f", "ctrl-f"), true;
        "split_vertical" => crate::app::SplitVertical, TERM_NO_ALT, plat("cmd-d", "ctrl-d"), true;
        "split_horizontal" => crate::app::SplitHorizontal, TERM, plat("cmd-shift-d", "ctrl-shift-d"), true;
        // ⌘W closes the focused pane, or the tab when it is the last one.
        // Empty on other platforms: Ctrl+W is 0x17 (delete word) and must
        // reach the shell.
        "close_pane" => crate::app::ClosePane, TERM, plat("cmd-w", ""), true;
    );

    // ---- Blocks Mode shortcuts (configurable, locally matched in Blocks composer) ----
    list.extend([
        blocks_entry(
            "blocks_complete",
            "window.settings.blocks.shortcut_complete",
            "tab",
        ),
        blocks_entry(
            "blocks_select_prev",
            "window.settings.blocks.shortcut_prev_block",
            "alt-up",
        ),
        blocks_entry(
            "blocks_select_next",
            "window.settings.blocks.shortcut_next_block",
            "alt-down",
        ),
        blocks_entry(
            "blocks_toggle_block",
            "window.settings.blocks.shortcut_toggle_block",
            "alt-enter",
        ),
        blocks_entry(
            "blocks_rerun_block",
            "window.settings.blocks.shortcut_rerun_block",
            "alt-r",
        ),
        blocks_entry(
            "blocks_copy_block",
            "window.settings.blocks.shortcut_copy_block",
            "alt-c",
        ),
        blocks_entry(
            "blocks_clear",
            "window.settings.blocks.shortcut_clear",
            "ctrl-l",
        ),
    ]);
    list
}

/// Pre-resolved Blocks Mode shortcuts parsed into [`gpui::Keystroke`]s so
/// `capture_key_down` can match them in O(1) without locking config on every key.
#[derive(Clone, Debug)]
pub struct BlocksKeybinds {
    pub complete: Option<gpui::Keystroke>,
    pub select_prev: Option<gpui::Keystroke>,
    pub select_next: Option<gpui::Keystroke>,
    pub toggle_block: Option<gpui::Keystroke>,
    pub rerun_block: Option<gpui::Keystroke>,
    pub copy_block: Option<gpui::Keystroke>,
    pub clear: Option<gpui::Keystroke>,
}

impl BlocksKeybinds {
    /// True when the completion shortcut is bound to plain `tab` (used to decide
    /// whether `Textarea`'s `IndentInline` action should trigger completion).
    pub fn complete_is_plain_tab(&self) -> bool {
        self.complete.as_ref().is_some_and(|ks| {
            ks.key.as_str() == "tab"
                && !ks.modifiers.control
                && !ks.modifiers.alt
                && !ks.modifiers.shift
                && !ks.modifiers.platform
                && !ks.modifiers.function
        })
    }

    /// True when `event_ks` matches the optional parsed binding `target`.
    pub fn matches(target: &Option<gpui::Keystroke>, event_ks: &gpui::Keystroke) -> bool {
        let Some(t) = target else {
            return false;
        };
        t.key.eq_ignore_ascii_case(&event_ks.key)
            && t.modifiers.control == event_ks.modifiers.control
            && t.modifiers.alt == event_ks.modifiers.alt
            && t.modifiers.shift == event_ks.modifiers.shift
            && t.modifiers.platform == event_ks.modifiers.platform
            && t.modifiers.function == event_ks.modifiers.function
    }
}

/// Resolve the current user-configured Blocks Mode keybinds in a single
/// zero-copy config read.
pub fn resolve_blocks_keybinds() -> BlocksKeybinds {
    let parse_one = |bindings: &BTreeMap<String, String>, id: &str, default: &str| {
        let raw = match bindings.get(id) {
            Some(v) => v.as_str(),
            None => default,
        };
        if raw.is_empty() {
            None
        } else {
            parse_keystroke(raw).ok()
        }
    };
    config::with(|cfg| {
        let b = &cfg.keybinds.bindings;
        BlocksKeybinds {
            complete: parse_one(b, "blocks_complete", "tab"),
            select_prev: parse_one(b, "blocks_select_prev", "alt-up"),
            select_next: parse_one(b, "blocks_select_next", "alt-down"),
            toggle_block: parse_one(b, "blocks_toggle_block", "alt-enter"),
            rerun_block: parse_one(b, "blocks_rerun_block", "alt-r"),
            copy_block: parse_one(b, "blocks_copy_block", "alt-c"),
            clear: parse_one(b, "blocks_clear", "ctrl-l"),
        }
    })
}

// ---------------------------------------------------------------------------
// Resolution + registration
// ---------------------------------------------------------------------------

/// Resolve the keystroke for a catalog entry, checking config overrides
/// first, then falling back to the default. An explicit empty override (`""`)
/// disables the binding instead of falling back to the default.
pub fn resolve_keystroke(entry: &CatalogEntry) -> String {
    let cfg = config::snapshot();
    match cfg.keybinds.get(entry.action_id) {
        Some(override_ks) => override_ks.to_string(),
        None => entry.default_keystroke.to_string(),
    }
}

/// Resolve all catalog entries into (entry, keystroke) pairs.
pub fn resolve_all() -> Vec<ResolvedBinding> {
    catalog()
        .into_iter()
        .map(|entry| ResolvedBinding {
            keystroke: resolve_keystroke(&entry),
            entry,
        })
        .collect()
}

/// Clear all existing key bindings and re-register every catalog entry
/// from the current config. Call this at startup and whenever the user
/// changes a keybind in Settings.
pub fn apply_bindings(cx: &mut App) {
    cx.clear_key_bindings();
    let bindings: Vec<KeyBinding> = resolve_all()
        .into_iter()
        .filter(|rb| !rb.keystroke.is_empty())
        .filter_map(|rb| (rb.entry.build)(&rb.keystroke, cx))
        .collect();
    cx.bind_keys(bindings);
}

/// Persist a keybind override to config and re-apply all bindings.
/// An empty `keystroke` string disables the binding.
pub fn set_binding(action_id: &str, keystroke: &str, cx: &mut App) {
    let _ = config::update(|cfg| {
        cfg.keybinds.set(action_id, keystroke);
    });
    apply_bindings(cx);
}

/// Reset a single binding to its default.
pub fn reset_binding(action_id: &str, cx: &mut App) {
    let _ = config::update(|cfg| {
        cfg.keybinds.bindings.remove(action_id);
    });
    apply_bindings(cx);
}

/// Reset all bindings to their defaults.
pub fn reset_all_bindings(cx: &mut App) {
    let _ = config::update(|cfg| {
        cfg.keybinds = Default::default();
    });
    apply_bindings(cx);
}

/// Collect all bindings as a map of action_id → keystroke, for display.
pub fn bindings_map() -> BTreeMap<String, String> {
    resolve_all()
        .into_iter()
        .map(|rb| (rb.entry.action_id.to_string(), rb.keystroke))
        .collect()
}

// ---------------------------------------------------------------------------
// Keystroke recording (used by the Settings → Keybinds tab)
// ---------------------------------------------------------------------------

/// Parse a dynamically constructed keystroke string using the current host OS.
pub fn parse_keystroke(
    source: &str,
) -> std::result::Result<gpui::Keystroke, gpui::InvalidKeystrokeError> {
    let os = if cfg!(target_os = "macos") {
        OperatingSystem::Mac
    } else if cfg!(target_os = "windows") {
        OperatingSystem::Windows
    } else if cfg!(target_os = "freebsd") {
        OperatingSystem::FreeBsd
    } else {
        OperatingSystem::Linux
    };
    gpui::Keystroke::parse_with_os(source, os)
}

/// Convert a `KeyDownEvent` into the dash-joined keystroke string format
/// used by `KeyBinding::new` (e.g. `"cmd-shift-k"`).
///
/// Returns `None` for plain printable keys without modifiers (those are
/// not useful as app-level keybinds) and for keys whose resulting string
/// fails `Keystroke::parse` validation.
pub fn normalize_recorded_keystroke(event: &gpui::KeyDownEvent) -> Option<String> {
    let key = event.keystroke.key.trim();
    if key.is_empty() {
        return None;
    }

    let mut parts = Vec::new();
    if event.keystroke.modifiers.control {
        parts.push("ctrl");
    }
    if event.keystroke.modifiers.alt {
        parts.push("alt");
    }
    if event.keystroke.modifiers.shift {
        parts.push("shift");
    }
    if event.keystroke.modifiers.platform {
        parts.push("cmd");
    }
    if event.keystroke.modifiers.function {
        parts.push("fn");
    }

    // Bare printable chars (no modifiers) are not useful as app-level
    // keybinds — skip them.
    if parts.is_empty() {
        match key {
            "escape" | "enter" | "tab" | "backspace" | "delete" | "home" | "end" | "pageup"
            | "pagedown" | "up" | "down" | "left" | "right" => {}
            _ => return None,
        }
    }

    parts.push(key);
    let keystroke = parts.join("-");
    parse_keystroke(&keystroke).ok().map(|_| keystroke)
}

/// Check if a keystroke conflicts with any other action's binding in an
/// overlapping scope (`General` conflicts with `General` and `Blocks` except
/// non-configurable terminal tab bindings; `Blocks` conflicts with `Blocks` and
/// app-level `General` shortcuts).
/// Returns `Some((action_id, label_key))` if there is a conflict.
pub fn find_conflict(current_action_id: &str, new_keystroke: &str) -> Option<(String, String)> {
    let all = resolve_all();
    let current_cat = all
        .iter()
        .find(|rb| rb.entry.action_id == current_action_id)
        .map(|rb| rb.entry.category)
        .unwrap_or(KeybindCategory::General);

    for rb in &all {
        if rb.entry.action_id == current_action_id {
            continue;
        }
        // `terminal_tab` / `terminal_shift_tab` are classic PTY-only Tab
        // bindings and never collide with Blocks composer shortcuts.
        if current_cat == KeybindCategory::Blocks
            && matches!(rb.entry.action_id, "terminal_tab" | "terminal_shift_tab")
        {
            continue;
        }
        if !rb.keystroke.is_empty() && rb.keystroke == new_keystroke {
            return Some((
                rb.entry.action_id.to_string(),
                rb.entry.label_key.to_string(),
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_catalog_context_predicates_parse_cleanly() {
        for entry in catalog() {
            if let Some(ctx) = entry.context {
                assert!(
                    KeyBindingContextPredicate::parse(ctx).is_ok(),
                    "invalid context predicate {:?} on {}",
                    ctx,
                    entry.action_id
                );
            }
        }
    }
}
