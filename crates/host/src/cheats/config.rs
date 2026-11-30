//! The cheat menu's own file, `cheats.toml` in its mod folder: the vehicles
//! it spawns, the weapons each level gives and how many vehicle colours the
//! game has. It sits beside the player's games, not in git, because the
//! names and numbers in it are the game's.
//!
//! ```toml
//! colours = 100            # colour numbers run 0 to colours - 1
//! [[vehicles]]
//! name = "Shown in the menu"
//! model = "model name in the game's vehicle data"
//! [[weapons]]
//! name = "Level 1"
//! give = [{ weapon = 1, ammo = 100 }]
//! ```
//!
//! Every key is optional; a bad entry is a warning and is left out, so the
//! menu always opens.

use serde::Deserialize;

/// Longest shown name, so a row fits the menu's width.
const MAX_NAME: usize = 24;
/// Longest model name the game's vehicle data uses, with room to spare.
const MAX_MODEL: usize = 32;
/// Colour numbers are one byte in the game's vehicle data.
const MAX_COLOURS: u32 = 256;
/// Ammunition the game's counters hold comfortably.
const MAX_AMMO: u32 = 9999;
/// Weapon type numbers are small; anything larger is a typo.
const MAX_WEAPON: u32 = 255;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Config {
    /// 0: no colour rows.
    pub colours: u32,
    pub vehicles: Vec<Vehicle>,
    pub weapons: Vec<WeaponSet>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Vehicle {
    pub name: String,
    pub model: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WeaponSet {
    pub name: String,
    pub give: Vec<Weapon>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Weapon {
    pub weapon: u32,
    pub ammo: u32,
}

/// The file as written, before checks.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    colours: u32,
    #[serde(default)]
    vehicles: Vec<Vehicle>,
    #[serde(default)]
    weapons: Vec<WeaponSet>,
}

/// Parses `text`; each problem is pushed to `warn` and its entry left out.
pub fn parse(text: &str, warn: &mut Vec<String>) -> Config {
    let file: File = match toml::from_str(text) {
        Ok(f) => f,
        Err(e) => {
            warn.push(format!("cheats.toml: {e}; using none of it"));
            return Config::default();
        }
    };
    let mut out = Config::default();
    if file.colours <= MAX_COLOURS {
        out.colours = file.colours;
    } else {
        warn.push(format!("cheats.toml: colours is above {MAX_COLOURS}"));
    }
    for v in file.vehicles {
        match shown_name(&v.name).and_then(|_| model_name(&v.model)) {
            Ok(()) => out.vehicles.push(v),
            Err(e) => warn.push(format!("cheats.toml: vehicle {:?}: {e}", v.name)),
        }
    }
    for w in file.weapons {
        let bad = w
            .give
            .iter()
            .find(|g| g.weapon > MAX_WEAPON || g.ammo > MAX_AMMO);
        let checked = shown_name(&w.name).and_then(|_| match bad {
            Some(g) => Err(format!(
                "weapon {} with {} ammo: weapon is at most {MAX_WEAPON}, ammo at most {MAX_AMMO}",
                g.weapon, g.ammo
            )),
            None => Ok(()),
        });
        match checked {
            Ok(()) => out.weapons.push(w),
            Err(e) => warn.push(format!("cheats.toml: weapons {:?}: {e}", w.name)),
        }
    }
    out
}

/// A name the game's font can show in one row: printable ASCII without the
/// game's text-format marker `~`.
fn shown_name(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > MAX_NAME {
        return Err(format!("name must be 1 to {MAX_NAME} characters"));
    }
    if !s.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b'~') {
        return Err("name must be plain letters, digits and punctuation, without ~".into());
    }
    Ok(())
}

fn model_name(s: &str) -> Result<(), String> {
    if s.is_empty() || s.len() > MAX_MODEL {
        return Err(format!("model must be 1 to {MAX_MODEL} characters"));
    }
    if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("model must be letters, digits and _".into());
    }
    Ok(())
}

/// The game's hash of a model name: Jenkins' one-at-a-time hash over the
/// name with A to Z folded to lower case, as the game folds them.
pub fn model_hash(name: &str) -> u32 {
    let mut h: u32 = 0;
    for b in name.bytes() {
        h = h.wrapping_add(b.to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_hash_is_one_at_a_time_case_folded() {
        // Published test vectors of the one-at-a-time hash.
        assert_eq!(model_hash("a"), 0xca2e_9442);
        assert_eq!(
            model_hash("The quick brown fox jumps over the lazy dog"),
            model_hash("the quick brown fox jumps over the lazy dog")
        );
        assert_eq!(model_hash("abc"), 0xed13_1f5b);
        assert_eq!(model_hash("ABC"), 0xed13_1f5b);
        assert_eq!(model_hash(""), 0);
    }

    #[test]
    fn reads_a_full_file() {
        let text = r#"
            colours = 100
            [[vehicles]]
            name = "Fast car"
            model = "fastcar"
            [[weapons]]
            name = "Level 1"
            give = [{ weapon = 7, ammo = 200 }, { weapon = 12, ammo = 500 }]
        "#;
        let mut warn = Vec::new();
        let c = parse(text, &mut warn);
        assert_eq!(warn, Vec::<String>::new());
        assert_eq!(c.colours, 100);
        assert_eq!(c.vehicles[0].model, "fastcar");
        assert_eq!(
            c.weapons[0].give[1],
            Weapon {
                weapon: 12,
                ammo: 500
            }
        );
    }

    #[test]
    fn empty_file_is_an_empty_menu() {
        let mut warn = Vec::new();
        assert_eq!(parse("", &mut warn), Config::default());
        assert!(warn.is_empty());
    }

    #[test]
    fn bad_entries_are_left_out_with_a_reason() {
        let text = r#"
            colours = 1000
            [[vehicles]]
            name = "Good"
            model = "good_1"
            [[vehicles]]
            name = "Bad model"
            model = "has space"
            [[vehicles]]
            name = "~r~red"
            model = "red"
            [[vehicles]]
            name = ""
            model = "empty"
            [[weapons]]
            name = "Too much"
            give = [{ weapon = 7, ammo = 100000 }]
            [[weapons]]
            name = "Fine"
            give = []
        "#;
        let mut warn = Vec::new();
        let c = parse(text, &mut warn);
        assert_eq!(c.colours, 0);
        assert_eq!(c.vehicles.len(), 1);
        assert_eq!(c.weapons.len(), 1);
        assert_eq!(warn.len(), 5, "{warn:?}");
        assert!(warn.iter().any(|w| w.contains("\"Bad model\"")));
    }

    #[test]
    fn unreadable_or_mistyped_file_says_so() {
        let mut warn = Vec::new();
        assert_eq!(parse("colours = [", &mut warn), Config::default());
        assert_eq!(parse("colour = 5", &mut warn), Config::default());
        assert_eq!(warn.len(), 2);
        assert!(warn[1].contains("colour"), "{warn:?}");
    }
}
