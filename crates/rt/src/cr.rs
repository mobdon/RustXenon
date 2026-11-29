//! Condition register helpers on the register's value.
//!
//! Translated code updates the condition register as `c.cr = cr::..(c.cr, ..)`
//! rather than through `Context` methods, so the register is named in the
//! text like any other: the recompiler can then keep it in a Rust local
//! (`emit::promote`), and the host compiler drops field updates that are
//! overwritten before anything reads them.
//!
//! Field `n` (0..8) is four bits, field 0 the top nibble; bit `i` counts from
//! the most significant bit, as PowerPC numbers them.

use crate::cpu::{EQ, GT, LT};

/// Field `n` as its 4-bit value (LT, GT, EQ, SO).
#[inline]
pub fn field(cr: u32, n: usize) -> u32 {
    debug_assert!(n < 8);
    (cr >> (28 - 4 * n)) & 0xF
}

/// `cr` with field `n` replaced by the low four bits of `value`.
#[inline]
pub fn set_field(cr: u32, n: usize, value: u32) -> u32 {
    debug_assert!(n < 8);
    let shift = 28 - 4 * n;
    (cr & !(0xF << shift)) | ((value & 0xF) << shift)
}

/// Bit `i`.
#[inline]
pub fn bit(cr: u32, i: u32) -> bool {
    cr >> (31 - i) & 1 != 0
}

/// `cr` with bit `i` set to `b`.
#[inline]
pub fn set_bit(cr: u32, i: u32, b: bool) -> u32 {
    let m = 1u32 << (31 - i);
    if b {
        cr | m
    } else {
        cr & !m
    }
}

/// LT, GT or EQ for `a` against `b`.
#[inline]
fn order<T: Ord>(a: T, b: T) -> u32 {
    match a.cmp(&b) {
        std::cmp::Ordering::Less => LT,
        std::cmp::Ordering::Greater => GT,
        std::cmp::Ordering::Equal => EQ,
    }
}

/// Signed comparison into field `n`, with the summary-overflow copy `so`.
#[inline]
pub fn cmp_s(cr: u32, so: bool, n: usize, a: i64, b: i64) -> u32 {
    set_field(cr, n, order(a, b) | so as u32)
}

/// Unsigned comparison into field `n`, with the summary-overflow copy `so`.
#[inline]
pub fn cmp_u(cr: u32, so: bool, n: usize, a: u64, b: u64) -> u32 {
    set_field(cr, n, order(a, b) | so as u32)
}

/// Record form: CR0 from the low 32 bits of the result compared with zero,
/// as titles expect (a C runtime stream count stored as -1 and reloaded
/// zero-extended must still test negative after `addic.`).
#[inline]
pub fn rec(cr: u32, so: bool, v: u64) -> u32 {
    cmp_s(cr, so, 0, v as i32 as i64, 0)
}

/// `mtcrf`: `cr` with the fields selected by `mask` (bit 7 = field 0)
/// taken from `v`.
#[inline]
pub fn mtcrf(cr: u32, mask: u32, v: u32) -> u32 {
    let m = (0..8)
        .filter(|i| mask >> (7 - i) & 1 != 0)
        .fold(0u32, |m, i| m | 0xF << (28 - 4 * i));
    (cr & !m) | (v & m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::SO;

    #[test]
    fn fields_and_bits_round_trip() {
        let cr = set_field(set_field(0, 0, LT), 7, EQ);
        assert_eq!(cr, 0x8000_0002);
        assert_eq!((field(cr, 0), field(cr, 7)), (LT, EQ));
        assert!(bit(cr, 0) && bit(cr, 30) && !bit(cr, 1));
        assert_eq!(set_bit(set_bit(cr, 0, false), 31, true), 0x0000_0003);
        // Only the low four bits of a field value land.
        assert_eq!(set_field(0, 3, 0x1F), 0x000F_0000);
    }

    #[test]
    fn compares_copy_summary_overflow() {
        assert_eq!(cmp_s(0, false, 6, -1, 0), LT << 4);
        assert_eq!(cmp_u(0, false, 6, u64::MAX, 0), GT << 4);
        assert_eq!(cmp_s(0xFFFF_FFFF, true, 0, 5, 5) >> 28, EQ | SO);
        // Other fields are kept.
        assert_eq!(cmp_u(0x0F00_0000, false, 0, 1, 2), 0x8F00_0000);
    }

    #[test]
    fn record_compares_the_low_32_bits() {
        assert_eq!(field(rec(0, false, 0x8000_0000), 0), LT);
        assert_eq!(field(rec(0, false, 0xFFFF_FFFF_0000_0000), 0), EQ);
        // 0xFFFFFFFF loaded by lwz, minus one.
        assert_eq!(field(rec(0, false, 0x0000_0000_FFFF_FFFE), 0), LT);
    }

    #[test]
    fn mtcrf_replaces_only_masked_fields() {
        assert_eq!(mtcrf(0x1234_5678, 0x81, 0xABCD_EF09), 0xA234_5679);
        assert_eq!(mtcrf(0x1234_5678, 0, u32::MAX), 0x1234_5678);
        assert_eq!(mtcrf(0x1234_5678, 0xFF, 0), 0);
    }
}
