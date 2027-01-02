//! Unified resolver for bundled open-source multicolor SVG icons:
//!
//! - **File types** (`assets/icons/file-types/*.svg`) — Material Icon Theme (MIT)
//! - **AI models & providers** (`assets/icons/ai/*.svg`) — Lobe Icons (MIT)
//! - **OS & Linux distributions** (`assets/icons/os/*.svg`) — Simple Icons (CC0) & Devicon (MIT)
//!
//! Because GPUI's `svg()` element renders into a monochrome alpha atlas tinted
//! by `text_color`, multicolor brand/file/OS SVGs are rendered via `img(path)`
//! (which rasterizes embedded SVGs in full RGBA via `resvg` and caches the GPU
//! texture). All bundled multicolor SVGs are normalized to `64×64` for crisp
//! Retina downsampling.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use gpui::*;
use parking_lot::RwLock;

/// Process-wide singleton cache of rasterized multicolor SVG icons.
///
/// Each bundled SVG path is read from `AssetSource` and rasterized via `resvg`
/// **at most once** per process — even when dozens of SFTP rows, tabs, or
/// dropdown entries request the same icon simultaneously on the same frame.
/// Every subsequent render returns an `Arc::clone` of the exact same
/// `RenderImage` (same `ImageId`), so GPUI's GPU texture atlas uploads it once.
static ICON_RENDER_CACHE: LazyLock<RwLock<HashMap<&'static str, Arc<RenderImage>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Load (or fetch from the singleton cache) a rasterized `Arc<RenderImage>`
/// for an embedded multicolor SVG icon path.
pub fn load_color_icon(path: &'static str, cx: &App) -> Result<Arc<RenderImage>, ImageCacheError> {
    if let Some(cached) = ICON_RENDER_CACHE.read().get(path) {
        return Ok(Arc::clone(cached));
    }
    let mut cache = ICON_RENDER_CACHE.write();
    // Double-check after acquiring the write lock so concurrent callers never
    // rasterize the same SVG twice.
    if let Some(cached) = cache.get(path) {
        return Ok(Arc::clone(cached));
    }
    let bytes = cx
        .asset_source()
        .load(path)
        .ok()
        .flatten()
        .ok_or_else(|| ImageCacheError::Asset(format!("Embedded icon not found: {path}").into()))?;
    let rendered = cx.svg_renderer().render_single_frame(&bytes, 1.0)?;
    cache.insert(path, Arc::clone(&rendered));
    Ok(rendered)
}

/// Render an embedded multicolor SVG icon at `size` (`px`) backed by the
/// process-wide [`ICON_RENDER_CACHE`] singleton, preserving embedded colors
/// cleanly on HiDPI displays with zero duplicate decodes.
pub fn color_icon(path: &'static str, size: Pixels) -> Img {
    img(move |_window: &mut Window, cx: &mut App| Some(load_color_icon(path, cx)))
        .size(size)
        .flex_shrink_0()
}

// ---------------------------------------------------------------------------
// File-type icons (SFTP & file rows)
// ---------------------------------------------------------------------------

/// Resolve a Material Icon Theme file-type SVG asset path for a file or folder name.
pub fn file_type_icon(name: &str, is_dir: bool) -> &'static str {
    if is_dir {
        return "icons/file-types/folder.svg";
    }
    let lower = name.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(lower.as_str());

    // 1. Exact well-known filenames
    match base {
        "cargo.toml" | "cargo.lock" => return "icons/file-types/cargo.svg",
        "package.json" | ".nvmrc" | ".node-version" => return "icons/file-types/nodejs.svg",
        "package-lock.json" | ".npmrc" | ".npmignore" => return "icons/file-types/npm.svg",
        "pnpm-lock.yaml" | "pnpm-workspace.yaml" | ".pnpmfile.cjs" => {
            return "icons/file-types/pnpm.svg";
        }
        "yarn.lock" | ".yarnrc" | ".yarnrc.yml" => return "icons/file-types/yarn.svg",
        "bun.lock" | "bun.lockb" | "bunfig.toml" => return "icons/file-types/bun.svg",
        "tsconfig.json" | "jsconfig.json" => return "icons/file-types/tsconfig.svg",
        ".editorconfig" => return "icons/file-types/editorconfig.svg",
        ".eslintignore" => return "icons/file-types/eslint.svg",
        ".prettierignore" => return "icons/file-types/prettier.svg",
        "dockerfile" | "containerfile" | ".dockerignore" | "docker-compose.yml"
        | "docker-compose.yaml" | "compose.yml" | "compose.yaml" => {
            return "icons/file-types/docker.svg";
        }
        "makefile" | "gnumakefile" | "justfile" => return "icons/file-types/makefile.svg",
        "cmakelists.txt" => return "icons/file-types/cmake.svg",
        "nginx.conf" => return "icons/file-types/nginx.svg",
        "readme" | "readme.md" | "readme.txt" | "readme.rst" => {
            return "icons/file-types/readme.svg";
        }
        "changelog" | "changelog.md" | "changelog.txt" | "changelog.rst" => {
            return "icons/file-types/changelog.svg";
        }
        "license" | "license.md" | "license.txt" | "copying" | "notice" => {
            return "icons/file-types/license.svg";
        }
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitconfig" | ".gitkeep" => {
            return "icons/file-types/git.svg";
        }
        ".bashrc" | ".bash_profile" | ".zshrc" | ".zprofile" | ".profile" | ".zshenv" => {
            return "icons/file-types/bash.svg";
        }
        "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa" | "authorized_keys" | "known_hosts" => {
            return "icons/file-types/key.svg";
        }
        "poetry.lock" | "composer.lock" | "gemfile.lock" | "flake.lock" => {
            return "icons/file-types/lock.svg";
        }
        "gemfile" | "rakefile" => return "icons/file-types/ruby.svg",
        "go.mod" | "go.sum" => return "icons/file-types/go.svg",
        "build.gradle" | "settings.gradle" | "gradlew" => return "icons/file-types/gradle.svg",
        _ => {}
    }

    // Prefix / compound checks
    if base == ".env" || base.starts_with(".env.") || base.ends_with(".env") {
        return "icons/file-types/env.svg";
    }
    if base.starts_with("tsconfig.") && base.ends_with(".json") {
        return "icons/file-types/tsconfig.svg";
    }
    if base.starts_with("eslint.config.") || base.starts_with(".eslintrc") {
        return "icons/file-types/eslint.svg";
    }
    if base.starts_with("prettier.config.") || base.starts_with(".prettierrc") {
        return "icons/file-types/prettier.svg";
    }
    if base.starts_with("vite.config.") || base.starts_with("vitest.config.") {
        return "icons/file-types/vite.svg";
    }
    if base.starts_with("tailwind.config.") {
        return "icons/file-types/tailwindcss.svg";
    }
    if base.starts_with("dockerfile.") || base.ends_with(".dockerfile") {
        return "icons/file-types/docker.svg";
    }
    if base.ends_with(".tar.gz")
        || base.ends_with(".tar.bz2")
        || base.ends_with(".tar.xz")
        || base.ends_with(".tar.zst")
    {
        return "icons/file-types/zip.svg";
    }
    if base.ends_with(".nginx.conf") || base.contains("nginx") && base.ends_with(".conf") {
        return "icons/file-types/nginx.svg";
    }

    // 2. Extension matching
    let ext = base.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        // Systems & compiled languages
        "rs" => "icons/file-types/rust.svg",
        "go" => "icons/file-types/go.svg",
        "c" | "h" => "icons/file-types/c.svg",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "inl" => "icons/file-types/cpp.svg",
        "cs" | "csx" => "icons/file-types/csharp.svg",
        "zig" => "icons/file-types/zig.svg",
        "swift" => "icons/file-types/swift.svg",
        "java" | "jar" | "class" => "icons/file-types/java.svg",
        "kt" | "kts" => "icons/file-types/kotlin.svg",
        "scala" | "sc" => "icons/file-types/scala.svg",
        "groovy" | "gvy" => "icons/file-types/groovy.svg",
        "gradle" => "icons/file-types/gradle.svg",
        "wasm" | "wat" => "icons/file-types/wasm.svg",

        // Web & scripting
        "js" | "mjs" | "cjs" => "icons/file-types/javascript.svg",
        "jsx" => "icons/file-types/javascript-react.svg",
        "ts" | "mts" | "cts" => "icons/file-types/typescript.svg",
        "tsx" => "icons/file-types/typescript-react.svg",
        "php" | "phtml" => "icons/file-types/php.svg",
        "py" | "pyw" | "pyi" | "ipynb" => "icons/file-types/python.svg",
        "rb" | "erb" | "gemspec" => "icons/file-types/ruby.svg",
        "pl" | "pm" => "icons/file-types/perl.svg",
        "lua" => "icons/file-types/lua.svg",
        "r" | "rmd" => "icons/file-types/r.svg",
        "dart" => "icons/file-types/dart.svg",
        "ex" | "exs" => "icons/file-types/elixir.svg",
        "hs" | "lhs" => "icons/file-types/haskell.svg",
        "clj" | "cljs" | "cljc" | "edn" => "icons/file-types/clojure.svg",
        "vue" => "icons/file-types/vue.svg",
        "svelte" => "icons/file-types/svelte.svg",
        "html" | "htm" | "xhtml" => "icons/file-types/html.svg",
        "css" => "icons/file-types/css.svg",
        "scss" | "sass" | "less" | "styl" => "icons/file-types/sass.svg",

        // Shell & automation
        "sh" | "bash" | "zsh" | "fish" | "ksh" | "csh" => "icons/file-types/bash.svg",
        "ps1" | "psm1" | "psd1" => "icons/file-types/powershell.svg",
        "bat" | "cmd" => "icons/file-types/batch.svg",
        "nix" => "icons/file-types/nix.svg",
        "tf" | "tfvars" | "hcl" => "icons/file-types/terraform.svg",
        "cmake" => "icons/file-types/cmake.svg",
        "mk" => "icons/file-types/makefile.svg",

        // Config, data & docs
        "toml" => "icons/file-types/toml.svg",
        "yaml" | "yml" => "icons/file-types/yaml.svg",
        "json" | "jsonc" | "json5" | "jsonl" | "ndjson" => "icons/file-types/json.svg",
        "xml" | "plist" | "xsl" | "xslt" | "xsd" => "icons/file-types/xml.svg",
        "conf" | "cfg" | "ini" | "cnf" | "properties" | "prop" | "service" | "socket"
        | "timer" | "target" | "mount" | "rc" | "editorconfig" => "icons/file-types/config.svg",
        "env" => "icons/file-types/env.svg",
        "md" | "markdown" | "mdx" | "rst" => "icons/file-types/markdown.svg",
        "txt" | "text" => "icons/file-types/text.svg",
        "log" => "icons/file-types/log.svg",
        "csv" | "tsv" => "icons/file-types/csv.svg",
        "sql" | "sqlite" | "sqlite3" | "db" | "db3" | "mdb" => "icons/file-types/database.svg",
        "graphql" | "gql" => "icons/file-types/graphql.svg",
        "proto" => "icons/file-types/proto.svg",
        "prisma" => "icons/file-types/prisma.svg",
        "lock" => "icons/file-types/lock.svg",

        // Security & certs
        "key" | "pem" | "pub" | "ppk" | "p12" | "pfx" | "jks" => "icons/file-types/key.svg",
        "crt" | "cer" | "csr" | "der" | "ca-bundle" => "icons/file-types/certificate.svg",

        // Archives
        "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "lz4" | "7z" | "rar" | "deb"
        | "rpm" | "dmg" | "pkg" | "iso" | "apk" => "icons/file-types/zip.svg",

        // Media & fonts
        "svg" => "icons/file-types/svg.svg",
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "icns" | "tiff" | "tif"
        | "avif" | "heic" | "heif" => "icons/file-types/image.svg",
        "pdf" => "icons/file-types/pdf.svg",
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "wmv" | "m4v" => {
            "icons/file-types/video.svg"
        }
        "mp3" | "wav" | "flac" | "ogg" | "opus" | "aac" | "m4a" | "wma" => {
            "icons/file-types/audio.svg"
        }
        "ttf" | "otf" | "woff" | "woff2" | "eot" => "icons/file-types/font.svg",

        // Binaries
        "exe" | "dll" | "so" | "dylib" | "bin" | "elf" | "o" | "a" | "lib" | "appimage" => {
            "icons/file-types/binary.svg"
        }

        _ => "icons/file-types/file.svg",
    }
}

// ---------------------------------------------------------------------------
// AI model & provider icons (Lobe Icons)
// ---------------------------------------------------------------------------

/// Resolve a bundled Lobe Icons SVG path for an AI model / provider entry.
/// Model family takes precedence (so `openrouter` serving `deepseek/deepseek-r1`
/// or `opencode` serving `claude-sonnet-4` displays the model's real logo),
/// falling back to provider name/type/URL.
pub fn ai_model_icon(
    model: &str,
    provider_name: &str,
    provider_type: &str,
    base_url: &str,
) -> Option<&'static str> {
    let m = model.to_ascii_lowercase();
    if let Some(icon) = match_ai_token(&m) {
        return Some(icon);
    }
    let pname = provider_name.to_ascii_lowercase();
    if let Some(icon) = match_ai_token(&pname) {
        return Some(icon);
    }
    let url = base_url.to_ascii_lowercase();
    if let Some(icon) = match_ai_token(&url) {
        return Some(icon);
    }
    let ptype = provider_type.to_ascii_lowercase();
    match_ai_token(&ptype)
}

fn match_ai_token(s: &str) -> Option<&'static str> {
    if s.is_empty() {
        return None;
    }
    if s.contains("deepseek") {
        Some("icons/ai/deepseek.svg")
    } else if s.contains("claude") {
        Some("icons/ai/claude.svg")
    } else if s.contains("anthropic") {
        Some("icons/ai/anthropic.svg")
    } else if s.contains("gemini") || s.contains("gemma") || s.contains("google") {
        Some("icons/ai/gemini.svg")
    } else if s.contains("qwen") || s.contains("qwq") || s.contains("dashscope") {
        Some("icons/ai/qwen.svg")
    } else if s.contains("kimi") {
        Some("icons/ai/kimi.svg")
    } else if s.contains("moonshot") {
        Some("icons/ai/moonshot.svg")
    } else if s.contains("glm") || s.contains("zhipu") || s.contains("bigmodel") {
        Some("icons/ai/zhipu.svg")
    } else if s.contains("minimax") || s.contains("abab") {
        Some("icons/ai/minimax.svg")
    } else if s.contains("doubao") || s.contains("seed-") {
        Some("icons/ai/doubao.svg")
    } else if s.contains("volcengine") || s.contains("ark.cn") {
        Some("icons/ai/volcengine.svg")
    } else if s.contains("grok") {
        Some("icons/ai/grok.svg")
    } else if s.contains("x.ai") || s.contains("xai") {
        Some("icons/ai/xai.svg")
    } else if s.contains("mistral")
        || s.contains("mixtral")
        || s.contains("codestral")
        || s.contains("pixtral")
        || s.contains("ministral")
    {
        Some("icons/ai/mistral.svg")
    } else if s.contains("llama") || s.contains("meta-") || s.contains("meta/") {
        Some("icons/ai/meta.svg")
    } else if s.contains("gpt")
        || s.contains("chatgpt")
        || s.contains("openai")
        || s.starts_with("o1")
        || s.starts_with("o3")
        || s.starts_with("o4")
        || s.contains("/o1")
        || s.contains("/o3")
        || s.contains("/o4")
        || s.contains("codex")
    {
        Some("icons/ai/openai.svg")
    } else if s.contains("ollama") {
        Some("icons/ai/ollama.svg")
    } else if s.contains("openrouter") {
        Some("icons/ai/openrouter.svg")
    } else if s.contains("siliconflow") || s.contains("siliconcloud") {
        Some("icons/ai/siliconcloud.svg")
    } else if s.contains("groq") {
        Some("icons/ai/groq.svg")
    } else if s.contains("fireworks") {
        Some("icons/ai/fireworks.svg")
    } else if s.contains("perplexity") || s.contains("sonar") {
        Some("icons/ai/perplexity.svg")
    } else if s.contains("cohere") || s.contains("command-r") {
        Some("icons/ai/cohere.svg")
    } else if s.contains("nvidia") || s.contains("nemotron") {
        Some("icons/ai/nvidia.svg")
    } else if s.contains("huggingface") {
        Some("icons/ai/huggingface.svg")
    } else if s.contains("bedrock") {
        Some("icons/ai/bedrock.svg")
    } else if s.contains("vertex") {
        Some("icons/ai/vertexai.svg")
    } else if s.contains("azure") {
        Some("icons/ai/azure.svg")
    } else if s.contains("copilot") {
        Some("icons/ai/githubcopilot.svg")
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// OS & Linux distribution icons (Simple Icons / Devicon)
// ---------------------------------------------------------------------------

/// Resolve a bundled OS / Linux distribution SVG asset path from a canonical
/// `os_id` slug (produced by `crabport_terminal::terminal::detect_os_id_from_probe`
/// or `detect_local_os_id`).
pub fn os_icon(os_id: &str) -> Option<&'static str> {
    match os_id.to_ascii_lowercase().as_str() {
        "ubuntu" => Some("icons/os/ubuntu.svg"),
        "debian" => Some("icons/os/debian.svg"),
        "centos" => Some("icons/os/centos.svg"),
        "rockylinux" | "rocky" => Some("icons/os/rockylinux.svg"),
        "almalinux" | "alma" => Some("icons/os/almalinux.svg"),
        "fedora" => Some("icons/os/fedora.svg"),
        "archlinux" | "arch" => Some("icons/os/archlinux.svg"),
        "alpinelinux" | "alpine" => Some("icons/os/alpinelinux.svg"),
        "redhat" | "rhel" => Some("icons/os/redhat.svg"),
        "opensuse" | "suse" | "sles" => Some("icons/os/opensuse.svg"),
        "kalilinux" | "kali" => Some("icons/os/kalilinux.svg"),
        "nixos" => Some("icons/os/nixos.svg"),
        "freebsd" => Some("icons/os/freebsd.svg"),
        "openbsd" => Some("icons/os/openbsd.svg"),
        "macos" | "darwin" | "apple" => Some("icons/os/macos.svg"),
        "windows" | "win32" | "win" => Some("icons/os/windows.svg"),
        "openwrt" | "immortalwrt" => Some("icons/os/openwrt.svg"),
        "raspberrypi" | "raspbian" => Some("icons/os/raspberrypi.svg"),
        "manjaro" => Some("icons/os/manjaro.svg"),
        "linuxmint" | "mint" => Some("icons/os/linuxmint.svg"),
        "gentoo" => Some("icons/os/gentoo.svg"),
        "oracle" | "ol" => Some("icons/os/oracle.svg"),
        "amazon" | "amzn" => Some("icons/os/amazon.svg"),
        "linux" => Some("icons/os/linux.svg"),
        _ => None,
    }
}

/// Resolve the primary brand color (24-bit RGB hex) for a canonical OS /
/// Linux distribution slug, used to tint Home session card glow & icon halos
/// to match each host's OS icon.
pub fn os_brand_color(os_id: &str) -> Option<u32> {
    match os_id.to_ascii_lowercase().as_str() {
        "ubuntu" => Some(0xE95420),
        "debian" => Some(0xD70A53),
        "centos" => Some(0x932279),
        "rockylinux" | "rocky" => Some(0x10B981),
        "almalinux" | "alma" => Some(0x38BDF8),
        "fedora" => Some(0x51A2DA),
        "archlinux" | "arch" => Some(0x1793D1),
        "alpinelinux" | "alpine" => Some(0x1D7FA8),
        "redhat" | "rhel" => Some(0xEE0000),
        "opensuse" | "suse" | "sles" => Some(0x73BA25),
        "kalilinux" | "kali" => Some(0x557C94),
        "nixos" => Some(0x5277C3),
        "freebsd" => Some(0xEB2B28),
        "openbsd" => Some(0xF2CA30),
        "macos" | "darwin" | "apple" => Some(0xB4BCC8),
        "windows" | "win32" | "win" => Some(0x0078D4),
        "openwrt" | "immortalwrt" => Some(0x00B5E2),
        "raspberrypi" | "raspbian" => Some(0xC51A4A),
        "manjaro" => Some(0x35BF5C),
        "linuxmint" | "mint" => Some(0x87CF3E),
        "gentoo" => Some(0x7B68EE),
        "oracle" | "ol" => Some(0xF80000),
        "amazon" | "amzn" => Some(0xFF9900),
        "linux" => Some(0xFCC624),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{ai_model_icon, file_type_icon, os_brand_color, os_icon};

    #[test]
    fn resolves_common_file_types_and_exact_filenames() {
        assert_eq!(file_type_icon("main.rs", false), "icons/file-types/rust.svg");
        assert_eq!(file_type_icon("Cargo.toml", false), "icons/file-types/cargo.svg");
        assert_eq!(file_type_icon("app.tsx", false), "icons/file-types/typescript-react.svg");
        assert_eq!(file_type_icon("index.js", false), "icons/file-types/javascript.svg");
        assert_eq!(file_type_icon("index.php", false), "icons/file-types/php.svg");
        assert_eq!(file_type_icon("nginx.conf", false), "icons/file-types/nginx.svg");
        assert_eq!(file_type_icon("sshd_config.conf", false), "icons/file-types/config.svg");
        assert_eq!(file_type_icon("Dockerfile", false), "icons/file-types/docker.svg");
        assert_eq!(file_type_icon(".env.production", false), "icons/file-types/env.svg");
        assert_eq!(file_type_icon("backup.tar.gz", false), "icons/file-types/zip.svg");
        assert_eq!(file_type_icon("CHANGELOG.md", false), "icons/file-types/changelog.svg");
        assert_eq!(file_type_icon(".editorconfig", false), "icons/file-types/editorconfig.svg");
        assert_eq!(file_type_icon("pnpm-lock.yaml", false), "icons/file-types/pnpm.svg");
        assert_eq!(file_type_icon("eslint.config.js", false), "icons/file-types/eslint.svg");
        assert_eq!(file_type_icon("package.json", false), "icons/file-types/nodejs.svg");
        assert_eq!(file_type_icon("tsconfig.app.json", false), "icons/file-types/tsconfig.svg");
        assert_eq!(file_type_icon("vite.config.ts", false), "icons/file-types/vite.svg");
        assert_eq!(file_type_icon("src", true), "icons/file-types/folder.svg");
        assert_eq!(file_type_icon("unknown_blob", false), "icons/file-types/file.svg");
    }

    #[test]
    fn resolves_ai_model_icons_by_model_then_provider() {
        assert_eq!(
            ai_model_icon("deepseek-flash", "OpenCode", "openai", ""),
            Some("icons/ai/deepseek.svg")
        );
        assert_eq!(
            ai_model_icon("claude-sonnet-4-5", "Anthropic", "anthropic", ""),
            Some("icons/ai/claude.svg")
        );
        assert_eq!(
            ai_model_icon("gpt-4o", "OpenAI", "openai", ""),
            Some("icons/ai/openai.svg")
        );
        assert_eq!(
            ai_model_icon("gemini-2.5-pro", "Google", "openai", ""),
            Some("icons/ai/gemini.svg")
        );
        assert_eq!(
            ai_model_icon("qwen3-coder", "DashScope", "openai", ""),
            Some("icons/ai/qwen.svg")
        );
        assert_eq!(
            ai_model_icon("custom-model", "OpenRouter", "openai", "https://openrouter.ai/api/v1"),
            Some("icons/ai/openrouter.svg")
        );
    }

    #[test]
    fn resolves_os_icons() {
        assert_eq!(os_icon("ubuntu"), Some("icons/os/ubuntu.svg"));
        assert_eq!(os_icon("debian"), Some("icons/os/debian.svg"));
        assert_eq!(os_icon("alpinelinux"), Some("icons/os/alpinelinux.svg"));
        assert_eq!(os_icon("macos"), Some("icons/os/macos.svg"));
        assert_eq!(os_icon("windows"), Some("icons/os/windows.svg"));
        assert_eq!(os_icon("openwrt"), Some("icons/os/openwrt.svg"));
        assert_eq!(os_icon("unknown-os"), None);
        assert_eq!(os_brand_color("ubuntu"), Some(0xE95420));
        assert_eq!(os_brand_color("debian"), Some(0xD70A53));
        assert_eq!(os_brand_color("unknown-os"), None);
    }
}
