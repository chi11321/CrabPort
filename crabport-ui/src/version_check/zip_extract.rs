//! Minimal pure-Rust ZIP single-file extractor (Stored + Deflate) with CRC-32 verification.
//!
//! Used on Windows to unpack `CrabPort.exe` directly from the downloaded GitHub Release `.zip`
//! archive without shelling out to PowerShell or pulling in a full archive crate.

use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(target_os = "windows")]
use std::path::Path;

use flate2::Crc;
use flate2::read::DeflateDecoder;

const EOCD_SIG: u32 = 0x0605_4b50;
const CD_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;
const METHOD_STORED: u16 = 0;
const METHOD_DEFLATE: u16 = 8;

#[cfg(target_os = "windows")]
pub fn extract_file_from_zip(
    zip_path: &Path,
    target_filename: &str,
    dest: &mut std::fs::File,
) -> Result<u64, String> {
    let mut archive =
        std::fs::File::open(zip_path).map_err(|e| format!("failed to open zip: {e}"))?;
    extract_file_from_reader(&mut archive, target_filename, dest)
}

/// Locates `target_filename` (matching basename case-insensitively) inside a ZIP stream,
/// decompresses it into `dest`, and verifies uncompressed size and CRC-32.
#[cfg(any(target_os = "windows", test))]
pub fn extract_file_from_reader<R: Read + Seek, W: Write>(
    reader: &mut R,
    target_filename: &str,
    dest: &mut W,
) -> Result<u64, String> {
    let file_len = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("zip seek failed: {e}"))?;
    if file_len < 22 {
        return Err("invalid zip archive (too small)".into());
    }

    let tail_len = file_len.min(65_557) as usize;
    let tail_start = file_len - tail_len as u64;
    reader
        .seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("zip seek failed: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    reader
        .read_exact(&mut tail)
        .map_err(|e| format!("zip read failed: {e}"))?;

    let eocd_rel =
        find_eocd(&tail).ok_or_else(|| "invalid zip archive (missing EOCD)".to_string())?;
    let eocd = &tail[eocd_rel..];
    let cd_entries = le_u16(eocd, 10) as usize;
    let cd_size = le_u32(eocd, 12) as usize;
    let cd_offset = le_u32(eocd, 16) as u64;

    if cd_offset + cd_size as u64 > file_len {
        return Err("corrupt zip central directory bounds".into());
    }

    reader
        .seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("zip seek central directory failed: {e}"))?;
    let mut cd = vec![0u8; cd_size];
    reader
        .read_exact(&mut cd)
        .map_err(|e| format!("zip read central directory failed: {e}"))?;

    let mut pos = 0usize;
    let mut matched = None;
    for _ in 0..cd_entries {
        if pos + 46 > cd.len() || le_u32(&cd, pos) != CD_SIG {
            return Err("corrupt zip central directory header".into());
        }
        let method = le_u16(&cd, pos + 10);
        let crc32 = le_u32(&cd, pos + 16);
        let compressed_size = le_u32(&cd, pos + 20) as u64;
        let uncompressed_size = le_u32(&cd, pos + 24) as u64;
        let name_len = le_u16(&cd, pos + 28) as usize;
        let extra_len = le_u16(&cd, pos + 30) as usize;
        let comment_len = le_u16(&cd, pos + 32) as usize;
        let local_offset = le_u32(&cd, pos + 42) as u64;

        let next_pos = pos + 46 + name_len + extra_len + comment_len;
        if next_pos > cd.len() {
            return Err("truncated zip central directory entry".into());
        }
        let name = std::str::from_utf8(&cd[pos + 46..pos + 46 + name_len]).unwrap_or("");
        let basename = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if basename.eq_ignore_ascii_case(target_filename) {
            matched = Some((
                method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_offset,
            ));
            break;
        }
        pos = next_pos;
    }

    let (method, expected_crc, compressed_size, uncompressed_size, local_offset) =
        matched.ok_or_else(|| format!("zip archive does not contain {target_filename}"))?;

    reader
        .seek(SeekFrom::Start(local_offset))
        .map_err(|e| format!("zip seek local header failed: {e}"))?;
    let mut lfh = [0u8; 30];
    reader
        .read_exact(&mut lfh)
        .map_err(|e| format!("zip read local header failed: {e}"))?;
    if le_u32(&lfh, 0) != LFH_SIG {
        return Err("invalid zip local file header".into());
    }
    let local_name_len = le_u16(&lfh, 26) as u64;
    let local_extra_len = le_u16(&lfh, 28) as u64;
    let data_offset = local_offset + 30 + local_name_len + local_extra_len;
    if data_offset + compressed_size > file_len {
        return Err("corrupt zip entry data bounds".into());
    }

    reader
        .seek(SeekFrom::Start(data_offset))
        .map_err(|e| format!("zip seek data failed: {e}"))?;

    let mut crc = Crc::new();
    let written = match method {
        METHOD_STORED => {
            let mut limited = reader.take(compressed_size);
            copy_with_crc(&mut limited, dest, &mut crc)?
        }
        METHOD_DEFLATE => {
            let limited = reader.take(compressed_size);
            let mut decoder = DeflateDecoder::new(limited);
            copy_with_crc(&mut decoder, dest, &mut crc)?
        }
        other => return Err(format!("unsupported zip compression method {other}")),
    };

    if written != uncompressed_size {
        return Err(format!(
            "zip extracted size mismatch (expected {uncompressed_size}, got {written})"
        ));
    }
    if crc.sum() != expected_crc {
        return Err("zip CRC-32 verification failed".into());
    }
    Ok(written)
}

#[cfg(any(target_os = "windows", test))]
fn copy_with_crc<R: Read, W: Write>(
    src: &mut R,
    dest: &mut W,
    crc: &mut Crc,
) -> Result<u64, String> {
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| format!("zip decompression failed: {e}"))?;
        if n == 0 {
            break;
        }
        crc.update(&buf[..n]);
        dest.write_all(&buf[..n])
            .map_err(|e| format!("failed writing extracted file: {e}"))?;
        total += n as u64;
    }
    Ok(total)
}

#[cfg(any(target_os = "windows", test))]
fn find_eocd(tail: &[u8]) -> Option<usize> {
    if tail.len() < 22 {
        return None;
    }
    for i in (0..=tail.len() - 22).rev() {
        if le_u32(tail, i) == EOCD_SIG {
            let comment_len = le_u16(tail, i + 20) as usize;
            if i + 22 + comment_len == tail.len() {
                return Some(i);
            }
        }
    }
    None
}

#[cfg(any(target_os = "windows", test))]
fn le_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[cfg(any(target_os = "windows", test))]
fn le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    use super::*;

    fn build_single_entry_zip(name: &str, payload: &[u8], deflate: bool) -> Vec<u8> {
        let mut crc = Crc::new();
        crc.update(payload);
        let crc_val = crc.sum();

        let (method, compressed) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(payload).unwrap();
            (METHOD_DEFLATE, enc.finish().unwrap())
        } else {
            (METHOD_STORED, payload.to_vec())
        };

        let name_bytes = name.as_bytes();
        let mut out = Vec::new();
        // Local File Header
        out.extend_from_slice(&LFH_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc_val.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        let cd_offset = out.len() as u32;
        // Central Directory Header
        out.extend_from_slice(&CD_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc_val.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name_bytes);
        let cd_size = out.len() as u32 - cd_offset;

        // End of Central Directory
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn extracts_stored_and_deflated_entries() {
        let payload = b"MZ-fake-crabport-executable-payload-".repeat(256);
        for deflate in [false, true] {
            let zip = build_single_entry_zip("nested/CrabPort.exe", &payload, deflate);
            let mut extracted = Vec::new();
            let written =
                extract_file_from_reader(&mut Cursor::new(&zip), "crabport.exe", &mut extracted)
                    .unwrap();
            assert_eq!(written, payload.len() as u64);
            assert_eq!(extracted, payload);
        }
    }

    #[test]
    fn rejects_corrupted_crc() {
        let payload = b"MZ-hello-world-check";
        let mut zip = build_single_entry_zip("CrabPort.exe", payload, false);
        // Flip one byte in the stored payload (right after 30-byte LFH + 12-byte filename).
        zip[42] ^= 0xFF;
        let mut extracted = Vec::new();
        assert!(
            extract_file_from_reader(&mut Cursor::new(&zip), "CrabPort.exe", &mut extracted)
                .is_err()
        );
    }
}
