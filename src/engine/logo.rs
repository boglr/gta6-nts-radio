//! Wheel tiles: the game draws a station's logo from a texture it has loaded in
//! one of its texture pools, found by the 64-bit hash of the texture's name.
//! Under VISE its picture service loads the PNG (see `bridge`) and this module
//! only supplies the name and its hash. On a plain ViceHook host we turn each
//! user PNG into a pool file of our own (one 256x256 BC3 texture, tiled the way
//! the console GPU wants it, zlib-packed inside the game's pool container), ask
//! the game's pool loader to load it, and put the name hash in our wheel rows.
//!
//! Format facts (1.0.2.1): container magic "RDS5" v3 with four 64-bit chunk
//! words; listing "ETPF" v634 at 0x100 describing one 2D texture, codec 77
//! (BC3), 1 mip; pixel data page-aligned at 0x1000 of the unpacked image,
//! stored zlib-compressed at 0x1100 of the file, 256-byte chunk alignment.
//! Texture names hash with MurmurHash3 x64/128 (seed 0), low + high halves.

use std::ffi::CString;
use std::path::{Path, PathBuf};

use super::mem::{self, rva};
use super::{site, Site};
use crate::log;

const FN_POOL_LOAD: u64 = 0x03BD_D340; // (const char* path) -> u8 accepted
const FN_TEXTURE_FIND: u64 = 0x04F6_6AC0; // (u64 name hash) -> texture* or 0
const POOL_DEVICE_RVA: u64 = 0x09C3_E068; // u64, non-zero once the texture device is up
const POOL_COUNT_RVA: u64 = 0x0929_CF18; // u32, pools loaded this session
const POOLS_MAX: u32 = 240;

pub const SITES: [Site; 2] = [
    site("texture pool loader", FN_POOL_LOAD, &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0x88, 0x02, 0x00, 0x00]),
    site("texture finder", FN_TEXTURE_FIND, &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x80, 0x3d]),
];

type FnPoolLoad = unsafe extern "system" fn(*const std::ffi::c_char) -> u8;
type FnTextureFind = unsafe extern "system" fn(u64) -> u64;

pub const TILE_PX: u32 = 256;
const BLOCKS_PER_ROW: usize = (TILE_PX / 4) as usize; // 64
const BLOCK_BYTES: usize = 16;
const TILE_BLOCKS: usize = 16; // a 4 KiB tile holds 16 x 16 blocks
const PAGE: usize = 0x1000;
const PIXEL_BYTES: usize = BLOCKS_PER_ROW * BLOCKS_PER_ROW * BLOCK_BYTES; // 65536
const CHUNK: usize = 0x100;
const CODEC_BC3: u32 = 77;
const LISTING_VERSION: u32 = 634;
const CODEC_ZLIB: u64 = 8;

pub fn texture_name(channel: u8) -> String {
    format!("nts_radio_tile_{channel}")
}

pub fn texture_hash(channel: u8) -> u64 {
    murmur3_x64_128_sum(texture_name(channel).as_bytes())
}

/// The pool path calls two more game functions than the rest of the plugin;
/// they are checked here, once, before the first use.
pub fn usable() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        let ok = SITES.iter().all(|s| mem::starts_with(rva(s.rva), s.prologue));
        if !ok {
            log::warn("the game's texture pool loader is not where this build expects it: no wheel tiles");
        }
        ok
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Load {
    Loaded,
    NotReady,
    Failed,
}

/// Makes <cache>/nts_tile_<ch>.ttpf from the PNG if it is missing or older than the PNG.
pub fn prepare_pool(png: &Path, cache: &Path, channel: u8) -> Option<PathBuf> {
    let pool = cache.join(format!("nts_tile_{channel}.ttpf"));
    let fresh = match (std::fs::metadata(&pool), std::fs::metadata(png)) {
        (Ok(p), Ok(s)) => p.modified().ok() >= s.modified().ok() && p.len() > 0x1100,
        _ => false,
    };
    if fresh {
        return Some(pool);
    }
    let bytes = std::fs::read(png).ok()?;
    let rgba = decode_square_rgba(&bytes)?;
    let tiled = encode_tiled_bc3(&rgba);
    let file = pool_file(texture_hash(channel), &tiled)?;
    let _ = std::fs::create_dir_all(cache);
    let part = pool.with_extension("part");
    std::fs::write(&part, file).ok()?;
    std::fs::rename(&part, &pool).ok()?;
    log::info(&format!("built texture pool for NTS {channel}: {}", pool.display()));
    Some(pool)
}

pub fn is_loaded(channel: u8) -> bool {
    let find: FnTextureFind = mem::game_func(FN_TEXTURE_FIND);
    unsafe { find(texture_hash(channel)) != 0 }
}

/// Asks the game to load our pool. Call from the script thread, after the game started.
pub fn load(pool: &Path, channel: u8) -> Load {
    if is_loaded(channel) {
        return Load::Loaded;
    }
    if !mem::read::<u64>(rva(POOL_DEVICE_RVA)).is_some_and(|d| d != 0) {
        return Load::NotReady;
    }
    let Some(count) = mem::read::<u32>(rva(POOL_COUNT_RVA)) else { return Load::NotReady };
    if count >= POOLS_MAX {
        log::warn("the game holds no more texture pools this session; restart the game to see the NTS tiles");
        return Load::Failed;
    }
    let Some(path) = pool.to_str().filter(|p| p.len() < 0xF0).and_then(|p| CString::new(p).ok()) else {
        return Load::Failed;
    };
    let loader: FnPoolLoad = mem::game_func(FN_POOL_LOAD);
    let accepted = unsafe { loader(path.as_ptr()) } != 0;
    let visible = accepted && is_loaded(channel);
    log::info(&format!("texture pool for NTS {channel}: accepted={accepted} texture_found={visible}"));
    if visible { Load::Loaded } else { Load::Failed }
}

// ---- image -> tiled BC3 -------------------------------------------------------

fn decode_square_rgba(bytes: &[u8]) -> Option<image::RgbaImage> {
    let img = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let side = w.min(h);
    let cropped = image::imageops::crop_imm(&img, (w - side) / 2, (h - side) / 2, side, side).to_image();
    let mut small = image::imageops::resize(&cropped, TILE_PX, TILE_PX, image::imageops::FilterType::Triangle);
    // Premultiply: the wheel composites our tile over its background.
    for p in small.pixels_mut() {
        let a = p.0[3] as u32;
        for c in 0..3 {
            p.0[c] = ((p.0[c] as u32 * a + 127) / 255) as u8;
        }
    }
    Some(small)
}

/// Byte offset of 4x4 block (bx, by) inside the tiled 256x256 image:
/// 4 KiB tiles of 16x16 blocks laid out row-major, and within a tile the
/// block index bits interleaved as y0 y1 x0 x1 y2 x2 y3 x3 (16 bytes each).
fn tiled_offset(bx: usize, by: usize) -> usize {
    let tile = (by / TILE_BLOCKS) * (BLOCKS_PER_ROW / TILE_BLOCKS) + bx / TILE_BLOCKS;
    let (x, y) = (bx % TILE_BLOCKS, by % TILE_BLOCKS);
    let mut idx = 0usize;
    idx |= (y & 1) << 0;
    idx |= ((y >> 1) & 1) << 1;
    idx |= (x & 1) << 2;
    idx |= ((x >> 1) & 1) << 3;
    idx |= ((y >> 2) & 1) << 4;
    idx |= ((x >> 2) & 1) << 5;
    idx |= ((y >> 3) & 1) << 6;
    idx |= ((x >> 3) & 1) << 7;
    tile * PAGE + idx * BLOCK_BYTES
}

fn encode_tiled_bc3(img: &image::RgbaImage) -> Vec<u8> {
    let mut out = vec![0u8; PIXEL_BYTES];
    let mut px = [[0u8; 4]; 16];
    for by in 0..BLOCKS_PER_ROW {
        for bx in 0..BLOCKS_PER_ROW {
            for i in 0..16 {
                px[i] = img.get_pixel((bx * 4 + i % 4) as u32, (by * 4 + i / 4) as u32).0;
            }
            let at = tiled_offset(bx, by);
            out[at..at + BLOCK_BYTES].copy_from_slice(&bc3_block(&px));
        }
    }
    out
}

/// One BC3 (DXT5) block: 8 bytes of alpha (two endpoints + 3-bit indices),
/// 8 bytes of colour (two RGB565 endpoints + 2-bit indices).
fn bc3_block(px: &[[u8; 4]; 16]) -> [u8; 16] {
    let mut block = [0u8; 16];
    // Alpha
    let (mut a0, mut a1) = (0u8, 255u8);
    for p in px {
        a0 = a0.max(p[3]);
        a1 = a1.min(p[3]);
    }
    block[0] = a0;
    block[1] = a1;
    let mut bits: u64 = 0;
    for (i, p) in px.iter().enumerate() {
        let code = if a0 == a1 {
            0
        } else {
            // 8-level ramp: 0 = a0, 1 = a1, 2..7 interpolate from a0 to a1.
            let t = ((a0 as i32 - p[3] as i32) * 7 + (a0 as i32 - a1 as i32) / 2) / (a0 as i32 - a1 as i32);
            match t.clamp(0, 7) {
                0 => 0,
                7 => 1,
                k => (k + 1) as u64,
            }
        };
        bits |= code << (3 * i);
    }
    block[2..8].copy_from_slice(&bits.to_le_bytes()[..6]);
    // Colour: endpoints = the two pixels furthest apart in RGB.
    let mut best = (0usize, 0usize, -1i32);
    for i in 0..16 {
        for j in i..16 {
            let d = dist(px[i], px[j]);
            if d > best.2 {
                best = (i, j, d);
            }
        }
    }
    let mut c0 = to565(px[best.0]);
    let mut c1 = to565(px[best.1]);
    if c0 < c1 {
        std::mem::swap(&mut c0, &mut c1);
    }
    if c0 == c1 {
        // Flat block: c0 > c1 ordering is required for the 4-colour mode; nudge.
        if c0 == 0 { c0 = 1 } else { c1 = c0 - 1 }
    }
    let p0 = from565(c0);
    let p1 = from565(c1);
    let palette = [p0, p1, lerp(p0, p1, 1, 3), lerp(p0, p1, 2, 3)];
    block[8..10].copy_from_slice(&c0.to_le_bytes());
    block[10..12].copy_from_slice(&c1.to_le_bytes());
    let mut idx: u32 = 0;
    for (i, p) in px.iter().enumerate() {
        let mut bestk = 0;
        let mut bestd = i32::MAX;
        for (k, c) in palette.iter().enumerate() {
            let d = dist([c[0], c[1], c[2], 0], [p[0], p[1], p[2], 0]);
            if d < bestd {
                bestd = d;
                bestk = k;
            }
        }
        idx |= (bestk as u32) << (2 * i);
    }
    block[12..16].copy_from_slice(&idx.to_le_bytes());
    block
}

fn dist(a: [u8; 4], b: [u8; 4]) -> i32 {
    (0..3).map(|c| (a[c] as i32 - b[c] as i32).pow(2)).sum()
}

fn to565(p: [u8; 4]) -> u16 {
    ((p[0] as u16 >> 3) << 11) | ((p[1] as u16 >> 2) << 5) | (p[2] as u16 >> 3)
}

fn from565(c: u16) -> [u8; 3] {
    let r = ((c >> 11) & 31) as u8;
    let g = ((c >> 5) & 63) as u8;
    let b = (c & 31) as u8;
    [(r << 3) | (r >> 2), (g << 2) | (g >> 4), (b << 3) | (b >> 2)]
}

fn lerp(a: [u8; 3], b: [u8; 3], n: u32, d: u32) -> [u8; 3] {
    let mut out = [0u8; 3];
    for c in 0..3 {
        out[c] = ((a[c] as u32 * (d - n) + b[c] as u32 * n + d / 2) / d) as u8;
    }
    out
}

// ---- pool container ------------------------------------------------------------

fn chunk_word(file_offset: usize, codec: u64, image_address: usize, pad: usize) -> u64 {
    (file_offset / CHUNK) as u64 | (codec << 26) | (((image_address / PAGE) as u64) << 30) | ((pad as u64) << 52)
}

fn pool_file(texture_hash: u64, tiled_pixels: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(tiled_pixels).ok()?;
    let packed = enc.finish().ok()?;
    let pad = (CHUNK - packed.len() % CHUNK) % CHUNK;
    let data_start = CHUNK + PAGE; // 0x1100
    let data_end = data_start + packed.len() + pad;
    let image_top = PAGE + tiled_pixels.len();

    let mut f: Vec<u8> = Vec::with_capacity(data_end);
    f.extend_from_slice(b"RDS5");
    f.extend_from_slice(&3u32.to_le_bytes());
    let words = [
        (22u64 << 56) | image_top as u64,
        chunk_word(CHUNK, 0, 0, 0),
        chunk_word(data_start, CODEC_ZLIB, PAGE, pad),
        chunk_word(data_end, CODEC_ZLIB, image_top, pad),
    ];
    for w in words {
        f.extend_from_slice(&w.to_le_bytes());
    }
    f.resize(CHUNK, 0);
    f.extend_from_slice(b"ETPF");
    let dims = (TILE_PX - 1) | ((TILE_PX - 1) << 14) | (1 << 28);
    let format = (CODEC_BC3 << 3) | (1 << 21) | (2 << 23);
    for v in [LISTING_VERSION, 1, 16, dims, format, 1, 0] {
        f.extend_from_slice(&v.to_le_bytes());
    }
    f.extend_from_slice(&texture_hash.to_le_bytes());
    f.resize(data_start, 0);
    f.extend_from_slice(&packed);
    f.resize(data_end, 0);
    Some(f)
}

// ---- MurmurHash3 x64/128, seed 0; the game keys texture names by low + high ----

pub fn murmur3_x64_128_sum(data: &[u8]) -> u64 {
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;
    let mut h1: u64 = 0;
    let mut h2: u64 = 0;
    let n = data.len();
    let blocks = n / 16;
    let rd = |at: usize| -> u64 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&data[at..at + 8]);
        u64::from_le_bytes(b)
    };
    for i in 0..blocks {
        let mut k1 = rd(i * 16);
        let mut k2 = rd(i * 16 + 8);
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(27).wrapping_add(h2).wrapping_mul(5).wrapping_add(0x52dc_e729);
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2.rotate_left(31).wrapping_add(h1).wrapping_mul(5).wrapping_add(0x3849_5ab5);
    }
    let tail = &data[blocks * 16..];
    let mut k1: u64 = 0;
    let mut k2: u64 = 0;
    for (i, b) in tail.iter().enumerate() {
        if i < 8 {
            k1 |= (*b as u64) << (8 * i);
        } else {
            k2 |= (*b as u64) << (8 * (i - 8));
        }
    }
    if tail.len() > 8 {
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
    }
    if !tail.is_empty() {
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
    }
    h1 ^= n as u64;
    h2 ^= n as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix64(h1);
    h2 = fmix64(h2);
    // The game keys by fmix(h1) + fmix(h2), i.e. the low half of the standard 128-bit result.
    h1.wrapping_add(h2)
}

fn fmix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^= k >> 33;
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_texture_hash_matches_a_known_name() {
        assert_eq!(murmur3_x64_128_sum(b"radio_flash_fm"), 0x3DEB_A55F_48DF_F63C);
    }

    #[test]
    fn tiled_offsets_cover_the_image_once() {
        let mut seen = vec![false; PIXEL_BYTES / BLOCK_BYTES];
        for by in 0..BLOCKS_PER_ROW {
            for bx in 0..BLOCKS_PER_ROW {
                let at = tiled_offset(bx, by) / BLOCK_BYTES;
                assert!(!seen[at], "block {bx},{by} collides");
                seen[at] = true;
            }
        }
        assert!(seen.iter().all(|s| *s));
    }

    #[test]
    fn pool_file_has_the_headers() {
        let f = pool_file(0x1234, &vec![0u8; PIXEL_BYTES]).unwrap();
        assert_eq!(&f[..4], b"RDS5");
        assert_eq!(&f[0x100..0x104], b"ETPF");
        assert_eq!(f.len() % 0x100, 0);
        assert!(f.len() > 0x1100);
    }

    #[test]
    fn bc3_flat_block_roundtrips() {
        let px = [[200u8, 30, 30, 255]; 16];
        let b = bc3_block(&px);
        assert_eq!(b[0], 255);
        let c0 = u16::from_le_bytes([b[8], b[9]]);
        let p = from565(c0);
        assert!((p[0] as i32 - 200).abs() < 10);
    }
}
