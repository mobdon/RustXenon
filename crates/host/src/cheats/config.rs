//! The cheat menu's own file, `cheats.toml` in its mod folder: the vehicles
//! it spawns, the models the player can take, the weapons each level gives
//! and the game's vehicle colour names. It sits beside the player's games, not in git, because the names
//! and numbers in it are the game's.
//!
//! ```toml
//! text_key = "KEY"         # the game's text key for one literal string
//! helmets = 4              # motorbike helmet looks the player's model has
//! accent = [240, 160, 0]   # the menu's own colour: red, green, blue
//! waypoint_sprite = 1      # the sprite number of the map's waypoint marker
//! explosive_bullets_pack = 1  # the add-on pack whose bullets may explode
//! [[colours]]              # in the order of the game's colour numbers
//! name = "black"
//! rgb = [0, 0, 0]          # shown as a swatch beside the name
//! [[vehicles]]
//! name = "Shown in the menu"
//! model = "model_name"     # as the game's vehicle data spells it
//! [[models]]               # looks the player can take
//! name = "Shown in the menu"
//! model = "model_name"     # as the game's character data spells it
//! [[weapons]]
//! name = "Level 1"
//! give = [{ weapon = 1, ammo = 100 }]
//! [[game_cheats]]          # the game's own built-in cheats, as rows
//! name = "Shown in the menu"
//! number = 3               # the cheat's number in the game's own list
//! flag = 0x82000000        # for one that stays on: the byte in the game's
//!                          # memory that is not 0 while it is on
//! ```
//!
//! The menu needs `text_key` to draw text; every other key is optional. A
//! bad entry is a warning and is left out.
//!
//! A game with add-on packs has one more file for each pack,
//! `cheats-pack<n>.toml` for pack number `n`, in the same form. While the game runs that pack the
//! menu adds the file's vehicles, models, weapon sets and game cheats to the
//! main file's; nothing else is read from it.
//!
//! A build from before `game_cheats` refuses a `cheats.toml` that lists
//! them, as it does any key it does not know, and runs without the menu.
//! Where such a build shares the mod folder, list them in the packs' files
//! only: it never reads those.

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
/// Map sprite numbers are small too.
const MAX_SPRITE: u32 = 255;
/// The game has this many built-in cheats, numbered from 0. It does not
/// check a number it is asked to run: a higher one would call past its list.
const GAME_CHEATS: u32 = 32;
/// Most game cheat rows: with them the Weapons tab is no longer than the
/// Player tab, the longest the menu's text block was sized for.
pub const MAX_GAME_CHEATS: usize = 6;
/// Longest game cheat name. It is drawn as its row's name, and has to end
/// before the column the row's On or Off starts in.
const MAX_ROW_NAME: usize = 20;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    /// The sprite number of the map marker the player sets as a waypoint;
    /// none: no teleport row.
    pub waypoint_sprite: Option<u32>,
    /// The add-on pack whose bullets the game lets explode; none: no
    /// explosive bullets row.
    pub explosive_bullets_pack: Option<u32>,
    pub vehicles: Vec<Model>,
    /// Looks the player can take; none: no model row.
    pub models: Vec<Model>,
    pub weapons: Vec<WeaponSet>,
    pub game_cheats: Vec<GameCheat>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Colour {
    pub name: String,
    /// Red, green, blue.
    pub rgb: [u8; 3],
}

/// A model of the game's by name: a vehicle to spawn, or a look for the
/// player.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub name: String,
    pub model: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WeaponSet {
    pub name: String,
    pub give: Vec<Weapon>,
}

/// One of the game's own built-in cheats, offered as a row.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GameCheat {
    pub name: String,
    /// The cheat's number in the game's own list.
    pub number: u32,
    /// For a cheat that stays on: the guest address of the byte that is not
    /// 0 while it is on, so its row shows the truth. None: the row only
    /// runs the cheat.
    pub flag: Option<u32>,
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
    waypoint_sprite: Option<u32>,
    explosive_bullets_pack: Option<u32>,
    #[serde(default)]
    vehicles: Vec<Model>,
    #[serde(default)]
    models: Vec<Model>,
    #[serde(default)]
    weapons: Vec<WeaponSet>,
    #[serde(default)]
    game_cheats: Vec<GameCheat>,
}

impl Config {
    /// Whether the file gave anything but vehicles, models, weapon sets and
    /// game cheats, the lists [`Config::add`] takes from a pack's file.
    pub fn has_other_keys(&self) -> bool {
        let lists = Config {
            vehicles: self.vehicles.clone(),
            models: self.models.clone(),
            weapons: self.weapons.clone(),
            game_cheats: self.game_cheats.clone(),
            ..Config::default()
        };
        *self != lists
    }

    /// Adds an add-on pack's vehicles, models, weapon sets and game cheats
    /// after this file's own. Returns how many of the pack's game cheats were
    /// left out, as past [`MAX_GAME_CHEATS`].
    pub fn add(&mut self, pack: Config) -> usize {
        self.vehicles.extend(pack.vehicles);
        self.models.extend(pack.models);
        self.weapons.extend(pack.weapons);
        self.game_cheats.extend(pack.game_cheats);
        let all = self.game_cheats.len();
        self.game_cheats.truncate(MAX_GAME_CHEATS);
        all - self.game_cheats.len()
    }
}

/// Parses `text`; each problem is pushed to `warn` and its entry left out.
pub fn parse(text: &str, warn: &mut Vec<String>) -> Config {
    let file: File = match toml::from_str(text) {
        Ok(f) => f,
        Err(e) => {
            warn.push(format!("{e}; using none of it"));
            return Config::default();
        }
    };
    let mut out = Config::default();
    let key = file.text_key;
    if key.len() < MAX_KEY && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        out.text_key = key;
    } else {
        warn.push(format!(
            "text_key must be under {MAX_KEY} letters, digits and _"
        ));
    }
    if file.colours.len() <= MAX_COLOURS {
        // A colour's place is its number, so one with a bad name stays,
        // without the name.
        for (i, mut colour) in file.colours.into_iter().enumerate() {
            if let Err(e) = shown_name(&colour.name) {
                warn.push(format!("colour {i} {:?}: {e}", colour.name));
                colour.name = String::new();
            }
            out.colours.push(colour);
        }
    } else {
        warn.push(format!("more than {MAX_COLOURS} colours"));
    }
    if file.helmets <= MAX_HELMETS {
        out.helmets = file.helmets;
    } else {
        warn.push(format!("helmets is above {MAX_HELMETS}"));
    }
    out.accent = file.accent;
    if file.waypoint_sprite.is_some_and(|s| s > MAX_SPRITE) {
        warn.push(format!("waypoint_sprite is above {MAX_SPRITE}"));
    } else {
        out.waypoint_sprite = file.waypoint_sprite;
    }
    out.explosive_bullets_pack = file.explosive_bullets_pack;
    out.vehicles = checked_models(file.vehicles, "vehicle", warn);
    out.models = checked_models(file.models, "model", warn);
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
            Err(e) => warn.push(format!("weapons {:?}: {e}", w.name)),
        }
    }
    for g in file.game_cheats {
        let checked = shown_name(&g.name).and_then(|_| {
            if g.name.len() > MAX_ROW_NAME {
                Err(format!(
                    "name must be at most {MAX_ROW_NAME} characters, to end before On or Off"
                ))
            } else if g.name.contains("  ") {
                // The menu splits a row at two spaces: name, then choice.
                Err("name must not have two spaces together".into())
            } else if g.number >= GAME_CHEATS {
                Err(format!("number must be under {GAME_CHEATS}"))
            } else if out.game_cheats.len() == MAX_GAME_CHEATS {
                Err(format!("more than {MAX_GAME_CHEATS} game cheats"))
            } else {
                Ok(())
            }
        });
        match checked {
            Ok(()) => out.game_cheats.push(g),
            Err(e) => warn.push(format!("game cheat {:?}: {e}", g.name)),
        }
    }
    out
}

/// The entries of `list` with a name the menu can show and a model name the
/// game could have; each other one is a warning naming it as a `what`.
fn checked_models(list: Vec<Model>, what: &str, warn: &mut Vec<String>) -> Vec<Model> {
    let mut out = Vec::new();
    for m in list {
        match shown_name(&m.name).and_then(|_| model_name(&m.model)) {
            Ok(()) => out.push(m),
            Err(e) => warn.push(format!("{what} {:?}: {e}", m.name)),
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
        assert_eq!(
            (c.waypoint_sprite, c.explosive_bullets_pack),
            (Some(1), Some(1))
        );
        assert_eq!(
            c.models, c.vehicles,
            "the same name and model in the example"
        );
        let cheat = GameCheat {
            name: "Shown in the menu".into(),
            number: 3,
            flag: Some(0x8200_0000),
        };
        assert_eq!(c.game_cheats, [cheat]);
    }

    /// `text` parsed, and its warnings.
    fn parsed(text: &str) -> (Config, Vec<String>) {
        let mut warn = Vec::new();
        (parse(text, &mut warn), warn)
    }

    fn cheat_entry(name: &str, number: u32) -> String {
        format!("[[game_cheats]]\nname = \"{name}\"\nnumber = {number}\n")
    }

    #[test]
    fn game_cheats_keep_to_the_games_list_and_the_menus_rows() {
        let text = cheat_entry("Last", GAME_CHEATS - 1)
            + "flag = 0x82000010\n"
            + &cheat_entry("Past the list", GAME_CHEATS)
            + &cheat_entry("Two  spaces", 1);
        let (c, warn) = parsed(&text);
        let last = GameCheat {
            name: "Last".into(),
            number: 31,
            flag: Some(0x8200_0010),
        };
        assert_eq!(c.game_cheats, [last]);
        assert_eq!(warn.len(), 2, "{warn:?}");
        assert!(warn[0].contains("under 32"), "{warn:?}");
        assert!(warn[1].contains("two spaces"), "{warn:?}");
        // One more than the menu has rows for: left out, with a reason.
        let many: String = (0..=MAX_GAME_CHEATS)
            .map(|i| cheat_entry(&format!("c{i}"), i as u32))
            .collect();
        let (c, warn) = parsed(&many);
        assert_eq!(c.game_cheats.len(), MAX_GAME_CHEATS);
        assert_eq!(c.game_cheats.last().unwrap().name, "c5");
        assert_eq!(warn.len(), 1, "{warn:?}");
        // A name as long as its column, and one character longer.
        let (fits, long) = ("n".repeat(MAX_ROW_NAME), "n".repeat(MAX_ROW_NAME + 1));
        let (c, warn) = parsed(&(cheat_entry(&fits, 0) + &cheat_entry(&long, 0)));
        assert_eq!(c.game_cheats.len(), 1);
        assert!(
            warn.len() == 1 && warn[0].contains("at most 20"),
            "{warn:?}"
        );
        // A number that is not one, or a flag that is no address.
        assert_eq!(parsed(&cheat_entry("c", 0).replace("0", "-1")).1.len(), 1);
        assert_eq!(parsed(&(cheat_entry("c", 0) + "flag = -1")).1.len(), 1);
    }

    #[test]
    fn a_packs_file_adds_its_lists_and_nothing_else() {
        let main_text = r#"
            text_key = "KEY"
            helmets = 2
            [[vehicles]]
            name = "Main"
            model = "main"
        "#;
        let pack_text = r#"
            [[vehicles]]
            name = "Pack bike"
            model = "packbike"
            [[models]]
            name = "Pack look"
            model = "packlook"
            [[weapons]]
            name = "Pack set"
            give = [{ weapon = 21, ammo = 20 }]
            [[game_cheats]]
            name = "Pack cheat"
            number = 30
        "#;
        let ((mut main, mut warn), (pack, pack_warn)) = (parsed(main_text), parsed(pack_text));
        warn.extend(pack_warn);
        assert_eq!(warn, Vec::<String>::new());
        assert!(!pack.has_other_keys());
        assert_eq!(main.add(pack), 0);
        let models: Vec<&str> = main.vehicles.iter().map(|v| v.model.as_str()).collect();
        assert_eq!(models, ["main", "packbike"]);
        assert_eq!((main.weapons.len(), main.game_cheats.len()), (1, 1));
        assert_eq!(main.models[0].model, "packlook");
        assert_eq!((main.text_key.as_str(), main.helmets), ("KEY", 2));
        // The keys a pack's file may not set are noticed, each alone.
        let colours = "colours = [{ name = \"c\", rgb = [1, 2, 3] }]";
        let accent = "accent = [1, 2, 3]";
        let sprite = "waypoint_sprite = 1";
        let bullets = "explosive_bullets_pack = 1";
        for other in [
            "helmets = 1",
            "text_key = \"K\"",
            accent,
            colours,
            sprite,
            bullets,
        ] {
            assert!(parsed(other).0.has_other_keys(), "{other}");
        }
        assert!(!Config::default().has_other_keys());
        // Nor do they change the menu: only the three lists are taken.
        let others = format!("helmets = 9\ntext_key = \"P\"\n{accent}\n{colours}");
        let (mut main, before) = (parsed(main_text).0, parsed(main_text).0);
        assert_eq!(main.add(parsed(&others).0), 0);
        assert_eq!(main, before);
        // Both files' game cheats together keep to the menu's rows, the
        // main file's first.
        let full: String = (0..MAX_GAME_CHEATS)
            .map(|i| cheat_entry(&format!("m{i}"), i as u32))
            .collect();
        let mut main = parsed(&full).0;
        assert_eq!(main.add(parsed(&cheat_entry("p", 9)).0), 1);
        assert_eq!(main.game_cheats.len(), MAX_GAME_CHEATS);
        assert_eq!(main.game_cheats.last().unwrap().name, "m5");
    }

    #[test]
    fn limits_hold_at_the_edge_and_one_past_it() {
        let n = |text: &str| {
            let (config, warn) = parsed(text);
            (config, warn.len())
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
        // A player model is checked as a vehicle is, and named as its own.
        let (c, warn) = parsed("[[models]]\nname = \"Look\"\nmodel = \"has space\"");
        assert!(
            c.models.is_empty() && warn[0].starts_with("model \"Look\""),
            "{warn:?}"
        );
        assert_eq!(n("waypoint_sprite = 255").0.waypoint_sprite, Some(255));
        assert_eq!(n("waypoint_sprite = 256"), (Config::default(), 1));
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
