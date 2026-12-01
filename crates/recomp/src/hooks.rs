//! The per-game file, `games/<sha256 of the executable>/hooks.toml`.
//!
//! Holds only what our own analysis needs help with and the hook roles, by
//! guest address. Format is documented in `games/README.md`.

use crate::xex::{err, Error, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Role of the C library's setjmp: functions that call it are built to
/// resume after a longjmp.
pub const SETJMP: &str = "setjmp";
/// Role of the C library's longjmp: built as the runtime's unwind to the
/// frame of the matching setjmp call.
pub const LONGJMP: &str = "longjmp";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    /// SHA-256 of the executable, lowercase hex; checked when present.
    pub sha256: Option<String>,
    /// Role name to guest function address.
    #[serde(default)]
    pub hooks: BTreeMap<String, u32>,
    /// Role name to the guest address of a piece of the game's data, or of a
    /// place in its code the host compares with (where a call returns).
    /// Unlike `hooks`, these are not function starts.
    #[serde(default)]
    pub data: BTreeMap<String, u32>,
    #[serde(default)]
    pub functions: Functions,
    #[serde(default)]
    pub jump_tables: Vec<JumpTableOverride>,
    /// Ranges inside code sections that hold data, not instructions.
    #[serde(default)]
    pub not_code: Vec<Range>,
    #[serde(default)]
    pub draw: Draw,
}

/// Drawing changes the player's `[draw]` settings can turn on.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Draw {
    /// Pixel shader constants set when the player turns the distance blur
    /// off (`[draw] distance_blur = false`).
    #[serde(default)]
    pub no_distance_blur: Vec<PsConstant>,
}

/// One float constant of one pixel shader, set to `value` for every draw
/// with that shader.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PsConstant {
    /// The shader's hash as the drawer's texture log prints it: 16 hex
    /// digits (a string, as TOML integers stop at 2^63).
    pub ps: String,
    /// The pixel stage's float constant, 0..=255.
    pub c: u32,
    pub value: [f32; 4],
}

/// Hex digits of a shader hash, a `u64`.
const HASH_DIGITS: usize = 16;
/// Float constants of the pixel stage: c0..=c255.
const PS_FLOAT_CONSTANTS: u32 = 256;

impl PsConstant {
    /// The shader hash `ps` as a number.
    pub fn hash(&self) -> Option<u64> {
        let hex = self.ps.bytes().all(|b| b.is_ascii_hexdigit());
        let digits = self.ps.len() == HASH_DIGITS && hex;
        digits
            .then(|| u64::from_str_radix(&self.ps, 16).ok())
            .flatten()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Functions {
    /// Function starts analysis missed.
    #[serde(default)]
    pub extra: Vec<u32>,
    /// Functions whose end analysis gets wrong: `[start, end)`.
    #[serde(default)]
    pub bounds: Vec<Range>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Range {
    pub start: u32,
    pub end: u32,
}

impl Range {
    pub fn contains(&self, a: u32) -> bool {
        a >= self.start && a < self.end
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JumpTableOverride {
    /// Address of the `bctr` that uses the table.
    pub bctr: u32,
    pub targets: Vec<u32>,
    pub default: Option<u32>,
}

impl Hooks {
    /// Parses a hooks file for the executable with SHA-256 `sha256`.
    pub fn parse(text: &str, sha256: &str) -> Result<Hooks> {
        let h: Hooks = toml::from_str(text).map_err(|e| Error(format!("hooks.toml: {e}")))?;
        if let Some(s) = &h.sha256 {
            if !s.eq_ignore_ascii_case(sha256) {
                return err(format!("hooks.toml is for executable {s}, not {sha256}"));
            }
        }
        for r in h.functions.bounds.iter().chain(&h.not_code) {
            if r.end <= r.start {
                return err(format!(
                    "hooks.toml: empty range {:#x}..{:#x}",
                    r.start, r.end
                ));
            }
        }
        // One without the other builds frames nothing unwinds to, or a
        // longjmp that finds no frame.
        if h.hooks.contains_key(SETJMP) != h.hooks.contains_key(LONGJMP) {
            return err(format!(
                "hooks.toml: the roles {SETJMP} and {LONGJMP} go together; name both or neither"
            ));
        }
        for p in &h.draw.no_distance_blur {
            if p.hash().is_none() || p.c >= PS_FLOAT_CONSTANTS {
                return err(format!(
                    "hooks.toml: pixel shader constant {} c{} is not 16 hex digits and a constant 0..=255",
                    p.ps, p.c
                ));
            }
        }
        Ok(h)
    }

    /// Where the hooks file for `sha256` lives under `games_dir`.
    pub fn path(games_dir: &Path, sha256: &str) -> PathBuf {
        games_dir.join(sha256).join("hooks.toml")
    }

    pub fn is_data(&self, addr: u32) -> bool {
        self.not_code.iter().any(|r| r.contains(addr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_documented_example_and_checks_hash() {
        let text = r#"
            sha256 = "ABCD"
            [hooks]
            main_loop_tick = 0x82000000
            [functions]
            extra = [0x82000300]
            bounds = [{ start = 0x82000400, end = 0x82000440 }]
            [[jump_tables]]
            bctr = 0x82000500
            targets = [0x82000510, 0x82000520]
            default = 0x82000530
            [[not_code]]
            start = 0x82000600
            end = 0x82000700
        "#;
        let h = Hooks::parse(text, "abcd").unwrap();
        assert_eq!(h.hooks["main_loop_tick"], 0x8200_0000);
        assert_eq!(h.functions.extra, [0x8200_0300]);
        assert_eq!(h.jump_tables[0].targets.len(), 2);
        assert!(h.is_data(0x8200_0600) && !h.is_data(0x8200_0700));
        assert!(Hooks::parse(text, "ffff").is_err());
        assert!(Hooks::parse("typo = 1", "").is_err());
        assert!(Hooks::parse("[[not_code]]\nstart = 2\nend = 1", "").is_err());
    }

    #[test]
    fn setjmp_and_longjmp_go_together() {
        let both = "[hooks]\nsetjmp = 0x82000000\nlongjmp = 0x82000100";
        let h = Hooks::parse(both, "").unwrap();
        assert_eq!(
            (h.hooks[SETJMP], h.hooks[LONGJMP]),
            (0x8200_0000, 0x8200_0100)
        );
        assert!(Hooks::parse("[hooks]\nsetjmp = 0x82000000", "").is_err());
        assert!(Hooks::parse("[hooks]\nlongjmp = 0x82000100", "").is_err());
    }

    #[test]
    fn parses_draw_constants_and_rejects_bad_ones() {
        let entry = |ps: &str, c: u32| {
            format!(
                "[[draw.no_distance_blur]]\nps = \"{ps}\"\nc = {c}\nvalue = [0.0, 0.5, 1.0, 0.0]"
            )
        };
        let h = Hooks::parse(&entry("F3b68fa3e0c8c045", 211), "").unwrap();
        let p = &h.draw.no_distance_blur[0];
        assert_eq!(
            (p.hash(), p.c, p.value),
            (Some(0xF3B6_8FA3_E0C8_C045), 211, [0.0, 0.5, 1.0, 0.0])
        );
        assert!(
            Hooks::parse(&entry("f3b68fa3e0c8c04", 1), "").is_err(),
            "15 digits"
        );
        assert!(
            Hooks::parse(&entry("f3b68fa3e0c8c04g", 1), "").is_err(),
            "not hex"
        );
        assert!(
            Hooks::parse(&entry("+3b68fa3e0c8c045", 1), "").is_err(),
            "sign"
        );
        assert!(
            Hooks::parse(&entry("f3b68fa3e0c8c045", 256), "").is_err(),
            "past c255"
        );
        assert!(Hooks::parse("[draw]\nblur = 1", "").is_err(), "unknown key");
        assert!(Hooks::parse("", "")
            .unwrap()
            .draw
            .no_distance_blur
            .is_empty());
    }
}
