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
const LEFT_SHOULDER: u16 = 0x0100;
const RIGHT_SHOULDER: u16 = 0x0200;
const A: u16 = 0x1000;
const B: u16 = 0x2000;
const DIRECTIONS: u16 = UP | DOWN | LEFT | RIGHT;

/// Both stick clicks together open and close the menu (C and X on the
/// keyboard): a pair the game never needs at once.
pub const OPEN_COMBO: u16 = LEFT_STICK_CLICK | RIGHT_STICK_CLICK;
/// The buttons the open menu takes for itself; the game does not see them.
pub const MENU_BUTTONS: u16 = DIRECTIONS | A | B | OPEN_COMBO | LEFT_SHOULDER | RIGHT_SHOULDER;

/// A held direction repeats after this long, then this often, so long
/// lists (vehicle colours) do not need a press per step.
const REPEAT_DELAY_MS: u32 = 400;
const REPEAT_EVERY_MS: u32 = 80;

/// Money one press adds, by choice.
pub const MONEY_STEPS: [u32; 3] = [10_000, 100_000, 1_000_000];

/// The highest wanted level the game has.
pub const MAX_WANTED: u32 = 6;
/// Hours in the game's day; the time row offers each on the hour.
const HOURS: usize = 24;
/// The game's weather types, in the order of its numbers from 0.
pub const WEATHERS: [&str; 8] = [
    "Extra sunny",
    "Sunny",
    "Windy",
    "Cloudy",
    "Rain",
    "Drizzle",
    "Fog",
    "Thunder",
];

/// A page of rows; the shoulder buttons switch between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Player,
    Weapons,
    Vehicle,
    World,
}

impl Tab {
    fn name(self) -> &'static str {
        match self {
            Tab::Player => "Player",
            Tab::Weapons => "Weapons",
            Tab::Vehicle => "Vehicle",
            Tab::World => "World",
        }
    }
}

/// A cheat that stays on until it is switched off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    God,
    /// A full clip and full ammunition in the held weapon every frame.
    InfiniteAmmo,
    NeverWanted,
    FastRun,
    /// The vehicle the player is in takes no damage.
    VehicleGod,
    SlowMotion,
    NoGravity,
    /// A jump on foot goes far higher.
    SuperJump,
    /// Each shot of the player's guns explodes where it stops.
    ExplosiveBullets,
}

impl Toggle {
    /// The toggle's row name; its status message starts with it too.
    pub fn name(self) -> &'static str {
        match self {
            Toggle::God => "God mode",
            Toggle::InfiniteAmmo => "Infinite ammo",
            Toggle::NeverWanted => "Never wanted",
            Toggle::FastRun => "Fast run",
            Toggle::VehicleGod => "Vehicle god mode",
            Toggle::SlowMotion => "Slow motion",
            Toggle::NoGravity => "No gravity",
            Toggle::SuperJump => "Super jump",
            Toggle::ExplosiveBullets => "Explosive bullets",
        }
    }

    /// The toggle's bit in the menu's set of toggles that are on.
    fn bit(self) -> u16 {
        1 << self as u16
    }
}

/// One row of the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Money,
    Toggle(Toggle),
    Heal,
    /// Sets the wanted level picked.
    Wanted,
    Weapons,
    ClearWanted,
    Spawn,
    /// A vehicle colour: 0 the main one, 1 the second.
    Colour(usize),
    Repair,
    /// The look of the helmet the player puts on for a motorbike.
    Helmet,
    /// Sets the hour picked.
    Time,
    /// Forces the weather picked, or hands it back to the game.
    Weather,
    /// Runs the game's own built-in cheat with this index in the config.
    GameCheat(usize),
    /// Moves the player to the waypoint set on the game's map.
    Teleport,
    /// Gives the player the model picked.
    Model,
}

/// What the player asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    AddMoney(u32),
    /// Switch a toggle on or off.
    Toggle(Toggle, bool),
    /// Full health and armour.
    Heal,
    /// Set this wanted level, 1 to [`MAX_WANTED`].
    Wanted(u32),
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
    /// Set the game's clock to this hour.
    Time(u32),
    /// Force the weather with this index in [`WEATHERS`]; None leaves it to
    /// the game.
    Weather(Option<u32>),
    /// Run the game's own built-in cheat with this index in the config.
    GameCheat(usize),
    Teleport,
    /// Give the player the model with this index; None is the game's own.
    Model(Option<usize>),
}

/// One tab's rows, each row's choice and the selected row.
struct Page {
    tab: Tab,
    rows: Vec<Row>,
    /// Choices of each row with a list (money, weapons, spawn), else 0.
    choices: Vec<usize>,
    picked: Vec<usize>,
    at: usize,
}

/// The menu: whether it is open, the current tab, each tab's selected row
/// and each row's choice.
pub struct Menu {
    pages: Vec<Page>,
    /// The current tab's index in `pages`.
    tab: usize,
    open: bool,
    /// The toggles that are on, by [`Toggle::bit`].
    on: u16,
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
        let mut player = vec![
            Row::Money,
            Row::Toggle(Toggle::God),
            Row::Heal,
            Row::Toggle(Toggle::NeverWanted),
            Row::Wanted,
            Row::ClearWanted,
            Row::Toggle(Toggle::FastRun),
        ];
        if helmets > 0 {
            player.push(Row::Helmet);
        }
        let mut weapons = vec![Row::Toggle(Toggle::InfiniteAmmo)];
        if weapon_sets > 0 {
            weapons.push(Row::Weapons);
        }
        let mut vehicle = Vec::new();
        if vehicles > 0 {
            vehicle.push(Row::Spawn);
        }
        if colours {
            vehicle.extend([Row::Colour(0), Row::Colour(1)]);
        }
        vehicle.extend([Row::Repair, Row::Toggle(Toggle::VehicleGod)]);
        let world = vec![
            Row::Time,
            Row::Weather,
            Row::Toggle(Toggle::SlowMotion),
            Row::Toggle(Toggle::NoGravity),
        ];
        let tabs = vec![
            (Tab::Player, player),
            (Tab::Weapons, weapons),
            (Tab::Vehicle, vehicle),
            (Tab::World, world),
        ];
        Menu::with_tabs(tabs, |row| match row {
            Row::Money => MONEY_STEPS.len(),
            Row::Wanted => MAX_WANTED as usize,
            Row::Weapons => weapon_sets,
            Row::Spawn => vehicles,
            // The first choice is the game's own random pick.
            Row::Helmet => helmets + 1,
            Row::Time => HOURS,
            // The first choice is the game's own weather.
            Row::Weather => WEATHERS.len() + 1,
            _ => 0,
        })
    }

    /// The menu with a row for each of `count` built-in game cheats added
    /// to the Weapons tab.
    pub fn with_game_cheats(self, count: usize) -> Menu {
        (0..count).fold(self, |m, i| m.with_row(Tab::Weapons, Row::GameCheat(i), 0))
    }

    /// The menu with `row`, a row of `choices` choices, added to the end of
    /// `tab`: a row only some games or some players' files have. The tab
    /// must be one that always has a row of its own (all but Vehicle).
    pub fn with_row(mut self, tab: Tab, row: Row, choices: usize) -> Menu {
        let page = self.pages.iter_mut().find(|p| p.tab == tab);
        let page = page.expect("the tab has a row of its own");
        page.rows.push(row);
        page.choices.push(choices);
        page.picked.push(0);
        self
    }

    /// A menu of `tabs`, a row having `choices(row)` choices; a tab with no
    /// rows is left out.
    fn with_tabs(tabs: Vec<(Tab, Vec<Row>)>, choices: impl Fn(Row) -> usize) -> Menu {
        let pages = tabs
            .into_iter()
            .filter(|(_, rows)| !rows.is_empty())
            .map(|(tab, rows)| Page {
                tab,
                choices: rows.iter().map(|&r| choices(r)).collect(),
                picked: vec![0; rows.len()],
                rows,
                at: 0,
            })
            .collect();
        Menu {
            pages,
            tab: 0,
            open: false,
            on: 0,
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

    /// Whether `toggle` is on.
    pub fn is_on(&self, toggle: Toggle) -> bool {
        self.on & toggle.bit() != 0
    }

    /// Each tab's name, in order.
    pub fn tabs(&self) -> Vec<&'static str> {
        self.pages.iter().map(|p| p.tab.name()).collect()
    }

    /// The current tab's index.
    pub fn tab(&self) -> usize {
        self.tab
    }

    /// The current tab's rows.
    pub fn rows(&self) -> &[Row] {
        &self.pages[self.tab].rows
    }

    /// The selected row's index in the current tab.
    pub fn selected(&self) -> usize {
        self.pages[self.tab].at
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
        let tabs = self.pages.len();
        let page = &mut self.pages[self.tab];
        let n = page.rows.len();
        if fire & B != 0 {
            self.open = false;
        } else if fire & LEFT_SHOULDER != 0 {
            self.tab = (self.tab + tabs - 1) % tabs;
        } else if fire & RIGHT_SHOULDER != 0 {
            self.tab = (self.tab + 1) % tabs;
        } else if fire & UP != 0 {
            page.at = (page.at + n - 1) % n;
        } else if fire & DOWN != 0 {
            page.at = (page.at + 1) % n;
        } else if fire & (LEFT | RIGHT) != 0 {
            return self.step(if fire & RIGHT != 0 { 1 } else { -1 });
        } else if fire & A != 0 {
            return self.apply();
        }
        None
    }

    /// Left or right on the selected row: the next choice, or a colour step.
    fn step(&mut self, step: i32) -> Option<Action> {
        let page = &mut self.pages[self.tab];
        let i = page.at;
        if let Row::Colour(part) = page.rows[i] {
            return Some(Action::Colour { part, step });
        }
        let n = page.choices[i];
        if n > 0 {
            page.picked[i] = (page.picked[i] + if step > 0 { 1 } else { n - 1 }) % n;
        }
        None
    }

    /// The text of each row of the current tab, its current choice
    /// included. `weapons` and `vehicles` name the choices; `colours` are
    /// the colour numbers of the vehicle the player is in, if any, shown by
    /// their `colour_names`; `game_cheats` are the game cheats' names, each
    /// with whether it is on where the game tells; `models` name the model
    /// row's choices after its first, the game's own.
    pub fn texts(
        &self,
        weapons: &[&str],
        vehicles: &[&str],
        colour_names: &[&str],
        colours: Option<[u32; 2]>,
        game_cheats: &[(&str, Option<bool>)],
        models: &[&str],
    ) -> Vec<String> {
        let page = &self.pages[self.tab];
        let pick = |i: usize| page.picked[i];
        page.rows
            .iter()
            .enumerate()
            .map(|(i, row)| match *row {
                Row::Money => format!("Add money  < {} >", dollars(MONEY_STEPS[pick(i)])),
                Row::Toggle(t) => format!("{}  {}", t.name(), on_off(self.is_on(t))),
                Row::Heal => "Health and armour".into(),
                Row::Wanted => format!("Wanted level  < {} >", pick(i) + 1),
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
                Row::Time => format!("Time  < {:02}:00 >", pick(i)),
                Row::Weather => match pick(i) {
                    0 => "Weather  < Game's own >".into(),
                    n => format!("Weather  < {} >", WEATHERS[n - 1]),
                },
                Row::GameCheat(n) => match game_cheats[n] {
                    (name, Some(on)) => format!("{name}  {}", on_off(on)),
                    (name, None) => name.into(),
                },
                Row::Teleport => "Teleport to waypoint".into(),
                Row::Model => match pick(i) {
                    0 => "Model  < Default >".into(),
                    n => format!("Model  < {} >", models[n - 1]),
                },
            })
            .collect()
    }

    /// A on the selected row.
    fn apply(&mut self) -> Option<Action> {
        let page = &self.pages[self.tab];
        let pick = page.picked[page.at];
        Some(match page.rows[page.at] {
            Row::Money => Action::AddMoney(MONEY_STEPS[pick]),
            Row::Toggle(t) => {
                self.on ^= t.bit();
                Action::Toggle(t, self.is_on(t))
            }
            Row::Heal => Action::Heal,
            Row::Wanted => Action::Wanted(pick as u32 + 1),
            Row::Weapons => Action::Weapons(pick),
            Row::ClearWanted => Action::ClearWanted,
            Row::Spawn => Action::Spawn(pick),
            Row::Colour(_) => return None,
            Row::Repair => Action::Repair,
            Row::Helmet => {
                self.helmet = pick.checked_sub(1).map(|n| n as u32);
                Action::Helmet(self.helmet)
            }
            Row::Time => Action::Time(pick as u32),
            Row::Weather => Action::Weather(pick.checked_sub(1).map(|n| n as u32)),
            Row::GameCheat(n) => Action::GameCheat(n),
            Row::Teleport => Action::Teleport,
            Row::Model => Action::Model(pick.checked_sub(1)),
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

    /// Moves to `row`: the next tab until one has it, then down to it.
    fn go(m: &mut Menu, row: Row) {
        while !m.rows().contains(&row) {
            tap(m, RIGHT_SHOULDER, 0);
        }
        while m.rows()[m.selected()] != row {
            tap(m, DOWN, 0);
        }
    }

    /// Each tab's name and rows, by stepping through them once.
    fn pages(m: &mut Menu) -> Vec<(&'static str, Vec<Row>)> {
        m.open();
        (0..m.tabs().len())
            .map(|_| {
                let page = (m.tabs()[m.tab()], m.rows().to_vec());
                tap(m, RIGHT_SHOULDER, 0);
                page
            })
            .collect()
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
                LEFT_SHOULDER,
                RIGHT_SHOULDER,
                A,
                B
            ],
            ["up", "down", "left", "right", "lthumb", "rthumb", "lb", "rb", "a", "b"].map(bit)
        );
    }

    #[test]
    fn rows_without_choices_are_left_out() {
        use Toggle::*;
        let all = pages(&mut Menu::new(3, 2, true, 4));
        assert_eq!(all.iter().map(|p| p.1.len()).sum::<usize>(), 19);
        let bare = pages(&mut Menu::new(0, 0, false, 0));
        let player = vec![
            Row::Money,
            Row::Toggle(God),
            Row::Heal,
            Row::Toggle(NeverWanted),
            Row::Wanted,
            Row::ClearWanted,
            Row::Toggle(FastRun),
        ];
        let world = vec![
            Row::Time,
            Row::Weather,
            Row::Toggle(SlowMotion),
            Row::Toggle(NoGravity),
        ];
        assert_eq!(
            bare,
            [
                ("Player", player),
                ("Weapons", vec![Row::Toggle(InfiniteAmmo)]),
                ("Vehicle", vec![Row::Repair, Row::Toggle(VehicleGod)]),
                ("World", world),
            ]
        );
    }

    #[test]
    fn a_tab_without_rows_is_left_out() {
        let tabs = vec![
            (Tab::Player, vec![Row::Heal]),
            (Tab::Weapons, vec![]),
            (Tab::Vehicle, vec![Row::Repair]),
        ];
        let mut m = Menu::with_tabs(tabs, |_| 0);
        assert_eq!(m.tabs(), ["Player", "Vehicle"]);
        m.open();
        tap(&mut m, RIGHT_SHOULDER, 0);
        assert_eq!(m.rows(), [Row::Repair]);
    }

    #[test]
    fn shoulders_switch_tabs_with_wrap_and_each_tab_keeps_its_row() {
        let mut m = Menu::new(0, 0, false, 0);
        // Closed: the shoulders are the game's.
        tap(&mut m, RIGHT_SHOULDER, 0);
        assert_eq!(m.tab(), 0);
        m.open();
        assert_eq!(m.tabs(), ["Player", "Weapons", "Vehicle", "World"]);
        tap(&mut m, DOWN, 10);
        tap(&mut m, DOWN, 20);
        assert_eq!(m.rows()[m.selected()], Row::Heal);
        tap(&mut m, LEFT_SHOULDER, 30); // left from the first wraps to the last
        assert_eq!((m.tab(), m.selected()), (3, 0));
        assert_eq!(m.rows()[0], Row::Time);
        tap(&mut m, DOWN, 40);
        tap(&mut m, RIGHT_SHOULDER, 50); // and right from the last to the first
        assert_eq!((m.tab(), m.rows()[m.selected()]), (0, Row::Heal));
        tap(&mut m, RIGHT_SHOULDER, 60);
        assert_eq!((m.tab(), m.selected()), (1, 0));
        tap(&mut m, LEFT_SHOULDER, 70);
        tap(&mut m, LEFT_SHOULDER, 80);
        assert_eq!((m.tab(), m.rows()[m.selected()]), (3, Row::Weather));
        // Held: one tab a press.
        m.update(RIGHT_SHOULDER, 90);
        m.update(RIGHT_SHOULDER, 90 + 2 * REPEAT_DELAY_MS);
        assert_eq!(m.tab(), 0);
        assert_eq!(MENU_BUTTONS & (LEFT_SHOULDER | RIGHT_SHOULDER), 0x0300);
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
        assert_eq!(m.rows()[m.selected()], Row::Toggle(Toggle::FastRun));
        tap(&mut m, DOWN, 110);
        tap(&mut m, DOWN, 120);
        let god = |on| Some(Action::Toggle(Toggle::God, on));
        assert_eq!(tap(&mut m, A, 130), god(true));
        assert!(m.is_on(Toggle::God));
        assert_eq!(tap(&mut m, A, 140), god(false));
        tap(&mut m, DOWN, 150);
        assert_eq!(tap(&mut m, A, 160), Some(Action::Heal));
        go(&mut m, Row::ClearWanted);
        assert_eq!(tap(&mut m, A, 170), Some(Action::ClearWanted));
        go(&mut m, Row::Weapons);
        tap(&mut m, LEFT, 180); // last weapon set
        assert_eq!(tap(&mut m, A, 190), Some(Action::Weapons(2)));
        go(&mut m, Row::Spawn);
        tap(&mut m, RIGHT, 230);
        assert_eq!(tap(&mut m, A, 240), Some(Action::Spawn(1)));
        go(&mut m, Row::Repair);
        assert_eq!(tap(&mut m, A, 250), Some(Action::Repair));
    }

    #[test]
    fn each_toggle_switches_on_then_off_alone() {
        use Toggle::*;
        let mut m = opened(0, 0, false)
            .with_row(Tab::Player, Row::Toggle(SuperJump), 0)
            .with_row(Tab::Weapons, Row::Toggle(ExplosiveBullets), 0);
        for t in [
            God,
            InfiniteAmmo,
            NeverWanted,
            FastRun,
            VehicleGod,
            SlowMotion,
            NoGravity,
            SuperJump,
            ExplosiveBullets,
        ] {
            go(&mut m, Row::Toggle(t));
            assert_eq!(tap(&mut m, A, 10), Some(Action::Toggle(t, true)));
            assert!(m.is_on(t));
            assert!(m.texts(&[], &[], &[], None, &[], &[])[m.selected()].ends_with("  On"));
            assert_eq!(tap(&mut m, A, 20), Some(Action::Toggle(t, false)));
            assert_eq!(m.on, 0, "no other toggle changed");
        }
    }

    #[test]
    fn wanted_time_and_weather_rows_pick_within_their_range() {
        let mut m = opened(0, 0, false);
        go(&mut m, Row::Wanted);
        assert_eq!(tap(&mut m, A, 10), Some(Action::Wanted(1)));
        tap(&mut m, LEFT, 20); // wraps to the highest
        assert_eq!(tap(&mut m, A, 30), Some(Action::Wanted(MAX_WANTED)));
        assert_eq!(
            m.texts(&[], &[], &[], None, &[], &[])[m.selected()],
            "Wanted level  < 6 >"
        );
        go(&mut m, Row::Time);
        assert_eq!(tap(&mut m, A, 40), Some(Action::Time(0)));
        assert_eq!(m.texts(&[], &[], &[], None, &[], &[])[0], "Time  < 00:00 >");
        tap(&mut m, LEFT, 50);
        assert_eq!(tap(&mut m, A, 60), Some(Action::Time(23)));
        assert_eq!(m.texts(&[], &[], &[], None, &[], &[])[0], "Time  < 23:00 >");
        go(&mut m, Row::Weather);
        // Every weather choice, then round to the game's own again.
        let mut asked = Vec::new();
        let mut shown = Vec::new();
        for _ in 0..=WEATHERS.len() + 1 {
            asked.push(tap(&mut m, A, 70).unwrap());
            shown.push(m.texts(&[], &[], &[], None, &[], &[])[1].clone());
            tap(&mut m, RIGHT, 80);
        }
        let mut want = vec![Action::Weather(None)];
        want.extend((0..WEATHERS.len() as u32).map(|t| Action::Weather(Some(t))));
        want.push(Action::Weather(None));
        assert_eq!(asked, want);
        assert_eq!(shown[0], "Weather  < Game's own >");
        assert_eq!(shown[1], "Weather  < Extra sunny >");
        assert_eq!(shown[8], "Weather  < Thunder >");
    }

    #[test]
    fn colour_rows_step_with_left_and_right() {
        let mut m = opened(0, 0, true);
        go(&mut m, Row::Colour(1));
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
        go(&mut m, Row::Colour(0));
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
        let t = m.texts(&names.0, &names.1, &names.2, None, &[], &[]);
        assert_eq!(t[0], "Add money  < $10,000 >");
        assert_eq!(t[1], "God mode  Off");
        assert_eq!(t[4], "Wanted level  < 1 >");
        go(&mut m, Row::Weapons);
        let t = m.texts(&names.0, &names.1, &names.2, None, &[], &[]);
        assert_eq!(t, ["Infinite ammo  Off", "Weapons  < Level 1 >"]);
        go(&mut m, Row::Spawn);
        let t = m.texts(&names.0, &names.1, &names.2, None, &[], &[]);
        assert_eq!(t[0], "Spawn  < Car >");
        assert_eq!(t[1], "Colour 1  (in a vehicle)");
        tap(&mut m, LEFT, 20);
        // A colour past the named ones shows its number.
        let t = m.texts(&names.0, &names.1, &names.2, Some([1, 117]), &[], &[]);
        assert_eq!(t[0], "Spawn  < Bike >");
        assert_eq!(t[1], "Colour 1  < 1 White >");
        assert_eq!(t[2], "Colour 2  < 117 >");
    }

    #[test]
    fn row_names_have_no_double_space() {
        // The drawing splits a row at its first two spaces: name, choice.
        let mut m = Menu::new(1, 1, true, 1)
            .with_game_cheats(1)
            .with_row(Tab::Player, Row::Toggle(Toggle::SuperJump), 0)
            .with_row(Tab::Player, Row::Model, 2)
            .with_row(Tab::World, Row::Teleport, 0)
            .with_row(Tab::Weapons, Row::Toggle(Toggle::ExplosiveBullets), 0);
        let cheats = [("g", Some(true))];
        for _ in 0..pages(&mut m).len() {
            for t in m.texts(&["w"], &["v"], &["c"], Some([0, 0]), &cheats, &["m"]) {
                let choice = t.split_once("  ").map_or("", |x| x.1);
                assert!(!choice.contains("  "), "{t}");
            }
            tap(&mut m, RIGHT_SHOULDER, 0);
        }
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
            m.texts(&[], &[], &[], None, &[], &[]).last().unwrap(),
            "Bike helmet  < 2 >"
        );
        tap(&mut m, RIGHT, 60);
        tap(&mut m, RIGHT, 70); // wraps to Random
        assert_eq!(tap(&mut m, A, 80), Some(Action::Helmet(None)));
        assert_eq!(
            m.texts(&[], &[], &[], None, &[], &[]).last().unwrap(),
            "Bike helmet  < Random >"
        );
    }

    #[test]
    fn game_cheat_rows_follow_the_weapons_tabs_own() {
        use Toggle::InfiniteAmmo;
        let mut m = Menu::new(1, 0, false, 0).with_game_cheats(2);
        m.open();
        go(&mut m, Row::GameCheat(1));
        assert_eq!(m.tabs()[m.tab()], "Weapons");
        assert_eq!(
            m.rows(),
            [
                Row::Toggle(InfiniteAmmo),
                Row::Weapons,
                Row::GameCheat(0),
                Row::GameCheat(1)
            ]
        );
        // One that stays on shows its state; one that only runs, its name.
        let cheats = [("Stays on", Some(true)), ("Runs once", None)];
        let t = m.texts(&["w"], &[], &[], None, &cheats, &[]);
        assert_eq!(t[2..], ["Stays on  On", "Runs once"]);
        assert_eq!(tap(&mut m, A, 10), Some(Action::GameCheat(1)));
        // Left and right have nothing to change on such a row.
        assert_eq!(tap(&mut m, RIGHT, 20), None);
        assert_eq!(m.rows()[m.selected()], Row::GameCheat(1));
        // None listed: the tab is as it was.
        let bare = pages(&mut Menu::new(0, 0, false, 0).with_game_cheats(0));
        assert_eq!(bare[1], ("Weapons", vec![Row::Toggle(InfiniteAmmo)]));
    }

    #[test]
    fn added_rows_follow_their_tabs_own_and_pick_like_them() {
        let mut m = Menu::new(0, 0, false, 0)
            .with_row(Tab::Player, Row::Model, 3)
            .with_row(Tab::World, Row::Teleport, 0);
        m.open();
        go(&mut m, Row::Model);
        assert_eq!(m.rows().last(), Some(&Row::Model));
        // The first choice is the game's own model, then the file's.
        assert_eq!(tap(&mut m, A, 10), Some(Action::Model(None)));
        let shown =
            |m: &Menu| m.texts(&[], &[], &[], None, &[], &["One", "Two"])[m.selected()].clone();
        assert_eq!(shown(&m), "Model  < Default >");
        tap(&mut m, LEFT, 20); // wraps to the last
        assert_eq!(tap(&mut m, A, 30), Some(Action::Model(Some(1))));
        assert_eq!(shown(&m), "Model  < Two >");
        go(&mut m, Row::Teleport);
        assert_eq!(m.tabs()[m.tab()], "World");
        assert_eq!(tap(&mut m, A, 40), Some(Action::Teleport));
        assert_eq!(shown(&m), "Teleport to waypoint");
    }

    #[test]
    fn dollars_group_thousands() {
        assert_eq!(dollars(0), "$0");
        assert_eq!(dollars(999), "$999");
        assert_eq!(dollars(10_000), "$10,000");
        assert_eq!(dollars(1_000_000), "$1,000,000");
    }
}
