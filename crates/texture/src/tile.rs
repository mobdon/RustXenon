// Tiled address formulas ported from Xenia src/xenia/gpu/texture_address.h
// (Tiled2D, Tiled3D, TiledCombine) and the extent bound from
// src/xenia/gpu/texture_util.cc GetTiledAddressUpperBound2D (BSD 3-Clause, see
// CREDITS.md).

//! The GPU's tiled texture layout.
//!
//! Tiled textures are stored in 32x32-block macro tiles (2D), with bank and
//! pipe bits interleaved into the address. All coordinates and pitches here
//! are in blocks (texels for uncompressed formats, 4x4 texel blocks for DXT).

use crate::Error;

/// Pitch and height of tiled storage are multiples of this many blocks.
pub const TILE_BLOCKS: u32 = 32;
/// Depth slices of a 3D tile (32x32 blocks by 4 slices).
const TILE_DEPTH: u32 = 4;

/// Rounds a pitch or height in blocks up to the 32-block tile size.
pub fn align_to_tile(blocks: u32) -> u32 {
    blocks.next_multiple_of(TILE_BLOCKS)
}

fn tiled_combine(outer_inner_bytes: u64, bank: u64, pipe: u64, y_lsb: u64) -> u64 {
    (y_lsb << 4)
        | (pipe << 6)
        | (bank << 11)
        | (outer_inner_bytes & 0b1111)
        | (((outer_inner_bytes >> 4) & 0b1) << 5)
        | (((outer_inner_bytes >> 5) & 0b111) << 8)
        | ((outer_inner_bytes >> 8) << 12)
}

/// Byte offset of block (x, y) in a tiled 2D surface. `pitch_aligned` is in
/// blocks and must be a multiple of 32.
pub fn tiled_offset_2d(x: u32, y: u32, pitch_aligned: u32, bytes_per_block_log2: u32) -> u32 {
    tiled_offset_2d_wide(x, y, pitch_aligned, bytes_per_block_log2) as u32
}

/// [`tiled_offset_2d`] without the final truncation, so callers can detect
/// surfaces whose offsets do not fit in 32 bits.
fn tiled_offset_2d_wide(x: u32, y: u32, pitch_aligned: u32, bytes_per_block_log2: u32) -> u64 {
    debug_assert_eq!(pitch_aligned % TILE_BLOCKS, 0);
    let (x, y) = (x as u64, y as u64);
    let outer_blocks = (((y >> 5) * (pitch_aligned as u64 >> 5)) + (x >> 5)) << 6;
    let inner_blocks = (((y >> 1) & 0b111) << 3) | (x & 0b111);
    let outer_inner_bytes = (outer_blocks | inner_blocks) << bytes_per_block_log2;
    let bank = (y >> 4) & 0b1;
    let pipe = ((x >> 3) & 0b11) ^ (((y >> 3) & 0b1) << 1);
    tiled_combine(outer_inner_bytes, bank, pipe, y & 1)
}

/// Byte offset of block (x, y, z) in a tiled 3D surface. `pitch_aligned` and
/// `height_aligned` are in blocks and must be multiples of 32.
pub fn tiled_offset_3d(
    x: u32,
    y: u32,
    z: u32,
    pitch_aligned: u32,
    height_aligned: u32,
    bytes_per_block_log2: u32,
) -> u64 {
    debug_assert_eq!(pitch_aligned % TILE_BLOCKS, 0);
    debug_assert_eq!(height_aligned % TILE_BLOCKS, 0);
    let (x, y, z) = (x as u64, y as u64, z as u64);
    // Wrapping: in-range sizes stay below 2^31 (see Tiled3D); out-of-range
    // ones give a meaningless offset instead of an overflow panic.
    let outer_blocks = (z >> 2)
        .wrapping_mul(height_aligned as u64 >> 4)
        .wrapping_add(y >> 4)
        .wrapping_mul(pitch_aligned as u64 >> 5)
        .wrapping_add(x >> 5)
        << 7;
    let inner_blocks = ((z & 0b11) << 5) | (((y >> 1) & 0b11) << 3) | (x & 0b111);
    let outer_inner_bytes = (outer_blocks | inner_blocks) << bytes_per_block_log2;
    let bank = ((y >> 3) ^ (z >> 2)) & 0b1;
    let pipe = ((x >> 3) & 0b11) ^ (bank << 1);
    tiled_combine(outer_inner_bytes, bank, pipe, y & 1)
}

fn block_log2(bytes_per_block: u32) -> Result<u32, Error> {
    if bytes_per_block.is_power_of_two() && bytes_per_block <= 16 {
        Ok(bytes_per_block.trailing_zeros())
    } else {
        Err(Error::BadLayout(
            "tiled bytes per block must be 1, 2, 4, 8 or 16",
        ))
    }
}

/// Bytes a tiled 2D surface of `width` x `height` blocks touches from its
/// start (Xenia's `GetTiledAddressUpperBound2D`). `pitch_blocks` is rounded
/// up to 32.
pub fn tiled_extent_2d(
    width: u32,
    height: u32,
    pitch_blocks: u32,
    bytes_per_block: u32,
) -> Result<u32, Error> {
    let log2 = block_log2(bytes_per_block)?;
    let pitch = aligned_pitch(pitch_blocks)?;
    if width == 0 || height == 0 {
        return Ok(0);
    }
    let last_tile = |v: u32| (v - 1) & !(TILE_BLOCKS - 1);
    let origin = tiled_offset_2d_wide(last_tile(width), last_tile(height), pitch, log2);
    // Within the last 32x32 tile, addressing repeats every 128x128 (1 byte
    // blocks) or 64x64 (2 byte blocks), so the tile does not end at 32x32.
    let end = origin
        + match log2 {
            0 => 0xA00,
            1 => 0xC00,
            _ => 0x400 << log2,
        };
    u32::try_from(end).map_err(|_| Error::BadLayout("tiled surface larger than 4 GiB"))
}

/// Bytes a tiled 3D surface of `width` x `height` x `depth` blocks touches
/// from its start, `height_aligned` rows (a multiple of 32) per depth
/// slice: one past the furthest block of the 32x32x4 tile the last block
/// is in, the furthest tile. `pitch_blocks` is rounded up to 32.
pub fn tiled_extent_3d(
    width: u32,
    height: u32,
    depth: u32,
    pitch_blocks: u32,
    height_aligned: u32,
    bytes_per_block: u32,
) -> Result<u32, Error> {
    let log2 = block_log2(bytes_per_block)?;
    let pitch = aligned_pitch(pitch_blocks)?;
    if width == 0 || height == 0 || depth == 0 {
        return Ok(0);
    }
    if height_aligned % TILE_BLOCKS != 0 || height_aligned < height {
        return Err(Error::BadLayout("3D slice height not whole tiles"));
    }
    let last_tile = |v: u32, size: u32| (v - 1) & !(size - 1);
    let (x0, y0) = (
        last_tile(width, TILE_BLOCKS),
        last_tile(height, TILE_BLOCKS),
    );
    let z0 = last_tile(depth, TILE_DEPTH);
    // Each field of a [`tiled_offset_3d`] address takes coordinate bits of
    // its own, so the tile's furthest block sets every field at its
    // highest: x bits 0..2, y bits 1..2 and z bits 0..1 (all of the inner
    // index), y bit 0 (y_lsb), y bit 4 (the tile's second 16-row half, the
    // higher outer index), y bit 3 that gives bank 1 against the tile's
    // slice group, and x bits 3..4 that give pipe 3 against that bank.
    let bank_row = 1 ^ ((z0 >> 2) & 1);
    let x = x0 | 0b0_1111;
    let y = y0 | 0b1_0111 | (bank_row << 3);
    let z = z0 | (TILE_DEPTH - 1);
    let end = tiled_offset_3d(x, y, z, pitch, height_aligned, log2);
    u32::try_from(end + u64::from(bytes_per_block))
        .map_err(|_| Error::BadLayout("tiled surface larger than 4 GiB"))
}

/// Reads a tiled 3D surface (laid out as [`tiled_extent_3d`] says) into
/// tightly packed rows of `width` blocks, depth slice after depth slice.
/// `src` starts at the surface's base.
pub fn detile_3d(
    src: &[u8],
    width: u32,
    height: u32,
    depth: u32,
    pitch_blocks: u32,
    height_aligned: u32,
    bytes_per_block: u32,
) -> Result<Vec<u8>, Error> {
    let pitch = check_pitch(width, pitch_blocks)?;
    let needed = tiled_extent_3d(
        width,
        height,
        depth,
        pitch_blocks,
        height_aligned,
        bytes_per_block,
    )? as usize;
    if src.len() < needed {
        return Err(Error::TooShort {
            needed,
            got: src.len(),
        });
    }
    let log2 = bytes_per_block.trailing_zeros();
    let bpb = bytes_per_block as usize;
    let mut out = Vec::with_capacity(width as usize * height as usize * depth as usize * bpb);
    for z in 0..depth {
        for y in 0..height {
            for x in 0..width {
                let at = tiled_offset_3d(x, y, z, pitch, height_aligned, log2) as usize;
                out.extend_from_slice(&src[at..at + bpb]);
            }
        }
    }
    Ok(out)
}

fn aligned_pitch(pitch_blocks: u32) -> Result<u32, Error> {
    pitch_blocks
        .checked_next_multiple_of(TILE_BLOCKS)
        .ok_or(Error::BadLayout("pitch too large"))
}

fn check_pitch(width: u32, pitch_blocks: u32) -> Result<u32, Error> {
    let pitch = aligned_pitch(pitch_blocks)?;
    if pitch < width {
        return Err(Error::BadLayout("pitch smaller than width"));
    }
    Ok(pitch)
}

/// Reads a tiled 2D surface into tightly packed rows of `width` blocks.
/// `src` starts at the surface's base; `pitch_blocks` is rounded up to 32.
pub fn detile_2d(
    src: &[u8],
    width: u32,
    height: u32,
    pitch_blocks: u32,
    bytes_per_block: u32,
) -> Result<Vec<u8>, Error> {
    let pitch = check_pitch(width, pitch_blocks)?;
    let needed = tiled_extent_2d(width, height, pitch_blocks, bytes_per_block)? as usize;
    if src.len() < needed {
        return Err(Error::TooShort {
            needed,
            got: src.len(),
        });
    }
    let log2 = bytes_per_block.trailing_zeros();
    let bpb = bytes_per_block as usize;
    let mut out = vec![0; width as usize * height as usize * bpb];
    // The low 4 address bits are x's low bits times the block size (within
    // x & 7), so a run of `run` blocks from an aligned x is contiguous.
    let run = (16 >> log2.min(4)).clamp(1, 8);
    let row = width as usize * bpb;
    for y in 0..height {
        let line = &mut out[y as usize * row..][..row];
        for x in (0..width).step_by(run as usize) {
            let at = tiled_offset_2d(x, y, pitch, log2) as usize;
            let n = run.min(width - x) as usize * bpb;
            line[x as usize * bpb..][..n].copy_from_slice(&src[at..at + n]);
        }
    }
    Ok(out)
}

/// Writes tightly packed rows of `width` blocks into the tiled surface `dst`,
/// leaving bytes no block maps to untouched (the inverse of [`detile_2d`],
/// used when the GPU resolves a render target into guest memory).
pub fn tile_2d_into(
    dst: &mut [u8],
    linear: &[u8],
    width: u32,
    height: u32,
    pitch_blocks: u32,
    bytes_per_block: u32,
) -> Result<(), Error> {
    // Pitch first: with pitch >= width, every block lies inside the extent, so
    // a 32-bit extent also bounds `width * height * bytes_per_block`.
    let pitch = check_pitch(width, pitch_blocks)?;
    let needed = tiled_extent_2d(width, height, pitch_blocks, bytes_per_block)? as usize;
    if dst.len() < needed {
        return Err(Error::TooShort {
            needed,
            got: dst.len(),
        });
    }
    let bpb = bytes_per_block as usize;
    let linear_needed = width as usize * height as usize * bpb;
    if linear.len() < linear_needed {
        return Err(Error::TooShort {
            needed: linear_needed,
            got: linear.len(),
        });
    }
    let log2 = bytes_per_block.trailing_zeros();
    for (i, block) in linear[..linear_needed].chunks_exact(bpb).enumerate() {
        let (x, y) = (i as u32 % width, i as u32 / width);
        let at = tiled_offset_2d(x, y, pitch, log2) as usize;
        dst[at..at + bpb].copy_from_slice(block);
    }
    Ok(())
}

/// Like [`tile_2d_into`] into a new zero-filled buffer of exactly
/// [`tiled_extent_2d`] bytes.
pub fn tile_2d(
    linear: &[u8],
    width: u32,
    height: u32,
    pitch_blocks: u32,
    bytes_per_block: u32,
) -> Result<Vec<u8>, Error> {
    check_pitch(width, pitch_blocks)?;
    let mut dst = vec![0; tiled_extent_2d(width, height, pitch_blocks, bytes_per_block)? as usize];
    tile_2d_into(
        &mut dst,
        linear,
        width,
        height,
        pitch_blocks,
        bytes_per_block,
    )?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The run-copying detile gives what reading every block at its
    /// tiled offset gives, for each block size and widths that end mid-run.
    #[test]
    fn detile_matches_per_block_offsets() {
        for log2 in 0..=4u32 {
            let bpb = 1usize << log2;
            for (w, h) in [(37, 5), (64, 33), (3, 2), (96, 1)] {
                let pitch = align_to_tile(w);
                let len = tiled_extent_2d(w, h, pitch, bpb as u32).unwrap() as usize;
                let src: Vec<u8> = (0..len).map(|i| (i * 7 + i / 251) as u8).collect();
                let mut want = Vec::new();
                for y in 0..h {
                    for x in 0..w {
                        let at = tiled_offset_2d(x, y, pitch, log2) as usize;
                        want.extend_from_slice(&src[at..at + bpb]);
                    }
                }
                assert_eq!(
                    detile_2d(&src, w, h, pitch, bpb as u32).unwrap(),
                    want,
                    "{bpb} {w}x{h}"
                );
            }
        }
    }

    /// Hand-computed with Tiled2D/TiledCombine from texture_address.h:
    ///   outer = ((y >> 5) * (pitch >> 5) + (x >> 5)) << 6
    ///   inner = (((y >> 1) & 7) << 3) | (x & 7)
    ///   oib   = (outer | inner) << log2
    ///   bank  = (y >> 4) & 1, pipe = ((x >> 3) & 3) ^ (((y >> 3) & 1) << 1)
    ///   addr  = (y&1)<<4 | pipe<<6 | bank<<11 | oib&15 | ((oib>>4)&1)<<5
    ///           | ((oib>>5)&7)<<8 | (oib>>8)<<12
    #[test]
    fn hand_computed_2d_offsets() {
        // 4-byte blocks (log2 = 2), pitch 64.
        // (1,0): inner 1, oib 4 -> 4.
        assert_eq!(tiled_offset_2d(1, 0, 64, 2), 4);
        // (0,1): inner 0, y_lsb 1 -> 1<<4 = 16.
        assert_eq!(tiled_offset_2d(0, 1, 64, 2), 16);
        // (0,2): inner 1<<3 = 8, oib 32 -> ((32>>5)&7)<<8 = 256.
        assert_eq!(tiled_offset_2d(0, 2, 64, 2), 256);
        // (8,0): inner 0, pipe 1 -> 1<<6 = 64.
        assert_eq!(tiled_offset_2d(8, 0, 64, 2), 64);
        // (0,8): inner 4<<3 = 32, oib 128 -> 4<<8 = 1024; pipe 0^(1<<1) = 2
        // -> 128; total 1152.
        assert_eq!(tiled_offset_2d(0, 8, 64, 2), 1152);
        // (0,16): inner 0 ((8&7)<<3), bank 1 -> 2048; pipe 0^((2&1)<<1) = 0.
        assert_eq!(tiled_offset_2d(0, 16, 64, 2), 2048);
        // (32,0): outer 1<<6 = 64, oib 256 -> (256>>8)<<12 = 4096; pipe
        // (4&3) = 0.
        assert_eq!(tiled_offset_2d(32, 0, 64, 2), 4096);
        // (0,32) with pitch 64: outer (1*2)<<6 = 128, oib 512 -> 2<<12 = 8192.
        assert_eq!(tiled_offset_2d(0, 32, 64, 2), 8192);
        // (3,5) with 1-byte blocks: inner (2<<3)|3 = 19, oib 19 -> 3 |
        // (1<<5) = 35, y_lsb 1 -> +16 = 51.
        assert_eq!(tiled_offset_2d(3, 5, 32, 0), 51);
        // (9,3) with 8-byte blocks: inner (1<<3)|1 = 9, oib 72 -> 8 |
        // ((72>>4)&1 = 0) | ((72>>5)&7 = 2)<<8 = 512 -> 520; pipe 1 -> +64;
        // y_lsb 1 -> +16; total 600.
        assert_eq!(tiled_offset_2d(9, 3, 32, 3), 600);
    }

    /// Hand-computed with Tiled3D: outer = (((z>>2)*(h>>4) + (y>>4)) *
    /// (pitch>>5) + (x>>5)) << 7, inner = ((z&3)<<5) | (((y>>1)&3)<<3) | (x&7),
    /// bank = ((y>>3) ^ (z>>2)) & 1, pipe = ((x>>3)&3) ^ (bank<<1).
    #[test]
    fn hand_computed_3d_offsets() {
        // (0,0,1), 4-byte blocks: inner 32, oib 128 -> 4<<8 = 1024.
        assert_eq!(tiled_offset_3d(0, 0, 1, 32, 32, 2), 1024);
        // (0,8,0): bank 1 -> 2048, pipe 0^2 = 2 -> 128; inner 0; total 2176.
        assert_eq!(tiled_offset_3d(0, 8, 0, 32, 32, 2), 2176);
        // (0,0,4): bank (0^1)&1 = 1, pipe 2; outer (1*2)<<7 = 256, oib 1024
        // -> 4<<12 = 16384; total 16384 + 2048 + 128 = 18560.
        assert_eq!(tiled_offset_3d(0, 0, 4, 32, 32, 2), 18560);
    }

    #[test]
    fn extent_bounds() {
        // One tile of 4-byte blocks: 0x400 << 2 = 4096.
        assert_eq!(tiled_extent_2d(32, 32, 32, 4).unwrap(), 4096);
        assert_eq!(tiled_extent_2d(1, 1, 32, 1).unwrap(), 0xA00);
        assert_eq!(tiled_extent_2d(1, 1, 32, 2).unwrap(), 0xC00);
        // Second tile row with pitch 64 starts at 8192.
        assert_eq!(
            tiled_extent_2d(64, 33, 64, 4).unwrap(),
            8192 + 0x400 * 4 + 4096
        );
        assert_eq!(tiled_extent_2d(0, 5, 32, 4).unwrap(), 0);
        assert!(tiled_extent_2d(1, 1, 32, 12).is_err());
    }

    /// Hand-computed with the Tiled3D terms of `hand_computed_3d_offsets`
    /// at the last tile's furthest block, then one block on:
    ///   addr = (y&1)<<4 | pipe<<6 | bank<<11 | oib&15 | ((oib>>4)&1)<<5
    ///          | ((oib>>5)&7)<<8 | (oib>>8)<<12
    #[test]
    fn extent_3d_bounds() {
        // 32x32x4 of 4-byte blocks: block (15, 31, 3), outer 1<<7, inner
        // 127, oib 255<<2 = 1020, bank 1, pipe 3: 16 + 192 + 2048 + 12 + 32
        // + 1792 + 12288 = 16380, + 4. One whole tile, 4096 blocks.
        assert_eq!(tiled_extent_3d(32, 32, 4, 32, 32, 4).unwrap(), 16384);
        // One 1-byte block still ends its tile: oib 255, 4095 + 1.
        assert_eq!(tiled_extent_3d(1, 1, 1, 32, 32, 1).unwrap(), 4096);
        // A fifth slice is in slice group 1, so bank 1 needs y bit 3 clear:
        // block (15, 23, 7), outer (2 + 1)<<7, oib 511<<2 = 2044 -> 32764, + 4.
        assert_eq!(tiled_extent_3d(32, 32, 5, 32, 32, 4).unwrap(), 32768);
        // Pitch 64 with only the first tile column used: outer (1 * 2)<<7,
        // oib 383<<2 = 1532 -> 5<<12 + 1792 + 32 + 12 + 2048 + 192 + 16 =
        // 24572, + 4: the end of the third 32x16x4 half tile.
        assert_eq!(tiled_extent_3d(32, 32, 1, 64, 32, 4).unwrap(), 24576);
        assert_eq!(tiled_extent_3d(0, 5, 5, 32, 32, 4).unwrap(), 0);
        assert!(tiled_extent_3d(1, 1, 1, 32, 31, 4).is_err());
    }

    /// The furthest block that `tiled_extent_3d` picks is the furthest of
    /// every block of the last tile, for each block size and tile position.
    #[test]
    fn extent_3d_is_the_last_tiles_furthest_block() {
        for log2 in 0..=4u32 {
            let bpb = 1u32 << log2;
            for (w, h, d, pitch, rows) in [
                (1, 1, 1, 32, 32),
                (37, 5, 3, 64, 32),
                (64, 33, 5, 64, 64),
                (100, 70, 9, 128, 96),
                (32, 32, 8, 32, 32),
            ] {
                let tile = |v: u32, size: u32| (v - 1) & !(size - 1);
                let (x0, y0, z0) = (tile(w, 32), tile(h, 32), tile(d, 4));
                let mut far = 0;
                for z in z0..z0 + 4 {
                    for y in y0..y0 + 32 {
                        for x in x0..x0 + 32 {
                            far = far.max(tiled_offset_3d(x, y, z, pitch, rows, log2));
                        }
                    }
                }
                assert_eq!(
                    u64::from(tiled_extent_3d(w, h, d, pitch, rows, bpb).unwrap()),
                    far + u64::from(bpb),
                    "{w}x{h}x{d} pitch {pitch} rows {rows} bpb {bpb}"
                );
            }
        }
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn round_trip_various_sizes() {
        for &(w, h, pitch, bpb) in &[
            (32, 32, 32, 4),
            (37, 5, 64, 4),
            (100, 70, 128, 1),
            (65, 33, 96, 2),
            (3, 50, 7, 8),
            (20, 9, 32, 16),
        ] {
            let linear = pattern((w * h * bpb) as usize);
            let tiled = tile_2d(&linear, w, h, pitch, bpb).unwrap();
            assert_eq!(
                detile_2d(&tiled, w, h, pitch, bpb).unwrap(),
                linear,
                "{w}x{h} bpb {bpb}"
            );
        }
    }

    #[test]
    fn every_block_lands_in_a_distinct_place() {
        // 4-byte blocks over a full 64x64 surface: offsets are a permutation
        // of all block slots.
        let mut seen = vec![false; 64 * 64];
        for y in 0..64 {
            for x in 0..64 {
                let at = tiled_offset_2d(x, y, 64, 2) as usize;
                assert_eq!(at % 4, 0);
                assert!(!seen[at / 4], "({x},{y}) collides");
                seen[at / 4] = true;
            }
        }
        assert!(seen.iter().all(|&s| s));
    }

    #[test]
    fn tile_into_keeps_other_bytes_and_checks_sizes() {
        let mut dst = vec![0xEEu8; 4096];
        tile_2d_into(&mut dst, &[1, 2, 3, 4], 1, 1, 32, 4).unwrap();
        assert_eq!(&dst[..5], &[1, 2, 3, 4, 0xEE]);
        assert!(matches!(
            detile_2d(&[0; 10], 1, 1, 32, 4),
            Err(Error::TooShort { .. })
        ));
        assert!(matches!(
            tile_2d(&[0; 3], 1, 1, 32, 4),
            Err(Error::TooShort { .. })
        ));
        assert_eq!(
            detile_2d(&[0; 8192], 40, 1, 32, 4),
            Err(Error::BadLayout("pitch smaller than width"))
        );
    }

    #[test]
    fn hostile_sizes_are_errors_not_panics() {
        assert_eq!(
            tiled_extent_2d(1, 1, u32::MAX, 4),
            Err(Error::BadLayout("pitch too large"))
        );
        // Offsets past 4 GiB used to be truncated to 32 bits, giving a small
        // extent and then an out-of-bounds index while detiling.
        assert_eq!(
            tiled_extent_2d(1 << 20, 1 << 20, 1 << 20, 16),
            Err(Error::BadLayout("tiled surface larger than 4 GiB"))
        );
        assert!(detile_2d(&[0; 64], u32::MAX, u32::MAX, u32::MAX - 64, 16).is_err());
        assert!(tile_2d(&[0; 64], u32::MAX, 2, 32, 4).is_err());
        let _ = tiled_offset_3d(u32::MAX, u32::MAX, u32::MAX, 0xFFFF_FFE0, 0xFFFF_FFE0, 4);
    }
}
