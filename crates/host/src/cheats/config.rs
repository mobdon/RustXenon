//! The cheat menu's own file, `cheats.toml` in its mod folder: the vehicles
//! it spawns, the weapons each level gives and the game's vehicle colour
//! names. It sits beside the player's games, not in git, because the names
//! and numbers in it are the game's.
//!
//! ```toml
//! text_key = "KEY"         # the game's text key for one literal string
//! helmets = 4              # motorbike helmet looks the player's model has
//! accent = [240, 160, 0]   # the menu's own colour: red, green, blue
//! [[colours]]              # in the order of the game's colour numbers
//! name = "black"
//! rgb = [0, 0, 0]          # shown as a swatch beside the name
//! [[vehicles]]
//! name = "Shown in the menu"
//! model = "model_name"     # as the game's vehicle data spells it
//! [[weapons]]
//! name = "Level 1"
//! give = [{ weapon = 1, ammo = 100 }]
//! ```
//!
//! The menu needs `text_key` to draw text; every other key is optional. A
//! bad entry is a warning and is left out.

use serde::Deserialize;

/// Longest shown name, so a row fits the menu's width.
const MAX_NAME: usize = 24;
/// Longest model name the game's vehicle data uses, with room to spare.
const MAX_MODEL: usize = 32;
/// Colour numbers are one byte in the game's vehicle data.
const MAX_COLOURS: usize = 256;
/// The game copies a text key into this many bytes, its closing zero
/// included.
const MAX_KEY: usize = 16;
/// More helmet looks than any model has; a larger number is a typo.
const MAX_HELMETS: u32 = 32;
/// Ammunition the game's counters hold comfortably.
const MAX_AMMO: u32 = 9999;
/// Weapon type numbers are small; anything larger is a typo.
const MAX_WEAPON: u32 = 255;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Config {
    /// The game's text key whose text is one literal string; the menu
    /// draws every line through it. Empty: not given.
    pub text_key: String,
    /// Vehicle colours by number; none: no colour rows.
    pub colours: Vec<Colour>,
    /// Motorbike helmet looks to choose from; 0: no helmet row.
    pub helmets: u32,
    /// The menu's highlight colour (red, green, blue); none: its default.
    pub accent: Option<[u8; 3]>,
    pub vehicles: Vec<Vehicle>,
    pub weapons: Vec<WeaponSet>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Colour {
    pub name: String,
    /// Red, green, blue.
    pub rgb: [u8; 3],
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
    text_key: String,
    #[serde(default)]
    colours: Vec<Colour>,
    #[serde(default)]
    helmets: u32,
    accent: Option<[u8; 3]>,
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
    let key = file.text_key;
    if key.len() < MAX_KEY && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        out.text_key = key;
    } else {
        warn.push(format!(
            "cheats.toml: text_key must be under {MAX_KEY} letters, digits and _"
        ));
    }
    if file.colours.len() <= MAX_COLOURS {
        // A colour's place is its number, so one with a bad name stays,
        // without the name.
        for (i, mut colour) in file.colours.into_iter().enumerate() {
            if let Err(e) = shown_name(&colour.name) {
                warn.push(format!("cheats.toml: colour {i} {:?}: {e}", colour.name));
                colour.name = String::new();
            }
            out.colours.push(colour);
        }
    } else {
        warn.push(format!("cheats.toml: more than {MAX_COLOURS} colours"));
    }
    if file.helmets <= MAX_HELMETS {
        out.helmets = file.helmets;
    } else {
        warn.push(format!("cheats.toml: helmets is above {MAX_HELMETS}"));
    }
    out.accent = file.accent;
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
            colours = [{ name = "black", rgb = [0, 0, 0] }, { name = "white", rgb = [255, 255, 255] }]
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
        assert_eq!(c.colours[1].name, "white");
        assert_eq!(c.colours[1].rgb, [255, 255, 255]);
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
    fn the_documented_example_parses() {
        let doc = include_str!("config.rs");
        let example: String = doc
            .lines()
            .skip_while(|l| !l.contains("```toml"))
            .skip(1)
            .take_while(|l| !l.contains("```"))
            .map(|l| format!("{}\n", l.trim_start_matches("//!")))
            .collect();
        let mut warn = Vec::new();
        let c = parse(&example, &mut warn);
        assert_eq!(warn, Vec::<String>::new());
        assert_eq!((c.text_key.as_str(), c.helmets), ("KEY", 4));
        assert_eq!(c.accent, Some([240, 160, 0]));
        assert_eq!(
            (c.colours.len(), c.vehicles.len(), c.weapons.len()),
            (1, 1, 1)
        );
    }

    #[test]
    fn limits_hold_at_the_edge_and_one_past_it() {
        let n = |text: &str| {
            let mut warn = Vec::new();
            (parse(text, &mut warn), warn.len())
        };
        assert_eq!(n("helmets = 32").0.helmets, 32);
        assert_eq!(n("text_key = \"ABCDEFGHIJKLMNO\"").1, 0);
        assert_eq!(n("text_key = \"ABCDEFGHIJKLMNOP\"").1, 1);
        assert_eq!(n("text_key = \"A B\"").1, 1);
        let vehicle = |name: &str, model: &str| {
            n(&format!(
                "[[vehicles]]\nname = \"{name}\"\nmodel = \"{model}\""
            ))
            .1
        };
        assert_eq!(vehicle(&"n".repeat(24), &"m".repeat(32)), 0);
        assert_eq!(vehicle(&"n".repeat(25), "m"), 1);
        assert_eq!(vehicle("n", &"m".repeat(33)), 1);
        assert_eq!(vehicle("n", ""), 1);
        assert_eq!(vehicle("caf\u{e9}", "m"), 1);
        let weapon = |weapon: u32, ammo: u32| {
            let give = format!("give = [{{ weapon = {weapon}, ammo = {ammo} }}]");
            n(&format!("[[weapons]]\nname = \"w\"\n{give}")).1
        };
        assert_eq!(weapon(255, 9999), 0);
        assert_eq!(weapon(256, 1), 1);
        assert_eq!(weapon(1, 10_000), 1);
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
            helmets = 33
            colours = [{ name = "red", rgb = [255, 0, 0] }, { name = "~b~blue", rgb = [0, 0, 255] }]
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
        let names: Vec<&str> = c.colours.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            ["red", ""],
            "a colour with a bad name keeps its place"
        );
        assert_eq!(c.colours[1].rgb, [0, 0, 255]);
        assert_eq!(c.vehicles.len(), 1);
        assert_eq!(c.weapons.len(), 1);
        assert_eq!(c.helmets, 0);
        assert_eq!(warn.len(), 6, "{warn:?}");
        assert!(warn.iter().any(|w| w.contains("\"Bad model\"")));
    }

    #[test]
    fn unreadable_or_mistyped_file_says_so() {
        let mut warn = Vec::new();
        assert_eq!(parse("colours = [", &mut warn), Config::default());
        // A colour value outside a byte is a mistyped file too.
        let big = "colours = [{ name = \"x\", rgb = [0, 0, 256] }]";
        assert_eq!(parse(big, &mut warn), Config::default());
        warn.pop();
        assert_eq!(parse("colour = 5", &mut warn), Config::default());
        assert_eq!(warn.len(), 2);
        assert!(warn[1].contains("colour"), "{warn:?}");
        let one = "{ name = \"c\", rgb = [1, 2, 3] },";
        let many = format!("colours = [{}]", one.repeat(MAX_COLOURS + 1));
        assert!(parse(&many, &mut warn).colours.is_empty());
        assert!(warn[2].contains("more than"), "{warn:?}");
    }
}
