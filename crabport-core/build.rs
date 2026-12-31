//! Build script for `crabport-core`: compresses each locale TOML file under
//! `../crabport-ui/i18n/` with raw DEFLATE (`flate2`, level 9) and emits
//! `$OUT_DIR/i18n_blobs.rs` so the runtime can lazily decompress only the
//! active locale (plus English fallback) instead of compiling giant proc-macro
//! lookup functions for every language in every crate.

use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use flate2::Compression;
use flate2::write::DeflateEncoder;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let i18n_dir = manifest_dir.join("../crabport-ui/i18n");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));

    println!("cargo:rerun-if-changed={}", i18n_dir.display());

    let mut entries: Vec<(String, PathBuf)> = fs::read_dir(&i18n_dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", i18n_dir.display()))
        .filter_map(|res| {
            let entry = res.ok()?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.to_string();
            Some((stem, path))
        })
        .collect();

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let fallback_idx = entries
        .iter()
        .position(|(code, _)| code == "en")
        .expect("crabport-ui/i18n/en.toml must exist as the fallback locale");

    let mut table_src = String::new();
    table_src.push_str("pub(crate) const LOCALES: &[(&str, &[u8])] = &[\n");

    for (code, path) in &entries {
        println!("cargo:rerun-if-changed={}", path.display());
        let raw = fs::read(path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
        encoder
            .write_all(&raw)
            .unwrap_or_else(|e| panic!("failed to compress {}: {e}", path.display()));
        let compressed = encoder
            .finish()
            .unwrap_or_else(|e| panic!("failed to finalize deflate for {}: {e}", path.display()));

        let blob_name = format!("i18n_{code}.deflate");
        let blob_path = out_dir.join(&blob_name);
        fs::write(&blob_path, &compressed)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", blob_path.display()));

        table_src.push_str(&format!(
            "    ({code:?}, include_bytes!(concat!(env!(\"OUT_DIR\"), \"/{blob_name}\"))),\n"
        ));
    }

    table_src.push_str("];\n");
    table_src.push_str(&format!(
        "pub(crate) const FALLBACK_IDX: usize = {fallback_idx};\n"
    ));

    let generated = out_dir.join("i18n_blobs.rs");
    fs::write(&generated, table_src)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", generated.display()));
}
