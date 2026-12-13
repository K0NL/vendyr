//! CENC AES-128-CTR decryption for fMP4 streams.
//!
//! Primary path: FFmpeg's native CENC demuxer (`-decryption_key`).
//! Fallback: a memory-bounded streaming ISO-BMFF box parser with
//! per-sample AES-128-CTR decryption (port of the reference Python code).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use aes::cipher::{BlockDecrypt, KeyInit};

const BUFFER_SIZE: usize = 4 * 1024 * 1024;
const PIFF_SENC_UUID: [u8; 16] = [
    0xa2, 0x39, 0x4f, 0x52, 0x5a, 0x9b, 0x4f, 0x14, 0xa2, 0x44, 0x6c, 0x42, 0x7c, 0x64, 0x8d, 0xf4,
];

/// Decrypt `input` with `key`, writing a clean MP4 to `output`.
pub fn decrypt_file(input: &Path, key: &[u8], output: &Path) -> Result<(), String> {
    if key.is_empty() {
        return Err("no decryption key supplied for an encrypted stream".into());
    }
    let key_hex = key.iter().map(|b| format!("{b:02x}")).collect::<String>();

    // Primary: native FFmpeg CENC demuxer.
    match try_ffmpeg(input, &key_hex, output) {
        Ok(true) => return Ok(()),
        Ok(false) => warn("ffmpeg CENC decryption failed; using the built-in decryptor"),
        Err(e) => warn(&format!("ffmpeg not usable ({e}); using the built-in decryptor")),
    }

    streaming_fallback(input, key, output)
}

/// The release build is a windows-subsystem binary with no console attached,
/// so a bare eprintln would be invisible; mirror it into the GUI status line.
fn warn(msg: &str) {
    eprintln!("  {msg}");
    crate::progress::emit(crate::progress::GuiEvent::Status(msg.to_string()));
}

/// Decode-test the opening of a decrypted file.
///
/// CENC leaves each sample's slice headers in the clear and encrypts only the
/// payload, so a wrong key still yields a file whose container and stream
/// parameters parse perfectly. Running the decoder is the only way to tell a
/// working key from a revoked one.
pub fn validate_media(path: &Path, seconds: u32) -> Result<(), String> {
    let secs = seconds.to_string();
    let input = path.to_string_lossy();
    let mut cmd = std::process::Command::new(crate::mux::ffmpeg_bin());
    cmd.args([
        "-v", "error", "-i", input.as_ref(), "-t", &secs, "-f", "null", "-",
    ]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run ffmpeg to verify the stream: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    match stderr.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some(line) => Err(line.to_string()),
        None if out.status.success() => Ok(()),
        None => Err("decoder exited non-zero without a message".into()),
    }
}

fn try_ffmpeg(input: &Path, key_hex: &str, output: &Path) -> Result<bool, String> {
    let mut cmd = std::process::Command::new(crate::mux::ffmpeg_bin());
    cmd.args([
            "-y",
            "-decryption_key",
            key_hex,
            "-copyts",
            "-i",
            &input.to_string_lossy(),
            "-c",
            "copy",
            &output.to_string_lossy(),
        ]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let status = cmd.output()
        .map_err(|e| e.to_string())?;

    Ok(status.status.success() && output.exists() && output.metadata().map(|m| m.len()).unwrap_or(0) > 0)
}

// ---------------------------------------------------------------------------
// Streaming fallback
// ---------------------------------------------------------------------------

fn read_u32(buf: &[u8], pos: usize) -> u32 {
    if pos + 4 > buf.len() {
        return 0;
    }
    u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
}

fn read_u16(buf: &[u8], pos: usize) -> u16 {
    if pos + 2 > buf.len() {
        return 0;
    }
    u16::from_be_bytes([buf[pos], buf[pos + 1]])
}

fn read_i32(buf: &[u8], pos: usize) -> i32 {
    read_u32(buf, pos) as i32
}

fn write_u32(buf: &mut [u8], pos: usize, val: u32) {
    buf[pos..pos + 4].copy_from_slice(&val.to_be_bytes());
}

fn contains_cenc_boxes(path: &Path) -> bool {
    const MARKERS: &[&[u8]] = &[b"encv", b"enca", b"senc", b"tenc", b"pssh", b"sinf"];
    const SCAN_LIMIT: usize = 16 * 1024 * 1024;
    let Ok(file) = File::open(path) else { return false };
    let mut reader = std::io::BufReader::new(file);
    let mut scanned = 0usize;
    let mut tail = Vec::new();
    let mut buf = vec![0u8; BUFFER_SIZE.min(1 << 20)];
    while scanned < SCAN_LIMIT {
        let n = match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        scanned += n;
        tail.extend_from_slice(&buf[..n]);
        if MARKERS.iter().any(|m| windows_contains(&tail, m)) {
            return true;
        }
        if tail.len() > 16 {
            let keep = tail.len() - 16;
            tail.drain(..keep);
        }
    }
    false
}

fn windows_contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Rewrite a moov box from encrypted (encv/enca) to clean (avc1/mp4a),
/// dropping the sinf protection wrapper and fixing parent box sizes.
fn modify_moov_box(moov: &mut Vec<u8>) {
    for (enc_tag, clean_tag) in [(b"encv".to_vec(), b"avc1".to_vec()), (b"enca".to_vec(), b"mp4a".to_vec())] {
        let mut idx = 0usize;
        while let Some(found) = find_bytes(&moov, idx, &enc_tag) {
            moov[found..found + 4].copy_from_slice(&clean_tag);
            let size_pos = found.saturating_sub(4);
            let enc_size = read_u32(&moov, size_pos);
            if let Some(sinf_rel) = find_bytes(&moov, found, b"sinf") {
                let sinf_start = sinf_rel.saturating_sub(4);
                let sinf_size = read_u32(&moov, sinf_start);
                if sinf_size > 0 && (sinf_start + sinf_size as usize) <= moov.len() {
                    let cut = sinf_start..(sinf_start + sinf_size as usize);
                    moov.drain(cut.clone());
                    write_u32(moov, size_pos, enc_size.saturating_sub(sinf_size));
                    for parent in [b"stsd", b"stbl", b"minf", b"mdia", b"trak", b"moov"] {
                        let mut p = 0usize;
                        while let Some(p_idx) = find_bytes(&moov, p, parent) {
                            if p_idx >= sinf_start {
                                break;
                            }
                            let p_size = read_u32(&moov, p_idx.saturating_sub(4));
                            write_u32(moov, p_idx.saturating_sub(4), p_size.saturating_sub(sinf_size));
                            p = p_idx + 4;
                        }
                    }
                    idx = sinf_start;
                    continue;
                }
            }
            idx = found + 4;
        }
    }
}

fn find_bytes(haystack: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    (start..haystack.len().saturating_sub(needle.len() - 1))
        .find(|&i| haystack[i..].starts_with(needle))
}

struct MoofInfo {
    sample_ivs: Vec<[u8; 16]>,
    subsamples: Vec<Vec<(u16, u32)>>,
    sample_sizes: Vec<u32>,
    default_sample_size: u32,
}

fn parse_moof_box(buf: &[u8]) -> MoofInfo {
    let mut info = MoofInfo::default();
    let buf_len = buf.len();
    let mut cur = 8usize;
    while cur + 8 <= buf_len {
        let b_size = read_u32(buf, cur) as usize;
        if b_size < 8 || cur + b_size > buf_len {
            break;
        }
        let b_type = &buf[cur + 4..cur + 8];
        if b_type == b"traf" {
            let mut t_cur = cur + 8;
            let t_end = (cur + b_size).min(buf_len);
            while t_cur + 8 <= t_end {
                let tb_size = read_u32(buf, t_cur) as usize;
                if tb_size < 8 || t_cur + tb_size > t_end {
                    break;
                }
                let tb_type = &buf[t_cur + 4..t_cur + 8];

                if tb_type == b"tfhd" {
                    let tf_flags = (buf[t_cur + 9] as u32) << 16 | (buf[t_cur + 10] as u32) << 8 | buf[t_cur + 11] as u32;
                    let mut p = t_cur + 16;
                    if tf_flags & 0x000001 != 0 { p += 8; }
                    if tf_flags & 0x000002 != 0 { p += 4; }
                    if tf_flags & 0x000008 != 0 { p += 4; }
                    if tf_flags & 0x000010 != 0 && p + 4 <= t_end {
                        info.default_sample_size = read_u32(buf, p);
                    }
                } else if tb_type == b"trun" {
                    let tr_flags = (buf[t_cur + 9] as u32) << 16 | (buf[t_cur + 10] as u32) << 8 | buf[t_cur + 11] as u32;
                    let tr_count = read_u32(buf, t_cur + 12) as usize;
                    let mut p = t_cur + 16;
                    if tr_flags & 0x000001 != 0 { p += 4; }
                    if tr_flags & 0x000004 != 0 { p += 4; }
                    for _ in 0..tr_count {
                        if p > t_end { break; }
                        if tr_flags & 0x000100 != 0 { p += 4; }
                        let s_size = if tr_flags & 0x000200 != 0 {
                            read_u32(buf, p)
                        } else {
                            info.default_sample_size
                        };
                        if tr_flags & 0x000200 != 0 { p += 4; }
                        if tr_flags & 0x000400 != 0 { p += 4; }
                        if tr_flags & 0x000800 != 0 { p += 4; }
                        info.sample_sizes.push(s_size);
                    }
                } else if tb_type == b"senc" {
                    let senc_base = t_cur + 8;
                    let senc_flags =
                        (buf[senc_base + 1] as u32) << 16 | (buf[senc_base + 2] as u32) << 8 | buf[senc_base + 3] as u32;
                    let subsample_flag = senc_flags & 0x000002 != 0;
                    let count = read_u32(buf, senc_base + 4) as usize;
                    let mut p = senc_base + 8;
                    for _ in 0..count {
                        if p + 8 > t_end { break; }
                        let mut iv = [0u8; 16];
                        iv[..8].copy_from_slice(&buf[p..p + 8]);
                        p += 8;
                        info.sample_ivs.push(iv);
                        let mut subs = Vec::new();
                        if subsample_flag {
                            if p + 2 > t_end { break; }
                            let sub_count = read_u16(buf, p);
                            p += 2;
                            for _ in 0..sub_count {
                                if p + 6 > t_end { break; }
                                let c_len = read_u16(buf, p);
                                let e_len = read_u32(buf, p + 2);
                                p += 6;
                                subs.push((c_len, e_len));
                            }
                        }
                        info.subsamples.push(subs);
                    }
                } else if tb_type == b"uuid" {
                    if tb_size >= 24 && buf[t_cur + 8..t_cur + 24] == PIFF_SENC_UUID {
                        let senc_base = t_cur + 24;
                        let senc_flags =
                            (buf[senc_base + 1] as u32) << 16 | (buf[senc_base + 2] as u32) << 8 | buf[senc_base + 3] as u32;
                        let subsample_flag = senc_flags & 0x000002 != 0;
                        let count = read_u32(buf, senc_base + 4) as usize;
                        let mut p = senc_base + 8;
                        for _ in 0..count {
                            if p + 8 > t_end { break; }
                            let mut iv = [0u8; 16];
                            iv[..8].copy_from_slice(&buf[p..p + 8]);
                            p += 8;
                            info.sample_ivs.push(iv);
                            let mut subs = Vec::new();
                            if subsample_flag {
                                if p + 2 > t_end { break; }
                                let sub_count = read_u16(buf, p);
                                p += 2;
                                for _ in 0..sub_count {
                                    if p + 6 > t_end { break; }
                                    let c_len = read_u16(buf, p);
                                    let e_len = read_u32(buf, p + 2);
                                    p += 6;
                                    subs.push((c_len, e_len));
                                }
                            }
                            info.subsamples.push(subs);
                        }
                    }
                }
                t_cur += tb_size;
            }
        }
        cur += b_size;
    }
    info
}

impl Default for MoofInfo {
    fn default() -> Self {
        Self {
            sample_ivs: Vec::new(),
            subsamples: Vec::new(),
            sample_sizes: Vec::new(),
            default_sample_size: 0,
        }
    }
}

/// AES-128-CTR in place: counter starts at `iv` (16 bytes) and increments.
fn aes128_ctr_xor(key: &[u8], iv: &[u8; 16], data: &mut [u8]) {
    use aes::cipher::generic_array::GenericArray;
    use aes::cipher::{BlockEncrypt, KeyInit};
    let cipher = aes::Aes128::new_from_slice(key).expect("aes-128 key");
    let mut counter: u128 = u128::from_be_bytes(*iv);
    let mut block = GenericArray::from(*iv);
    for chunk in data.chunks_mut(16) {
        cipher.encrypt_block(&mut block);
        for (i, b) in chunk.iter_mut().enumerate() {
            *b ^= block[i];
        }
        counter = counter.wrapping_add(1);
        block = GenericArray::from(counter.to_be_bytes());
    }
}

/// Copy exactly `num` bytes from src to dst using bounded chunks.
fn copy_chunks(src: &mut File, dst: &mut File, num: u64) -> std::io::Result<()> {
    let mut remaining = num;
    let mut buf = vec![0u8; BUFFER_SIZE.min(1 << 20)];
    while remaining > 0 {
        let to_read = (remaining.min(buf.len() as u64)) as usize;
        let n = src.read(&mut buf[..to_read])?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "unexpected EOF"));
        }
        dst.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    Ok(())
}

/// Memory-bounded streaming CENC decryption (fallback when FFmpeg fails).
pub fn streaming_fallback(input: &Path, key: &[u8], output: &Path) -> Result<(), String> {
    let mut src = File::open(input).map_err(|e| e.to_string())?;
    let mut dst = File::create(output).map_err(|e| e.to_string())?;
    let file_size = src.metadata().map(|m| m.len()).unwrap_or(0);

    let mut pending_ivs: Vec<[u8; 16]> = Vec::new();
    let mut pending_subs: Vec<Vec<(u16, u32)>> = Vec::new();
    let mut pending_sizes: Vec<u32> = Vec::new();

    let result = (|| -> Result<(), String> {
        let mut header = [0u8; 8];
        loop {
            match read_full(&mut src, &mut header) {
                Ok(false) => break,
                Err(e) => return Err(e.to_string()),
                _ => {}
            }
            let box_size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
            let box_type = [header[4], header[5], header[6], header[7]];
            let mut hdr_size = 8u64;
            let mut box_size = box_size;
            let mut ext_bytes: Option<[u8; 8]> = None;
            if box_size == 1 {
                let mut ext = [0u8; 8];
                read_full(&mut src, &mut ext).map_err(|e| e.to_string())?;
                box_size = u64::from_be_bytes(ext);
                hdr_size = 16;
                ext_bytes = Some(ext);
            } else if box_size == 0 {
                box_size = file_size.saturating_sub(8);
            }
            if box_size < hdr_size {
                return Err(format!("malformed MP4 box {box_type:?} size {box_size}"));
            }
            let payload = box_size - hdr_size;
            let mut full = Vec::new();
            full.extend_from_slice(&header);
            if let Some(ext) = ext_bytes {
                full.extend_from_slice(&ext);
            }

            match &box_type {
                b"moov" => {
                    read_payload(&mut src, &mut full, payload)?;
                    modify_moov_box(&mut full);
                    dst.write_all(&full).map_err(|e| e.to_string())?;
                }
                b"moof" => {
                    read_payload(&mut src, &mut full, payload)?;
                    let info = parse_moof_box(&full);
                    pending_ivs = info.sample_ivs;
                    pending_subs = info.subsamples;
                    pending_sizes = info.sample_sizes;
                    dst.write_all(&full).map_err(|e| e.to_string())?;
                }
                b"mdat" => {
                    dst.write_all(&full).map_err(|e| e.to_string())?;
                    if !pending_ivs.is_empty() && !key.is_empty() {
                        let mut total_written: u64 = 0;
                        for (idx, iv) in pending_ivs.iter().enumerate() {
                            let subs = pending_subs.get(idx).cloned().unwrap_or_default();
                            let s_size = pending_sizes.get(idx).copied().unwrap_or(0);
                            if !subs.is_empty() {
                                for (c_len, e_len) in subs {
                                    if c_len > 0 {
                                        copy_chunks(&mut src, &mut dst, c_len as u64).map_err(|e| e.to_string())?;
                                        total_written += c_len as u64;
                                    }
                                    if e_len > 0 {
                                        let mut remaining = e_len as usize;
                                        let mut buf = vec![0u8; BUFFER_SIZE];
                                        while remaining > 0 {
                                            let n = src.read(&mut buf[..remaining]).map_err(|e| e.to_string())?;
                                            if n == 0 { break; }
                                            aes128_ctr_xor(key, iv, &mut buf[..n]);
                                            dst.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                                            remaining -= n;
                                            total_written += n as u64;
                                        }
                                    }
                                }
                            } else if s_size > 0 {
                                let mut remaining = s_size as usize;
                                let mut buf = vec![0u8; BUFFER_SIZE];
                                while remaining > 0 {
                                    let n = src.read(&mut buf[..remaining]).map_err(|e| e.to_string())?;
                                    if n == 0 { break; }
                                    aes128_ctr_xor(key, iv, &mut buf[..n]);
                                    dst.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                                    remaining -= n;
                                    total_written += n as u64;
                                }
                            } else {
                                // no per-sample size info: the final copy of the
                                // remaining mdat bytes (below the loop) covers it
                            }
                        }
                        if payload > total_written {
                            copy_chunks(&mut src, &mut dst, payload - total_written)
                                .map_err(|e| e.to_string())?;
                        }
                        pending_ivs.clear();
                        pending_subs.clear();
                        pending_sizes.clear();
                    } else {
                        copy_chunks(&mut src, &mut dst, payload).map_err(|e| e.to_string())?;
                    }
                }
                _ => {
                    dst.write_all(&full).map_err(|e| e.to_string())?;
                    copy_chunks(&mut src, &mut dst, payload).map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(())
    })();

    if let Err(e) = result {
        let _ = dst.set_len(0);
        drop(dst);
        let _ = std::fs::remove_file(output);
        return Err(format!("streaming CENC decryption failed: {e}"));
    }
    Ok(())
}

/// Append exactly `n` payload bytes to `buf`.
///
/// Reading to EOF here instead would swallow the following `mdat`, so the
/// per-sample decryption below would never see it.
fn read_payload(src: &mut File, buf: &mut Vec<u8>, n: u64) -> Result<(), String> {
    const MAX_METADATA_BOX: u64 = 256 * 1024 * 1024;
    if n > MAX_METADATA_BOX {
        return Err(format!("refusing to buffer a {n}-byte metadata box"));
    }
    let start = buf.len();
    buf.resize(start + n as usize, 0);
    src.read_exact(&mut buf[start..]).map_err(|e| e.to_string())
}

fn read_full(src: &mut File, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = src.read(&mut buf[filled..])?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "short read"));
        }
        filled += n;
    }
    Ok(true)
}

#[allow(dead_code)]
fn _unused(path: &PathBuf) -> bool { contains_cenc_boxes(path) }
