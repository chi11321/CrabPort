//! Unified clipboard paste helpers for file paths and reserved image-as-path
//! attachment hooks across all CrabPort inputs, terminals, and the AI panel.
//!
//! ## Why a dedicated helper instead of `ClipboardItem::text()`?
//!
//! On macOS, copying a file in Finder puts **both** `NSFilenamesPboardType`
//! (`ClipboardEntry::ExternalPaths`) and `public.utf8-plain-text` (containing
//! only the file's basename!) onto the pasteboard. GPUI's default
//! `ClipboardItem::text()` checks `ClipboardEntry::String` first and returns
//! just `"foo.png"` instead of `"/Users/name/Desktop/foo.png"`, and when
//! multiple files are copied without a string entry it concatenates paths with
//! no separator.
//!
//! This module inspects `ClipboardEntry::ExternalPaths` **before** plain
//! strings so pasting copied files always inserts their full filesystem paths
//! (shell-quoted for terminals/Blocks, clean paths for UI inputs and AI chat),
//! while also reserving [`ImagePastePathResolver`] +
//! [`save_clipboard_image_to_temp_path`] so pasted clipboard images can be
//! materialized as local paths for the AI assistant to inspect.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{
    App, ClipboardEntry, ClipboardItem, Entity, EntityInputHandler, Image, ImageFormat, Window,
};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};

/// Target context controlling how pasted file paths and images are formatted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteContext {
    /// Standard single-line UI input (SFTP path bar, search, forms, etc.).
    SingleLineInput,
    /// Multi-line UI input (snippets, notes, etc.).
    MultiLineInput,
    /// Classic PTY terminal or Blocks command composer (shell-quotes paths
    /// containing spaces or shell metacharacters).
    Shell,
    /// AI assistant chat composer (file paths + reserved image-as-path hook).
    AiChat,
}

/// Decoded clipboard payload prioritized for CrabPort paste handling.
#[derive(Clone, Debug)]
pub enum ClipboardPastePayload {
    /// One or more filesystem paths copied from Finder / Explorer / file manager.
    FilePaths(Vec<PathBuf>),
    /// A raster image copied to the clipboard (screenshot, browser copy-image).
    Image(Image),
    /// Plain UTF-8 text.
    Text(String),
}

/// Reserved hook allowing a surface (most notably the AI assistant composer)
/// to convert a pasted [`gpui::Image`] into a local file path so the AI agent
/// can read or attach it.
///
/// Returning `Some(path)` inserts/attaches that path; returning `None` leaves
/// image paste unhandled (no-op).
pub type ImagePastePathResolver = Rc<dyn Fn(&Image, &mut Window, &mut App) -> Option<PathBuf>>;

/// Inspect a GPUI [`ClipboardItem`] in priority order:
/// 1. `ExternalPaths` (copied files/folders — checked before `String` because
///    macOS Finder also writes a basename-only string entry alongside paths)
/// 2. `String` (plain text)
/// 3. `Image` (raw clipboard image bytes)
pub fn extract_paste_payload(item: &ClipboardItem) -> Option<ClipboardPastePayload> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in item.entries() {
        if let ClipboardEntry::ExternalPaths(ext) = entry {
            paths.extend(ext.paths().iter().cloned());
        }
    }
    if !paths.is_empty() {
        return Some(ClipboardPastePayload::FilePaths(paths));
    }

    let mut text = String::new();
    for entry in item.entries() {
        if let ClipboardEntry::String(s) = entry {
            text.push_str(s.text());
        }
    }
    if !text.is_empty() {
        return Some(ClipboardPastePayload::Text(text));
    }

    for entry in item.entries() {
        if let ClipboardEntry::Image(img) = entry {
            return Some(ClipboardPastePayload::Image(img.clone()));
        }
    }

    None
}

/// Quote a single path for shell command lines when it contains whitespace or
/// shell metacharacters, leaving clean paths unquoted for readability.
pub fn shell_quote_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.is_empty() {
        return "''".to_string();
    }
    let needs_quote = raw.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '\'' | '"'
                    | '\\'
                    | '$'
                    | '`'
                    | '!'
                    | '&'
                    | '|'
                    | ';'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '*'
                    | '?'
                    | '#'
                    | '~'
                    | '='
                    | '%'
            )
    });
    if !needs_quote {
        return raw.into_owned();
    }
    #[cfg(windows)]
    {
        format!("\"{}\"", raw.replace('"', "\\\""))
    }
    #[cfg(not(windows))]
    {
        format!("'{}'", raw.replace('\'', "'\\''"))
    }
}

/// Format one or more filesystem paths into pasteable text for `context`.
pub fn format_paths_for_paste(paths: &[PathBuf], context: PasteContext) -> String {
    match context {
        PasteContext::Shell => paths
            .iter()
            .map(|p| shell_quote_path(p))
            .collect::<Vec<_>>()
            .join(" "),
        PasteContext::SingleLineInput => {
            if paths.len() == 1 {
                paths[0].to_string_lossy().into_owned()
            } else {
                paths
                    .iter()
                    .map(|p| shell_quote_path(p))
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        }
        PasteContext::MultiLineInput | PasteContext::AiChat => {
            if paths.len() == 1 {
                paths[0].to_string_lossy().into_owned()
            } else {
                paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
    }
}

/// Resolve the text to paste from `item` for `context`, optionally invoking a
/// reserved [`ImagePastePathResolver`] when the clipboard holds an image.
///
/// Returns `Some(text)` when `item` produced either file paths, a resolved
/// image path, or plain text.
pub fn resolve_clipboard_paste_text(
    item: &ClipboardItem,
    context: PasteContext,
    image_resolver: Option<&ImagePastePathResolver>,
    window: &mut Window,
    cx: &mut App,
) -> Option<String> {
    match extract_paste_payload(item)? {
        ClipboardPastePayload::FilePaths(paths) => Some(format_paths_for_paste(&paths, context)),
        ClipboardPastePayload::Image(img) => {
            let resolver = image_resolver?;
            let path = resolver(&img, window, cx)?;
            Some(format_paths_for_paste(&[path], context))
        }
        ClipboardPastePayload::Text(text) => Some(text),
    }
}

/// Resolve only non-text clipboard payloads (copied file paths or images via
/// `image_resolver`) for `Input::on_paste` / `Textarea::on_paste`.
///
/// Returning `None` lets `gpui-component` run its default plain-text paste
/// path untouched.
pub fn resolve_special_paste_text(
    item: &ClipboardItem,
    context: PasteContext,
    image_resolver: Option<&ImagePastePathResolver>,
    window: &mut Window,
    cx: &mut App,
) -> Option<String> {
    match extract_paste_payload(item)? {
        ClipboardPastePayload::FilePaths(paths) => Some(format_paths_for_paste(&paths, context)),
        ClipboardPastePayload::Image(img) => {
            let resolver = image_resolver?;
            let path = resolver(&img, window, cx)?;
            Some(format_paths_for_paste(&[path], context))
        }
        ClipboardPastePayload::Text(_) => None,
    }
}

/// Persist a clipboard [`gpui::Image`] into CrabPort's temporary pasted-images
/// directory and return its local path.
///
/// Reserved utility for the upcoming AI image-reading feature: wiring
/// `Rc::new(|img, _, _| save_clipboard_image_to_temp_path(img).ok())` as an
/// [`ImagePastePathResolver`] immediately turns clipboard screenshots into
/// readable file paths for the AI agent.
pub fn save_clipboard_image_to_temp_path(image: &Image) -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join("crabport-pasted-images");
    std::fs::create_dir_all(&dir)?;
    let ext = match image.format() {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Webp => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Svg => "svg",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Tiff => "tiff",
        ImageFormat::Ico => "ico",
        ImageFormat::Pnm => "pnm",
    };
    let path = dir.join(format!("clipboard-{:016x}.{ext}", image.id()));
    if !path.exists() {
        std::fs::write(&path, image.bytes())?;
    }
    Ok(path)
}

/// Attach CrabPort's file-path (and optional reserved image-path) paste
/// interception to any `gpui-component` single-line [`Input`].
pub fn attach_input_paste(
    input: Input,
    state: Entity<InputState>,
    context: PasteContext,
    image_resolver: Option<ImagePastePathResolver>,
) -> Input {
    input.on_paste(move |clipboard, window, cx| {
        let Some(text) =
            resolve_special_paste_text(clipboard, context, image_resolver.as_ref(), window, cx)
        else {
            return false;
        };
        state.update(cx, |s, cx| {
            s.replace_text_in_range(None, &text, window, cx);
        });
        true
    })
}

/// Callback invoked when file path(s) (or a resolved image path) are pasted
/// into a surface that renders attachments as interactive badges (e.g. AI panel).
pub type FilePasteHandler = Rc<dyn Fn(Vec<PathBuf>, &mut Window, &mut App)>;

/// Attach CrabPort's file-path (and optional reserved image-path) paste
/// interception to any `gpui-component` multi-line [`Textarea`].
pub fn attach_textarea_paste(
    textarea: Textarea,
    state: Entity<TextareaState>,
    context: PasteContext,
    image_resolver: Option<ImagePastePathResolver>,
) -> Textarea {
    attach_textarea_paste_with_files(textarea, state, context, image_resolver, None)
}

/// Like [`attach_textarea_paste`], but when `on_files` is `Some`, pasted
/// filesystem paths (and resolved clipboard images) are handed to `on_files`
/// instead of being inserted as raw text into `TextareaState`.
pub fn attach_textarea_paste_with_files(
    textarea: Textarea,
    state: Entity<TextareaState>,
    context: PasteContext,
    image_resolver: Option<ImagePastePathResolver>,
    on_files: Option<FilePasteHandler>,
) -> Textarea {
    textarea.on_paste(move |clipboard, window, cx| {
        if let Some(ref cb) = on_files {
            match extract_paste_payload(clipboard) {
                Some(ClipboardPastePayload::FilePaths(paths)) if !paths.is_empty() => {
                    cb(paths, window, cx);
                    return true;
                }
                Some(ClipboardPastePayload::Image(img)) => {
                    if let Some(resolver) = image_resolver.as_ref()
                        && let Some(path) = resolver(&img, window, cx)
                    {
                        cb(vec![path], window, cx);
                        return true;
                    }
                }
                _ => {}
            }
        }
        let Some(text) =
            resolve_special_paste_text(clipboard, context, image_resolver.as_ref(), window, cx)
        else {
            return false;
        };
        state.update(cx, |s, cx| {
            s.replace_text_in_range(None, &text, window, cx);
        });
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ClipboardString, ExternalPaths};

    #[test]
    fn external_paths_win_over_macos_finder_basename_string() {
        let paths =
            ExternalPaths(vec![PathBuf::from("/Users/weed/Desktop/screenshot.png")].into());
        let item = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(paths),
                ClipboardEntry::String(ClipboardString::new("screenshot.png".to_string())),
            ],
        };
        match extract_paste_payload(&item) {
            Some(ClipboardPastePayload::FilePaths(p)) => {
                assert_eq!(p, vec![PathBuf::from("/Users/weed/Desktop/screenshot.png")]);
            }
            other => panic!("expected FilePaths, got {other:?}"),
        }
    }

    #[test]
    fn shell_quote_path_only_quotes_special_chars() {
        assert_eq!(
            shell_quote_path(Path::new("/Users/weed/project/main.rs")),
            "/Users/weed/project/main.rs"
        );
        #[cfg(not(windows))]
        assert_eq!(
            shell_quote_path(Path::new("/Users/weed/My Folder/a'b.txt")),
            "'/Users/weed/My Folder/a'\\''b.txt'"
        );
    }

    #[test]
    fn format_paths_for_paste_formats_single_and_multi() {
        let single = vec![PathBuf::from("/Users/weed/My Docs/report.pdf")];
        assert_eq!(
            format_paths_for_paste(&single, PasteContext::SingleLineInput),
            "/Users/weed/My Docs/report.pdf"
        );
        assert_eq!(
            format_paths_for_paste(&single, PasteContext::AiChat),
            "/Users/weed/My Docs/report.pdf"
        );
        #[cfg(not(windows))]
        assert_eq!(
            format_paths_for_paste(&single, PasteContext::Shell),
            "'/Users/weed/My Docs/report.pdf'"
        );

        let multi = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")];
        assert_eq!(
            format_paths_for_paste(&multi, PasteContext::AiChat),
            "/tmp/a.txt\n/tmp/b.txt"
        );
        assert_eq!(
            format_paths_for_paste(&multi, PasteContext::Shell),
            "/tmp/a.txt /tmp/b.txt"
        );
    }
}
