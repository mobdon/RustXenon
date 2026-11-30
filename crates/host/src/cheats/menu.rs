//! The cheat menu's rows, choices and pad handling. Pure logic: the host
//! reads the pad, draws the rows and does what [`Menu::update`] asks.

use super::reached;

/// XInput button bits, as in `xenon_input::BUTTONS`.
const UP: u16 = 0x0001;
const DOWN: u16 = 0x0002;
const LEFT: u16 = 0x0004;
const RIGHT: u16 = 0x0008;
const LEFT_STICK_CLICK: u16 = 0x0040;
const RIGHT_STICK_CLICK: u16 = 0x0080;
const A: u16 = 0x1000;
const B: u16 = 0x2000;
const DIRECTIONS: u16 = UP | DOWN | LEFT | RIGHT;

/// Both stick clicks together open and close the menu (C and X on the
/// keyboard): a pair the game never needs at once.
pub const OPEN_COMBO: u16 = LEFT_STICK_CLICK | RIGHT_STICK_CLICK;
/// The buttons the open menu takes for itself; the game does not see them.
pub const MENU_BUTTONS: u16 = DIRECTIONS | A | B | OPEN_COMBO;

/// A held direction repeats after this long, then this often, so long
/// lists (vehicle colours) do not need a press per step.
const REPEAT_DELAY_MS: u32 = 400;
const REPEAT_EVERY_MS: u32 = 80;

/// Money one press adds, by choice.
pub const MONEY_STEPS: [u32; 3] = [10_000, 100_000, 1_000_000];

/// One row of the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Money,
    GodMode,
    Heal,
    InfiniteAmmo,
    Weapons,
    ClearWanted,
    Spawn,
    /// A vehicle colour: 0 the main one, 1 the second.
    Colour(usize),
    Repair,
    /// The look of the helmet the player puts on for a motorbike.
    Helmet,
}

/// What the player asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    AddMoney(u32),
    GodMode(bool),
    /// Full health and armour.
    Heal,
    /// A full clip and full ammunition in the held weapon every frame.
    InfiniteAmmo(bool),
    /// Give the weapon set with this index.
    Weapons(usize),
    ClearWanted,
    /// Spawn the vehicle with this index and put the player in it.
    Spawn(usize),
    /// Step a colour of the vehicle the player is in.
    Colour {
        part: usize,
        step: i32,
    },
    Repair,
    /// Pin the motorbike helmet to this look; None leaves it to the game.
    Helmet(Option<u32>),
}

/// The menu: whether it is open, the selected row and each row's choice.
pub struct Menu {
    rows: Vec<Row>,
    /// Choices of each row with a list (money, weapons, spawn), else 0.
    choices: Vec<usize>,
    picked: Vec<usize>,
    at: usize,
    open: bool,
    god: bool,
    ammo: bool,
    helmet: Option<u32>,
    /// Buttons held at the last update, to see presses.
    held: u16,
    /// When a held direction fires again (game ms).
    repeat_at: u32,
}

impl Menu {
    /// A menu with `weapon_sets` weapon choices, `vehicles` vehicles and
    /// `helmets` helmet looks; rows with nothing to choose from are left
    /// out, and the colour rows when the game's colours are unknown.
    pub fn new(weapon_sets: usize, vehicles: usize, colours: bool, helmets: usize) -> Menu {
        let mut rows = vec![Row::Money, Row::GodMode, Row::Heal, Row::InfiniteAmmo];
        if weapon_sets > 0 {
            rows.push(Row::Weapons);
        }
        rows.push(Row::ClearWanted);
        if vehicles > 0 {
            rows.push(Row::Spawn);
        }
        if colours {
            rows.extend([Row::Colour(0), Row::Colour(1)]);
        }
        rows.push(Row::Repair);
        if helmets > 0 {
            rows.push(Row::Helmet);
        }
        let choices = rows
            .iter()
            .map(|r| match r {
                Row::Money => MONEY_STEPS.len(),
                Row::Weapons => weapon_sets,
                Row::Spawn => vehicles,
                // The first choice is the game's own random pick.
                Row::Helmet => helmets + 1,
                _ => 0,
            })
            .collect();
        Menu {
            picked: vec![0; rows.len()],
            choices,
            rows,
            at: 0,
            open: false,
            god: false,
            ammo: false,
            helmet: None,
            held: 0,
            repeat_at: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the menu, as dialling its number on the game's phone does.
    pub fn open(&mut self) {
        self.open = true;
    }

    /// The helmet look pinned, if any.
    pub fn helmet(&self) -> Option<u32> {
        self.helmet
    }

    /// Whether god mode is on.
    pub fn god(&self) -> bool {
        self.god
    }

    /// Whether infinite ammunition is on.
    pub fn ammo(&self) -> bool {
        self.ammo
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The selected row's index.
    pub fn selected(&self) -> usize {
        self.at
    }

    /// Takes the buttons held now, at game time `now_ms`; returns what the
    /// player asked for, at most one thing an update.
    pub fn update(&mut self, buttons: u16, now_ms: u32) -> Option<Action> {
        let pressed = buttons & !self.held;
        let mut fire = pressed;
        if pressed & DIRECTIONS != 0 {
            self.repeat_at = now_ms.wrapping_add(REPEAT_DELAY_MS);
        } else if buttons & DIRECTIONS != 0 && reached(now_ms, self.repeat_at) {
            fire |= buttons & DIRECTIONS;
            self.repeat_at = now_ms.wrapping_add(REPEAT_EVERY_MS);
        }
        self.held = buttons;
        if buttons & OPEN_COMBO == OPEN_COMBO && pressed & OPEN_COMBO != 0 {
            self.open = !self.open;
            return None;
        }
        if !self.open {
            return None;
        }
        let n = self.rows.len();
        if fire & B != 0 {
            self.open = false;
        } else if fire & UP != 0 {
            self.at = (self.at + n - 1) % n;
        } else if fire & DOWN != 0 {
            self.at = (self.at + 1) % n;
        } else if fire & (LEFT | RIGHT) != 0 {
            return self.step(if fire & RIGHT != 0 { 1 } else { -1 });
        } else if fire & A != 0 {
            return self.apply();
        }
        None
    }

    /// Left or right on the selected row: the next choice, or a colour step.
    fn step(&mut self, step: i32) -> Option<Action> {
        let i = self.at;
        if let Row::Colour(part) = self.rows[i] {
            return Some(Action::Colour { part, step });
        }
        let n = self.choices[i];
        if n > 0 {
            self.picked[i] = (self.picked[i] + if step > 0 { 1 } else { n - 1 }) % n;
        }
        None
    }

    /// Each row's text, its current choice included. `weapons` and
    /// `vehicles` name the choices; `colours` are the colour numbers of the
    /// vehicle the player is in, if any, shown by their `colour_names`.
    pub fn texts(
        &self,
        weapons: &[&str],
        vehicles: &[&str],
        colour_names: &[&str],
        colours: Option<[u32; 2]>,
    ) -> Vec<String> {
        let pick = |i: usize| self.picked[i];
        self.rows
            .iter()
            .enumerate()
            .map(|(i, row)| match *row {
                Row::Money => format!("Add money  < {} >", dollars(MONEY_STEPS[pick(i)])),
                Row::GodMode => format!("God mode  {}", on_off(self.god)),
                Row::Heal => "Health and armour".into(),
                Row::InfiniteAmmo => format!("Infinite ammo  {}", on_off(self.ammo)),
                Row::Weapons => format!("Weapons  < {} >", weapons[pick(i)]),
                Row::ClearWanted => "Clear wanted level".into(),
                Row::Spawn => format!("Spawn  < {} >", vehicles[pick(i)]),
                Row::Colour(part) => match colours {
                    // The number too: several of a game's colours share a name.
                    Some(c) => match colour_names.get(c[part] as usize) {
                        Some(name) => format!("Colour {}  < {} {name} >", part + 1, c[part]),
                        None => format!("Colour {}  < {} >", part + 1, c[part]),
                    },
                    None => format!("Colour {}  (in a vehicle)", part + 1),
                },
                Row::Repair => "Repair vehicle".into(),
                Row::Helmet => match pick(i) {
                    0 => "Bike helmet  < Random >".into(),
                    n => format!("Bike helmet  < {n} >"),
                },
            })
            .collect()
    }

    /// A on the selected row.
    fn apply(&mut self) -> Option<Action> {
        let pick = self.picked[self.at];
        Some(match self.rows[self.at] {
            Row::Money => Action::AddMoney(MONEY_STEPS[pick]),
            Row::GodMode => {
                self.god = !self.god;
                Action::GodMode(self.god)
            }
            Row::Heal => Action::Heal,
            Row::InfiniteAmmo => {
                self.ammo = !self.ammo;
                Action::InfiniteAmmo(self.ammo)
            }
            Row::Weapons => Action::Weapons(pick),
            Row::ClearWanted => Action::ClearWanted,
            Row::Spawn => Action::Spawn(pick),
            Row::Colour(_) => return None,
            Row::Repair => Action::Repair,
            Row::Helmet => {
                self.helmet = pick.checked_sub(1).map(|n| n as u32);
                Action::Helmet(self.helmet)
            }
        })
    }
}

fn on_off(on: bool) -> &'static str {
    if on {
        "On"
    } else {
        "Off"
    }
}

/// `$1,000,000`.
pub fn dollars(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::from("$");
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Presses `buttons` for one update at `t`, then lets go.
    fn tap(m: &mut Menu, buttons: u16, t: u32) -> Option<Action> {
        let a = m.update(buttons, t);
        m.update(0, t + 1);
        a
    }

    fn opened(weapons: usize, vehicles: usize, colours: bool) -> Menu {
        let mut m = Menu::new(weapons, vehicles, colours, 0);
        tap(&mut m, OPEN_COMBO, 0);
        assert!(m.is_open());
        m
    }

    #[test]
    fn buttons_match_the_input_crate() {
        let bit = |name| xenon_input::BUTTONS.iter().find(|b| b.0 == name).unwrap().1;
        assert_eq!(
            [
                UP,
                DOWN,
                LEFT,
                RIGHT,
                LEFT_STICK_CLICK,
                RIGHT_STICK_CLICK,
                A,
                B
            ],
            ["up", "down", "left", "right", "lthumb", "rthumb", "a", "b"].map(bit)
        );
    }

    #[test]
    fn rows_without_choices_are_left_out() {
        let all = Menu::new(3, 2, true, 0);
        assert_eq!(all.rows().len(), 10);
        let bare = Menu::new(0, 0, false, 0);
        assert_eq!(
            bare.rows(),
            [
                Row::Money,
                Row::GodMode,
                Row::Heal,
                Row::InfiniteAmmo,
                Row::ClearWanted,
                Row::Repair
            ]
        );
    }

    #[test]
    fn combo_opens_and_closes_and_one_click_does_not() {
        let mut m = Menu::new(0, 0, false, 0);
        tap(&mut m, LEFT_STICK_CLICK, 0);
        assert!(!m.is_open());
        // One stick held, then the other: the combo completes on the second.
        m.update(LEFT_STICK_CLICK, 10);
        m.update(OPEN_COMBO, 20);
        assert!(m.is_open());
        // Still held: no flicker.
        m.update(OPEN_COMBO, 30);
        assert!(m.is_open());
        m.update(0, 40);
        tap(&mut m, OPEN_COMBO, 50);
        assert!(!m.is_open());
        // B closes too.
        tap(&mut m, OPEN_COMBO, 60);
        tap(&mut m, B, 70);
        assert!(!m.is_open());
    }

    #[test]
    fn closed_menu_ignores_the_pad() {
        let mut m = Menu::new(0, 0, false, 0);
        assert_eq!(tap(&mut m, A, 0), None);
        tap(&mut m, DOWN, 10);
        assert_eq!(m.selected(), 0);
    }

    #[test]
    fn moves_with_wrap_and_applies_rows() {
        let mut m = opened(3, 2, false);
        assert_eq!(tap(&mut m, A, 10), Some(Action::AddMoney(10_000)));
        tap(&mut m, RIGHT, 20);
        tap(&mut m, RIGHT, 30);
        assert_eq!(tap(&mut m, A, 40), Some(Action::AddMoney(1_000_000)));
        tap(&mut m, RIGHT, 50); // wraps to the first amount
        assert_eq!(tap(&mut m, A, 60), Some(Action::AddMoney(10_000)));
        tap(&mut m, LEFT, 70); // and back the other way
        assert_eq!(tap(&mut m, A, 80), Some(Action::AddMoney(1_000_000)));
        tap(&mut m, UP, 90); // up from the top wraps to the bottom
        assert_eq!(m.rows()[m.selected()], Row::Repair);
        assert_eq!(tap(&mut m, A, 100), Some(Action::Repair));
        tap(&mut m, DOWN, 110);
        tap(&mut m, DOWN, 120);
        assert_eq!(tap(&mut m, A, 130), Some(Action::GodMode(true)));
        assert!(m.god());
        assert_eq!(tap(&mut m, A, 140), Some(Action::GodMode(false)));
        tap(&mut m, DOWN, 150);
        assert_eq!(tap(&mut m, A, 160), Some(Action::Heal));
        tap(&mut m, DOWN, 162);
        assert_eq!(tap(&mut m, A, 164), Some(Action::InfiniteAmmo(true)));
        assert!(m.ammo() && !m.god());
        tap(&mut m, DOWN, 170);
        tap(&mut m, LEFT, 180); // last weapon set
        assert_eq!(tap(&mut m, A, 190), Some(Action::Weapons(2)));
        tap(&mut m, DOWN, 200);
        assert_eq!(tap(&mut m, A, 210), Some(Action::ClearWanted));
        tap(&mut m, DOWN, 220);
        tap(&mut m, RIGHT, 230);
        assert_eq!(tap(&mut m, A, 240), Some(Action::Spawn(1)));
    }

    #[test]
    fn colour_rows_step_with_left_and_right() {
        let mut m = opened(0, 0, true);
        while m.rows()[m.selected()] != Row::Colour(1) {
            tap(&mut m, DOWN, 10);
        }
        assert_eq!(
            tap(&mut m, RIGHT, 20),
            Some(Action::Colour { part: 1, step: 1 })
        );
        assert_eq!(
            tap(&mut m, LEFT, 30),
            Some(Action::Colour { part: 1, step: -1 })
        );
        assert_eq!(tap(&mut m, A, 40), None);
    }

    #[test]
    fn held_direction_repeats_after_a_delay() {
        let mut m = opened(0, 0, true);
        while m.rows()[m.selected()] != Row::Colour(0) {
            tap(&mut m, DOWN, 10);
        }
        let step = Some(Action::Colour { part: 0, step: 1 });
        assert_eq!(m.update(RIGHT, 1000), step);
        assert_eq!(m.update(RIGHT, 1000 + REPEAT_DELAY_MS - 1), None);
        assert_eq!(m.update(RIGHT, 1000 + REPEAT_DELAY_MS), step);
        assert_eq!(m.update(RIGHT, 1000 + REPEAT_DELAY_MS + 1), None);
        let next = 1000 + REPEAT_DELAY_MS + REPEAT_EVERY_MS;
        assert_eq!(m.update(RIGHT, next), step);
        // Across the game timer wrapping.
        m.update(0, u32::MAX - 10);
        assert_eq!(m.update(RIGHT, u32::MAX - 5), step);
        assert_eq!(m.update(RIGHT, REPEAT_DELAY_MS), step);
    }

    #[test]
    fn texts_show_each_rows_choice() {
        let mut m = opened(2, 2, true);
        let names = (["Level 1", "Level 2"], ["Car", "Bike"], ["Black", "White"]);
        let t = m.texts(&names.0, &names.1, &names.2, None);
        assert_eq!(t[0], "Add money  < $10,000 >");
        assert_eq!(t[1], "God mode  Off");
        assert_eq!(t[3], "Infinite ammo  Off");
        assert_eq!(t[4], "Weapons  < Level 1 >");
        assert_eq!(t[6], "Spawn  < Car >");
        assert_eq!(t[7], "Colour 1  (in a vehicle)");
        for _ in 0..6 {
            tap(&mut m, DOWN, 10);
        }
        tap(&mut m, LEFT, 20);
        // A colour past the named ones shows its number.
        let t = m.texts(&names.0, &names.1, &names.2, Some([1, 117]));
        assert_eq!(t[6], "Spawn  < Bike >");
        assert_eq!(t[7], "Colour 1  < 1 White >");
        assert_eq!(t[8], "Colour 2  < 117 >");
    }

    #[test]
    fn helmet_row_pins_a_look_or_leaves_it_random() {
        let mut m = Menu::new(0, 0, false, 3);
        m.open();
        tap(&mut m, UP, 10);
        assert_eq!(m.rows()[m.selected()], Row::Helmet);
        assert_eq!(tap(&mut m, A, 20), Some(Action::Helmet(None)));
        tap(&mut m, RIGHT, 30);
        tap(&mut m, RIGHT, 40);
        assert_eq!(tap(&mut m, A, 50), Some(Action::Helmet(Some(1))));
        assert_eq!(m.helmet(), Some(1));
        assert_eq!(
            m.texts(&[], &[], &[], None).last().unwrap(),
            "Bike helmet  < 2 >"
        );
        tap(&mut m, RIGHT, 60);
        tap(&mut m, RIGHT, 70); // wraps to Random
        assert_eq!(tap(&mut m, A, 80), Some(Action::Helmet(None)));
        assert_eq!(
            m.texts(&[], &[], &[], None).last().unwrap(),
            "Bike helmet  < Random >"
        );
    }

    #[test]
    fn dollars_group_thousands() {
        assert_eq!(dollars(0), "$0");
        assert_eq!(dollars(999), "$999");
        assert_eq!(dollars(10_000), "$10,000");
        assert_eq!(dollars(1_000_000), "$1,000,000");
    }
}
