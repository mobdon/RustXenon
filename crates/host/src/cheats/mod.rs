//! A single-player cheat menu inside the game: money, god mode, health and
//! armour, weapon levels, clearing the wanted level, spawning a vehicle,
//! vehicle colours and repair.
//!
//! It is a mod: it runs when the folder `<home>\mods\cheat-menu\` exists,
//! the launcher has not switched it off (a `disabled` file in that folder),
//! and the game is offline. `cheats.toml` there lists the vehicles and
//! weapon levels (see [`config`]); without it the menu has the other rows.
//!
//! The game's script machine calls the native in the role `script_wait`
//! from every script, every frame. The host wraps it; on the first call of
//! each game frame (by the game timer) it reads the pad, does what the menu
//! asks by calling the game's own natives (named by role in the game's
//! `hooks.toml`, see [`crate::natives`]), and draws the menu with the
//! game's box and text natives, so it uses the game's font. While the menu
//! is open the game does not see the buttons it uses ([`game_pad`]).

mod config;
mod layout;
mod menu;

use crate::kernel::net::NetMode;
use crate::natives::{Arg, Caller, Reply, CALL_BYTES};
use config::Config;
use layout::Shape;
use menu::{Action, Menu};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Mutex, OnceLock};
use xenon_input::Pad;
use xenon_rt::{Context, GuestFn, Runtime};

/// The launcher's mods folder under the player's home (`MODS_DIR` in
/// crates/play), and this mod's folder in it.
const MODS_DIR: &str = "mods";
const MOD_DIR: &str = "cheat-menu";
/// A file of this name in a mod's folder switches the mod off; the
/// launcher's Mods page makes and removes it (`MOD_OFF` in crates/play).
const MOD_OFF: &str = "disabled";
const CONFIG_FILE: &str = "cheats.toml";

/// The natives the menu calls, by role in the game's hook file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum N {
    /// Every script calls it every frame: the menu's tick.
    Wait,
    GameTimer,
    AddMoney,
    PlayerInvincible,
    SetHealth,
    AddArmour,
    ClearWanted,
    GiveWeapon,
    ModelExists,
    RequestModel,
    ModelLoaded,
    ModelUnneeded,
    CharPosition,
    CharHeading,
    CreateVehicle,
    SetVehicleHeading,
    WarpIntoVehicle,
    VehicleUnneeded,
    InVehicle,
    VehicleOfChar,
    VehicleColours,
    SetVehicleColours,
    RepairVehicle,
    DrawRect,
    TextScale,
    TextColour,
    TextLiteral,
}

/// Each native's role name, in the order of [`N`].
const ROLES: [(N, &str); 27] = [
    (N::Wait, "script_wait"),
    (N::GameTimer, "script_game_timer"),
    (N::AddMoney, "script_add_money"),
    (N::PlayerInvincible, "script_player_invincible"),
    (N::SetHealth, "script_set_health"),
    (N::AddArmour, "script_add_armour"),
    (N::ClearWanted, "script_clear_wanted"),
    (N::GiveWeapon, "script_give_weapon"),
    (N::ModelExists, "script_model_exists"),
    (N::RequestModel, "script_request_model"),
    (N::ModelLoaded, "script_model_loaded"),
    (N::ModelUnneeded, "script_model_unneeded"),
    (N::CharPosition, "script_char_position"),
    (N::CharHeading, "script_char_heading"),
    (N::CreateVehicle, "script_create_vehicle"),
    (N::SetVehicleHeading, "script_set_vehicle_heading"),
    (N::WarpIntoVehicle, "script_warp_into_vehicle"),
    (N::VehicleUnneeded, "script_vehicle_unneeded"),
    (N::InVehicle, "script_in_vehicle"),
    (N::VehicleOfChar, "script_vehicle_of_char"),
    (N::VehicleColours, "script_vehicle_colours"),
    (N::SetVehicleColours, "script_set_vehicle_colours"),
    (N::RepairVehicle, "script_repair_vehicle"),
    (N::DrawRect, "script_draw_rect"),
    (N::TextScale, "script_text_scale"),
    (N::TextColour, "script_text_colour"),
    (N::TextLiteral, "script_text_literal"),
];

/// The game's text key whose text is one literal string, for the text
/// native.
const LITERAL_KEY: &str = "STRING";
/// Text lines: the title, the rows, the status line, with room to spare.
const MAX_LINES: u32 = 16;
/// Bytes per line, its closing zero included; longer text is cut.
const LINE_BYTES: u32 = 64;
/// The guest block: call records, then the text key, then the lines. Each
/// line keeps its own place, as the game may read text after the call.
const TEXT_AT: u32 = CALL_BYTES;
const LINES_AT: u32 = TEXT_AT + 16;
const BLOCK_BYTES: u32 = LINES_AT + MAX_LINES * LINE_BYTES;

const TITLE: &str = "Cheats";
/// Full health and armour; the game caps them at its own maximum.
const FULL_HEALTH: u32 = 200;
const FULL_ARMOUR: u32 = 100;
/// God mode is set again this often, in case the game resets it (after a
/// death, arrest or mission start).
const GOD_REFRESH_MS: u32 = 1000;
/// How long a vehicle model may take to load before the spawn gives up.
const SPAWN_TIMEOUT_MS: u32 = 5000;
/// How long a status message stays.
const STATUS_MS: u32 = 3000;

static STATE: Mutex<Option<Cheats>> = Mutex::new(None);
static WAIT: OnceLock<GuestFn> = OnceLock::new();
/// Whether the menu is installed and whether it is open, for [`game_pad`].
static ACTIVE: AtomicBool = AtomicBool::new(false);
static OPEN: AtomicBool = AtomicBool::new(false);
/// Buttons the game must not see until they are let go.
static SWALLOWED: AtomicU16 = AtomicU16::new(0);

/// Turns the menu on for this run when its mod folder is there and on, the
/// game is offline and its hook file names every native it needs. Call
/// after the kernel is installed and before [`Runtime::share`].
pub fn install(rt: &mut Runtime, sha256: &str, home: &Path, net: NetMode) {
    let dir = home.join(MODS_DIR).join(MOD_DIR);
    if !dir.is_dir() {
        return;
    }
    let say = |s: &str| crate::log(&format!("cheat menu: {s}"));
    if net != NetMode::Offline {
        return say("off: single player only");
    }
    if dir.join(MOD_OFF).exists() {
        return say("switched off in the launcher");
    }
    let mut warn = Vec::new();
    let config = match std::fs::read_to_string(dir.join(CONFIG_FILE)) {
        Ok(t) => config::parse(&t, &mut warn),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(e) => {
            warn.push(format!("{CONFIG_FILE}: {e}"));
            Config::default()
        }
    };
    for w in &warn {
        say(w);
    }
    let names = ROLES.map(|r| r.1);
    let Some(natives) = crate::hook_roles::roles(sha256, names) else {
        return say("off: this game's hook file does not name the natives it needs");
    };
    if let Some(i) = natives.iter().position(|&a| rt.function(a).is_none()) {
        return say(&format!("off: this build lacks the native {}", names[i]));
    }
    let block = crate::kernel::k().pool_alloc(rt, BLOCK_BYTES);
    *STATE.lock().unwrap() = Some(Cheats::new(rt, natives, block, config));
    crate::hook_roles::wrap(
        rt,
        [natives[N::Wait as usize]],
        [(&WAIT, wait)],
        "cheat menu",
    );
    ACTIVE.store(true, Ordering::Relaxed);
    say("on: click both sticks (C and X on the keyboard) to open it");
}

/// The wrapped per-frame native: the menu's tick, then the game's own.
fn wait(rt: &Runtime, c: &mut Context) {
    // Never block a script: a busy menu skips this call.
    if let Ok(mut s) = STATE.try_lock() {
        if let Some(s) = s.as_mut() {
            let me = crate::vehicle::player().map(|(player, char)| Me { player, char });
            s.tick(rt, c, me, crate::kernel::input::held_buttons());
            OPEN.store(s.menu.is_open(), Ordering::Relaxed);
        }
    }
    (WAIT.get().unwrap())(rt, c);
}

/// The pad the game sees: without the menu's buttons while it is open, and
/// without a button the menu used until it is let go.
pub fn game_pad(p: Pad) -> Pad {
    if !ACTIVE.load(Ordering::Relaxed) {
        return p;
    }
    let (shown, kept) = hide(
        p.buttons,
        OPEN.load(Ordering::Relaxed),
        SWALLOWED.load(Ordering::Relaxed),
    );
    SWALLOWED.store(kept, Ordering::Relaxed);
    Pad {
        buttons: shown,
        ..p
    }
}

/// The buttons the game sees out of `held`, and the buttons still kept from
/// it: those the open menu uses, both stick clicks while held together, and
/// any of `swallowed` (kept before) not yet let go.
fn hide(held: u16, open: bool, swallowed: u16) -> (u16, u16) {
    let mut kept = swallowed & held;
    if open {
        kept |= held & menu::MENU_BUTTONS;
    }
    if held & menu::OPEN_COMBO == menu::OPEN_COMBO {
        kept |= menu::OPEN_COMBO;
    }
    (held & !kept, kept)
}

/// Whether game time `now` has reached `at`, across the timer wrapping.
fn reached(now: u32, at: u32) -> bool {
    now.wrapping_sub(at) as i32 >= 0
}

/// A vehicle model being loaded to spawn.
struct Spawn {
    vehicle: usize,
    until: u32,
}

/// The player, as the game's scripts name them.
#[derive(Clone, Copy)]
struct Me {
    /// For the natives that take a player.
    player: u32,
    /// For the natives that take a character.
    char: u32,
}

struct Cheats {
    /// Native addresses in the order of [`N`].
    natives: [u32; ROLES.len()],
    caller: Caller,
    block: u32,
    config: Config,
    /// Model hash of each vehicle in the config.
    models: Vec<u32>,
    menu: Menu,
    /// Game time of the last frame handled.
    frame: Option<u32>,
    /// When god mode is set again.
    god_at: u32,
    spawn: Option<Spawn>,
    /// A message under the rows, and the game time it goes.
    status: Option<(String, u32)>,
}

impl Cheats {
    /// The menu for `config`, calling `natives` (in the order of [`N`]),
    /// with its guest block of [`BLOCK_BYTES`] at `block`.
    fn new(rt: &Runtime, natives: [u32; ROLES.len()], block: u32, config: Config) -> Cheats {
        write_text(rt, block + TEXT_AT, LITERAL_KEY);
        Cheats {
            natives,
            caller: Caller::new(block),
            block,
            models: config
                .vehicles
                .iter()
                .map(|v| config::model_hash(&v.model))
                .collect(),
            menu: Menu::new(
                config.weapons.len(),
                config.vehicles.len(),
                config.colours > 0,
            ),
            config,
            frame: None,
            god_at: 0,
            spawn: None,
            status: None,
        }
    }

    fn call(&self, rt: &Runtime, c: &mut Context, n: N, args: &[Arg]) -> Reply {
        self.caller.call(rt, c, self.natives[n as usize], args)
    }

    /// Once a game frame, for the player `me` (None until a script names
    /// them) holding `buttons`: god mode, a pending spawn, the asked-for
    /// action and the drawing.
    fn tick(&mut self, rt: &Runtime, c: &mut Context, me: Option<Me>, buttons: u16) {
        let now = self.call(rt, c, N::GameTimer, &[Arg::Slot(0)]).slot(0);
        if self.frame == Some(now) {
            return;
        }
        self.frame = Some(now);
        let Some(me) = me else {
            return;
        };
        if self.menu.god() && reached(now, self.god_at) {
            self.god_mode(rt, c, me, true, now);
        }
        if let Some(s) = self.spawn.take() {
            self.spawn = self.load_and_spawn(rt, c, me, s, now);
        }
        if let Some(a) = self.menu.update(buttons, now) {
            self.act(rt, c, me, a, now);
        }
        if self.menu.is_open() {
            self.draw(rt, c, me, now);
        }
    }

    fn say(&mut self, text: String, now: u32) {
        self.status = Some((text, now.wrapping_add(STATUS_MS)));
    }

    fn act(&mut self, rt: &Runtime, c: &mut Context, me: Me, a: Action, now: u32) {
        let int = Arg::Int;
        match a {
            Action::AddMoney(n) => {
                self.call(rt, c, N::AddMoney, &[int(me.player), int(n)]);
                self.say(format!("Added {}", menu::dollars(n)), now);
            }
            Action::GodMode(on) => {
                self.god_mode(rt, c, me, on, now);
                if on {
                    self.heal(rt, c, me);
                }
                self.say(format!("God mode {}", if on { "on" } else { "off" }), now);
            }
            Action::Heal => {
                self.heal(rt, c, me);
                self.say("Health and armour full".into(), now);
            }
            Action::Weapons(i) => {
                let set = &self.config.weapons[i];
                let (give, name) = (set.give.clone(), set.name.clone());
                for g in give {
                    self.call(
                        rt,
                        c,
                        N::GiveWeapon,
                        &[int(me.char), int(g.weapon), int(g.ammo), int(0)],
                    );
                }
                self.say(format!("Weapons: {name}"), now);
            }
            Action::ClearWanted => {
                self.call(rt, c, N::ClearWanted, &[int(me.player)]);
                self.say("Wanted level cleared".into(), now);
            }
            Action::Spawn(i) => self.start_spawn(rt, c, i, now),
            Action::Colour { part, step } => match self.vehicle(rt, c, me) {
                Some(car) => {
                    let mut cols = self.colours(rt, c, car);
                    cols[part] = step_colour(cols[part], step, self.config.colours);
                    self.call(
                        rt,
                        c,
                        N::SetVehicleColours,
                        &[int(car), int(cols[0]), int(cols[1])],
                    );
                }
                None => self.say("Get in a vehicle first".into(), now),
            },
            Action::Repair => match self.vehicle(rt, c, me) {
                Some(car) => {
                    self.call(rt, c, N::RepairVehicle, &[int(car)]);
                    self.say("Vehicle repaired".into(), now);
                }
                None => self.say("Get in a vehicle first".into(), now),
            },
        }
    }

    fn god_mode(&mut self, rt: &Runtime, c: &mut Context, me: Me, on: bool, now: u32) {
        let args = [Arg::Int(me.player), Arg::Int(on as u32)];
        self.call(rt, c, N::PlayerInvincible, &args);
        self.god_at = now.wrapping_add(GOD_REFRESH_MS);
    }

    fn heal(&self, rt: &Runtime, c: &mut Context, me: Me) {
        self.call(
            rt,
            c,
            N::SetHealth,
            &[Arg::Int(me.char), Arg::Int(FULL_HEALTH)],
        );
        self.call(
            rt,
            c,
            N::AddArmour,
            &[Arg::Int(me.char), Arg::Int(FULL_ARMOUR)],
        );
    }

    /// The vehicle the player is in, if any.
    fn vehicle(&self, rt: &Runtime, c: &mut Context, me: Me) -> Option<u32> {
        if self.call(rt, c, N::InVehicle, &[Arg::Int(me.char)]).result == 0 {
            return None;
        }
        let car = self
            .call(rt, c, N::VehicleOfChar, &[Arg::Int(me.char), Arg::Slot(0)])
            .slot(0);
        (car != 0).then_some(car)
    }

    fn colours(&self, rt: &Runtime, c: &mut Context, car: u32) -> [u32; 2] {
        let r = self.call(
            rt,
            c,
            N::VehicleColours,
            &[Arg::Int(car), Arg::Slot(0), Arg::Slot(0)],
        );
        [r.slot(0), r.slot(1)]
    }

    /// Asks the game to load the vehicle's model; [`Cheats::tick`] spawns
    /// it once loaded.
    fn start_spawn(&mut self, rt: &Runtime, c: &mut Context, vehicle: usize, now: u32) {
        if self.spawn.is_some() {
            return self.say("Still loading the last vehicle".into(), now);
        }
        let v = &self.config.vehicles[vehicle];
        let (name, model) = (v.name.clone(), v.model.clone());
        let hash = self.models[vehicle];
        if self.call(rt, c, N::ModelExists, &[Arg::Int(hash)]).result == 0 {
            return self.say(format!("No vehicle model {model} in this game"), now);
        }
        self.call(rt, c, N::RequestModel, &[Arg::Int(hash)]);
        self.spawn = Some(Spawn {
            vehicle,
            until: now.wrapping_add(SPAWN_TIMEOUT_MS),
        });
        self.say(format!("Loading {name}"), now);
    }

    /// One frame of a spawn: still loading (asked again, as scripts do),
    /// given up, or the vehicle made where the player stands, facing their
    /// way, with the player in it.
    fn load_and_spawn(
        &mut self,
        rt: &Runtime,
        c: &mut Context,
        me: Me,
        s: Spawn,
        now: u32,
    ) -> Option<Spawn> {
        let (int, float, slot) = (Arg::Int, Arg::Float, Arg::Slot);
        let hash = self.models[s.vehicle];
        let name = self.config.vehicles[s.vehicle].name.clone();
        if self.call(rt, c, N::ModelLoaded, &[int(hash)]).result == 0 {
            if reached(now, s.until) {
                self.call(rt, c, N::ModelUnneeded, &[int(hash)]);
                self.say(format!("Could not load {name}"), now);
                return None;
            }
            self.call(rt, c, N::RequestModel, &[int(hash)]);
            return Some(s);
        }
        let at = self.call(
            rt,
            c,
            N::CharPosition,
            &[int(me.char), slot(0), slot(0), slot(0)],
        );
        let heading = self
            .call(rt, c, N::CharHeading, &[int(me.char), slot(0)])
            .slot_f32(0);
        let (x, y, z) = (at.slot_f32(0), at.slot_f32(1), at.slot_f32(2));
        let made = self.call(
            rt,
            c,
            N::CreateVehicle,
            &[int(hash), float(x), float(y), float(z), slot(0), int(1)],
        );
        self.call(rt, c, N::ModelUnneeded, &[int(hash)]);
        let car = made.slot(0);
        if car == 0 {
            self.say(format!("Could not spawn {name}"), now);
            return None;
        }
        self.call(rt, c, N::SetVehicleHeading, &[int(car), float(heading)]);
        self.call(rt, c, N::WarpIntoVehicle, &[int(me.char), int(car)]);
        // The game may clean it up once the player leaves it.
        self.call(rt, c, N::VehicleUnneeded, &[slot(car)]);
        self.say(format!("Spawned {name}"), now);
        None
    }

    /// Draws the open menu with the game's box and text natives.
    fn draw(&mut self, rt: &Runtime, c: &mut Context, me: Me, now: u32) {
        let has_colours = self
            .menu
            .rows()
            .iter()
            .any(|r| matches!(r, menu::Row::Colour(_)));
        let colours = if has_colours {
            self.vehicle(rt, c, me).map(|car| self.colours(rt, c, car))
        } else {
            None
        };
        let weapons: Vec<&str> = self
            .config
            .weapons
            .iter()
            .map(|w| w.name.as_str())
            .collect();
        let vehicles: Vec<&str> = self
            .config
            .vehicles
            .iter()
            .map(|v| v.name.as_str())
            .collect();
        let mut lines = vec![TITLE.to_string()];
        lines.extend(self.menu.texts(&weapons, &vehicles, colours));
        if let Some((text, until)) = &self.status {
            if reached(now, *until) {
                self.status = None;
            } else {
                lines.push(text.clone());
            }
        }
        let rows = self.menu.rows().len();
        let shapes = layout::layout(rows, self.menu.selected(), self.status.is_some());
        let (int, float) = (Arg::Int, Arg::Float);
        for s in shapes {
            match s {
                Shape::Rect { x, y, w, h, rgba } => {
                    let [r, g, b, a] = rgba.map(u32::from);
                    let args = [
                        float(x),
                        float(y),
                        float(w),
                        float(h),
                        int(r),
                        int(g),
                        int(b),
                        int(a),
                    ];
                    self.call(rt, c, N::DrawRect, &args);
                }
                Shape::Text {
                    x,
                    y,
                    scale,
                    rgba,
                    line,
                } => {
                    let at = self.block + LINES_AT + LINE_BYTES * line as u32;
                    write_text(rt, at, &lines[line]);
                    let [r, g, b, a] = rgba.map(u32::from);
                    self.call(rt, c, N::TextScale, &[float(scale), float(scale)]);
                    self.call(rt, c, N::TextColour, &[int(r), int(g), int(b), int(a)]);
                    let key = Arg::Ptr(self.block + TEXT_AT);
                    self.call(
                        rt,
                        c,
                        N::TextLiteral,
                        &[float(x), float(y), key, Arg::Ptr(at)],
                    );
                }
            }
        }
    }
}

/// Colour `colour` moved by `step`, wrapping within `count` colours.
fn step_colour(colour: u32, step: i32, count: u32) -> u32 {
    (colour as i64 + step as i64).rem_euclid(count.max(1) as i64) as u32
}

/// Writes `s` as a zero-ended string at `at`, cut to fit a line.
fn write_text(rt: &Runtime, at: u32, s: &str) {
    let bytes = &s.as_bytes()[..s.len().min(LINE_BYTES as usize - 1)];
    rt.mem.write_bytes(at, bytes);
    rt.mem.write_u8(at + bytes.len() as u32, 0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stand-ins for the game's natives at `FAKE + 4 * i` for native `i` of
    /// [`N`]: each logs its arguments, and the getters answer from `World`.
    const FAKE: u32 = 0x8200_0000;
    const BLOCK: u32 = 0x8000;
    const PLAYER: u32 = 1;
    const CHAR: u32 = 0x77;
    const CAR: u32 = 0x55;

    #[derive(Default)]
    struct World {
        time: u32,
        loaded: bool,
        in_car: bool,
        colours: [u32; 2],
        calls: Vec<(usize, Vec<u32>)>,
    }
    static WORLD: Mutex<Option<World>> = Mutex::new(None);

    /// The stand-ins' world; a failed test leaves it usable for the next.
    fn world_lock() -> std::sync::MutexGuard<'static, Option<World>> {
        WORLD.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fake<const I: usize>(rt: &Runtime, c: &mut Context) {
        let rec = c.r[3] as u32;
        let args: Vec<u32> = (0..rt.mem.read_u32(rec + 4))
            .map(|i| crate::natives::arg(rt, rec, i))
            .collect();
        let mut g = world_lock();
        let w = g.as_mut().unwrap();
        let out = |i: usize, v: u32| rt.mem.write_u32(args[i], v);
        let answer = |v: bool| rt.mem.write_u32(rt.mem.read_u32(rec), v as u32);
        match ROLES[I].0 {
            N::GameTimer => out(0, w.time),
            N::ModelExists => answer(true),
            N::ModelLoaded => answer(w.loaded),
            N::InVehicle => answer(w.in_car),
            N::CharPosition => (0..3).for_each(|i| out(1 + i, (10.0 * (i + 1) as f32).to_bits())),
            N::CharHeading => out(1, 90f32.to_bits()),
            N::CreateVehicle | N::VehicleOfChar => out(
                args.len() - 2 + (ROLES[I].0 == N::VehicleOfChar) as usize,
                CAR,
            ),
            N::VehicleColours => (0..2).for_each(|i| out(1 + i, w.colours[i])),
            _ => {}
        }
        w.calls.push((I, args));
    }

    macro_rules! fakes {
        ($($i:literal)*) => { [$(fake::<$i> as GuestFn),*] };
    }

    const CONFIG: &str = r#"
        colours = 10
        [[vehicles]]
        name = "Fast car"
        model = "fastcar"
        [[weapons]]
        name = "Level 1"
        give = [{ weapon = 7, ammo = 200 }, { weapon = 12, ammo = 500 }]
    "#;

    /// A menu wired to the stand-ins, and its runtime.
    fn rig() -> (Runtime, Cheats, std::sync::MutexGuard<'static, ()>) {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let lock = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        *world_lock() = Some(World::default());
        let mut rt = Runtime::new(xenon_rt::GuestMemory::new(1 << 16));
        let fns = fakes!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26);
        let mut natives = [0; ROLES.len()];
        for (i, f) in fns.into_iter().enumerate() {
            natives[i] = FAKE + 4 * i as u32;
            rt.register(natives[i], f);
        }
        let config = config::parse(CONFIG, &mut Vec::new());
        let cheats = Cheats::new(&rt, natives, BLOCK, config);
        (rt, cheats, lock)
    }

    /// One game frame (16 ms) later with `buttons` held; returns the natives
    /// called, the timer aside.
    fn frame(rt: &Runtime, s: &mut Cheats, buttons: u16) -> Vec<(N, Vec<u32>)> {
        let me = Some(Me {
            player: PLAYER,
            char: CHAR,
        });
        {
            let mut g = world_lock();
            let w = g.as_mut().unwrap();
            w.time += 16;
            w.calls.clear();
        }
        s.tick(rt, &mut Context::new(), me, buttons);
        let mut g = world_lock();
        let calls = std::mem::take(&mut g.as_mut().unwrap().calls);
        calls
            .into_iter()
            .map(|(i, a)| (ROLES[i].0, a))
            .filter(|c| c.0 != N::GameTimer)
            .collect()
    }

    fn world(f: impl FnOnce(&mut World)) {
        f(world_lock().as_mut().unwrap());
    }

    /// Opens the menu if closed and moves to `row`, a frame per press.
    fn open_at(rt: &Runtime, s: &mut Cheats, row: menu::Row) {
        if !s.menu.is_open() {
            frame(rt, s, menu::OPEN_COMBO);
            frame(rt, s, 0);
        }
        while s.menu.rows()[s.menu.selected()] != row {
            frame(rt, s, 0x0002);
            frame(rt, s, 0);
        }
    }

    fn only(calls: &[(N, Vec<u32>)], n: N) -> Vec<&[u32]> {
        calls
            .iter()
            .filter(|c| c.0 == n)
            .map(|c| c.1.as_slice())
            .collect()
    }

    const A: u16 = 0x1000;

    #[test]
    fn runs_once_a_game_frame() {
        let (rt, mut s, _l) = rig();
        frame(&rt, &mut s, menu::OPEN_COMBO);
        let mut c = Context::new();
        let me = Some(Me {
            player: PLAYER,
            char: CHAR,
        });
        // Another script's call in the same frame: the timer only.
        world(|w| w.calls.clear());
        s.tick(&rt, &mut c, me, 0);
        world(|w| assert_eq!(w.calls.len(), 1, "only the timer"));
        // Next frame: drawn again.
        assert!(!only(&frame(&rt, &mut s, 0), N::DrawRect).is_empty());
    }

    #[test]
    fn nothing_happens_until_a_script_names_the_player() {
        let (rt, mut s, _l) = rig();
        world(|w| w.time = 100);
        s.tick(&rt, &mut Context::new(), None, menu::OPEN_COMBO);
        assert!(!s.menu.is_open());
    }

    #[test]
    fn money_weapons_and_wanted_call_the_game() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::Money);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::AddMoney), [&[PLAYER, 10_000][..]]);
        frame(&rt, &mut s, 0);
        open_at(&rt, &mut s, menu::Row::Weapons);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(
            only(&calls, N::GiveWeapon),
            [&[CHAR, 7, 200, 0][..], &[CHAR, 12, 500, 0][..]]
        );
    }

    #[test]
    fn god_mode_heals_and_is_set_again_each_second() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::GodMode);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::PlayerInvincible), [&[PLAYER, 1][..]]);
        assert_eq!(only(&calls, N::SetHealth), [&[CHAR, FULL_HEALTH][..]]);
        let mut again = 0;
        for _ in 0..(GOD_REFRESH_MS / 16 + 1) {
            again += only(&frame(&rt, &mut s, 0), N::PlayerInvincible).len();
        }
        assert_eq!(again, 1);
        frame(&rt, &mut s, A);
        let calls = frame(&rt, &mut s, 0);
        assert!(
            only(&calls, N::PlayerInvincible).is_empty(),
            "off stays off"
        );
    }

    #[test]
    fn spawn_waits_for_the_model_then_puts_the_player_in() {
        let (rt, mut s, _l) = rig();
        let hash = config::model_hash("fastcar");
        open_at(&rt, &mut s, menu::Row::Spawn);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::RequestModel), [&[hash][..]]);
        // Still loading: asked again, nothing made.
        let calls = frame(&rt, &mut s, 0);
        assert_eq!(only(&calls, N::RequestModel).len(), 1);
        assert!(only(&calls, N::CreateVehicle).is_empty());
        world(|w| w.loaded = true);
        let calls = frame(&rt, &mut s, 0);
        let made = only(&calls, N::CreateVehicle);
        let xyz = [10f32, 20.0, 30.0].map(f32::to_bits);
        assert_eq!(made[0][..4], [hash, xyz[0], xyz[1], xyz[2]]);
        assert_eq!(made[0][5], 1);
        assert_eq!(
            only(&calls, N::SetVehicleHeading),
            [&[CAR, 90f32.to_bits()][..]]
        );
        assert_eq!(only(&calls, N::WarpIntoVehicle), [&[CHAR, CAR][..]]);
        assert_eq!(only(&calls, N::ModelUnneeded), [&[hash][..]]);
        let unneeded = only(&calls, N::VehicleUnneeded);
        assert_eq!(
            rt.mem.read_u32(unneeded[0][0]),
            CAR,
            "handle passed by pointer"
        );
        assert!(
            only(&frame(&rt, &mut s, 0), N::CreateVehicle).is_empty(),
            "once"
        );
    }

    #[test]
    fn spawn_gives_up_on_a_model_that_never_loads() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::Spawn);
        frame(&rt, &mut s, A);
        let mut unneeded = 0;
        for _ in 0..(SPAWN_TIMEOUT_MS / 16 + 2) {
            unneeded += only(&frame(&rt, &mut s, 0), N::ModelUnneeded).len();
        }
        assert_eq!(unneeded, 1);
        assert!(s.spawn.is_none());
        assert!(s.status.as_ref().unwrap().0.starts_with("Could not load"));
    }

    #[test]
    fn colour_steps_the_vehicles_colour_and_wraps() {
        let (rt, mut s, _l) = rig();
        world(|w| {
            w.in_car = true;
            w.colours = [9, 4];
        });
        open_at(&rt, &mut s, menu::Row::Colour(0));
        let calls = frame(&rt, &mut s, 0x0008);
        assert_eq!(only(&calls, N::SetVehicleColours), [&[CAR, 0, 4][..]]);
        // On foot: nothing to colour, and the menu says so.
        world(|w| w.in_car = false);
        frame(&rt, &mut s, 0);
        let calls = frame(&rt, &mut s, 0x0008);
        assert!(only(&calls, N::SetVehicleColours).is_empty());
        assert_eq!(s.status.as_ref().unwrap().0, "Get in a vehicle first");
    }

    #[test]
    fn open_menu_draws_boxes_then_each_line() {
        let (rt, mut s, _l) = rig();
        frame(&rt, &mut s, menu::OPEN_COMBO);
        let calls = frame(&rt, &mut s, 0);
        assert_eq!(only(&calls, N::DrawRect).len(), 3);
        let texts = only(&calls, N::TextLiteral);
        assert_eq!(texts.len(), 1 + s.menu.rows().len());
        let read = |p: u32| {
            let mut b = [0u8; LINE_BYTES as usize];
            rt.mem.read_bytes(p, &mut b);
            String::from_utf8_lossy(&b[..b.iter().position(|&x| x == 0).unwrap()]).into_owned()
        };
        assert_eq!(read(texts[0][2]), LITERAL_KEY);
        assert_eq!(read(texts[0][3]), TITLE);
        assert_eq!(read(texts[1][3]), "Add money  < $10,000 >");
        // Closed: nothing drawn.
        frame(&rt, &mut s, 0x2000);
        assert!(only(&frame(&rt, &mut s, 0), N::DrawRect).is_empty());
    }

    #[test]
    fn roles_follow_the_native_order() {
        for (i, (n, _)) in ROLES.iter().enumerate() {
            assert_eq!(*n as usize, i, "{n:?}");
        }
        assert!(
            MAX_LINES as usize > 1 + 9 + 1,
            "title, every row and a status line"
        );
    }

    #[test]
    fn open_menu_keeps_its_buttons_until_let_go() {
        use menu::{MENU_BUTTONS, OPEN_COMBO};
        const A: u16 = 0x1000;
        const X: u16 = 0x4000;
        // Closed: everything passes, except both stick clicks held together.
        assert_eq!(hide(A | X, false, 0), (A | X, 0));
        assert_eq!(hide(OPEN_COMBO | A, false, 0), (A, OPEN_COMBO));
        // Open: the menu's buttons are kept from the game, others pass.
        assert_eq!(hide(A | X, true, 0), (X, A));
        assert_eq!(hide(MENU_BUTTONS, true, 0), (0, MENU_BUTTONS));
        // Closed with B still held: B stays hidden until it is let go.
        const B: u16 = 0x2000;
        assert_eq!(hide(B, false, B), (0, B));
        assert_eq!(hide(0, false, B), (0, 0));
        assert_eq!(hide(B, false, 0), (B, 0));
    }

    #[test]
    fn colours_wrap_both_ways() {
        assert_eq!(step_colour(0, -1, 100), 99);
        assert_eq!(step_colour(99, 1, 100), 0);
        assert_eq!(step_colour(5, 1, 100), 6);
        assert_eq!(step_colour(7, 1, 0), 0, "no colours: stays in range");
    }

    #[test]
    fn game_time_wraps() {
        assert!(reached(10, 10));
        assert!(!reached(9, 10));
        assert!(reached(5, u32::MAX - 5));
    }

    #[test]
    fn text_is_cut_to_a_line_and_ended() {
        let rt = Runtime::new(xenon_rt::GuestMemory::new(1 << 16));
        rt.mem.write_bytes(0x100, &[0xff; 80]);
        write_text(&rt, 0x100, &"x".repeat(100));
        let mut got = [0u8; LINE_BYTES as usize];
        rt.mem.read_bytes(0x100, &mut got);
        assert_eq!(got[LINE_BYTES as usize - 1], 0);
        assert!(got[..LINE_BYTES as usize - 1].iter().all(|&b| b == b'x'));
        write_text(&rt, 0x100, "ab");
        rt.mem.read_bytes(0x100, &mut got[..3]);
        assert_eq!(&got[..3], b"ab\0");
    }
}
