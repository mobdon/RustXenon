//! A single-player cheat menu inside the game, in four tabs the shoulder
//! buttons switch between. Player: money, god mode, health and armour,
//! never wanted, setting and clearing the wanted level, fast run, a fixed
//! motorbike helmet, super jump and another model. Weapons: infinite
//! ammunition, weapon levels and explosive bullets. Vehicle: spawning one,
//! its colours, repair and vehicle god mode. World: the time of day, the
//! weather, slow motion, no gravity and a teleport to the map's waypoint.
//!
//! It is a mod: it runs when the folder `<home>\mods\cheat-menu\` exists,
//! the launcher has not switched it off (a `disabled` file in that folder),
//! and the game is offline. `cheats.toml` there lists the vehicles and
//! weapon levels (see [`config`]); without it the menu has the other rows.
//! It may also list built-in cheats of the game itself, which get a row
//! each on the Weapons tab. While the game runs an add-on pack, the pack's
//! own file there (`cheats-pack<n>.toml`) adds its vehicles, weapon sets
//! and game cheats: an add-on has models and weapons the base game lacks.
//!
//! The game's script machine calls the native in the role `script_wait`
//! from every script, every frame. The host wraps it; on the first call of
//! each game frame (by the game timer) it reads the pad, does what the menu
//! asks by calling the game's own natives (named by role in the game's
//! `hooks.toml`, see [`crate::natives`]), and draws the menu with the
//! game's box and text natives, so it uses the game's font. While the menu
//! is open the game does not see the buttons it uses ([`game_pad`]).
//!
//! The menu opens with both stick clicks, or from the game's phone: the
//! phone's script hashes each number dialled with the native in the role
//! `script_hash_key`, which the host wraps to see [`MENU_NUMBER`].

mod config;
mod layout;
mod menu;

use crate::kernel::net::NetMode;
use crate::natives::{Arg, Caller, Reply, CALL_BYTES};
use config::{Config, GameCheat};
use layout::Shape;
use menu::{Action, Menu, Row, Tab, Toggle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, TryLockError};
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
    CurrentWeapon,
    MaxClip,
    SetClip,
    SetAmmo,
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
    /// Hashes a string; the phone's script hashes each number dialled.
    HashKey,
    HelmetLook,
    RemoveHelmet,
    GiveHelmet,
    PlayerChar,
    PoliceIgnorePlayer,
    SetMaxWanted,
    /// Lands later unless [`N::ApplyWanted`] follows.
    SetWanted,
    ApplyWanted,
    RunSpeed,
    VehicleCanBeDamaged,
    VehicleShowsDamage,
    VehicleProofs,
    VehicleTyresCanBurst,
    SetTime,
    /// Does not check its weather type: only 0 to 7 may be passed.
    ForceWeather,
    ReleaseWeather,
    TimeScale,
    GravityOff,
    /// The shadow of the next text drawn.
    TextShadow,
    /// The add-on pack the game runs, as its result; 0 is the base game.
    Pack,
    /// Runs a built-in cheat of the game by number. It does not check the
    /// number: only one the config let through may be passed.
    GameCheat,
    /// Whether the game has a model, by its hash. Unlike the natives that
    /// load one, it is safe to ask about a model the game does not have.
    ModelExists,
    // From here on a game's hook file may lack any: see [`REQUIRED`].
    /// The first map marker with a sprite, as its result; 0 is none.
    FirstMarker,
    MarkerExists,
    /// A map marker's position: a vector result, so [`N::CopyVectors`]
    /// must follow it.
    MarkerPosition,
    /// Not a native: the script machine's step after each one, which
    /// copies vector results out of the call record.
    CopyVectors,
    /// Asks for the ground's collision around a point to be loaded.
    RequestCollision,
    /// Given a height of [`FIND_GROUND`] or lower it finds the ground
    /// itself. Moves the vehicle of a character that is in one.
    SetCharPosition,
    CharInAir,
    CharVelocity,
    SetCharVelocity,
    /// Builds a player a new character with another model; 0 is the
    /// game's own. It does not check that the model is loaded.
    SetPlayerModel,
    /// An explosion at a point: x, y, z, its kind, size, sound, whether
    /// it is hidden, and its camera shake.
    AddExplosion,
    /// Not a native: the game hands it the hits of each shot (r4 the
    /// shooter, r6 the hit list, r7 its length), and of other blows.
    /// Wrapped, never called.
    WeaponHits,
    /// Not a native: the address of the player's character, as its
    /// result; 0 while there is none. It only reads, so the wrapper of
    /// [`N::WeaponHits`] calls it on whatever thread the game shoots on.
    PlayerCharacter,
}

/// Each native's role name, in the order of [`N`].
const ROLES: [(N, &str); 66] = [
    (N::Wait, "script_wait"),
    (N::GameTimer, "script_game_timer"),
    (N::AddMoney, "script_add_money"),
    (N::PlayerInvincible, "script_player_invincible"),
    (N::SetHealth, "script_set_health"),
    (N::AddArmour, "script_add_armour"),
    (N::ClearWanted, "script_clear_wanted"),
    (N::GiveWeapon, "script_give_weapon"),
    (N::CurrentWeapon, "script_current_weapon"),
    (N::MaxClip, "script_max_clip"),
    (N::SetClip, "script_set_clip"),
    (N::SetAmmo, "script_set_ammo"),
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
    (N::HashKey, "script_hash_key"),
    (N::HelmetLook, "script_helmet_look"),
    (N::RemoveHelmet, "script_remove_helmet"),
    (N::GiveHelmet, "script_give_helmet"),
    (N::PlayerChar, "script_player_char"),
    (N::PoliceIgnorePlayer, "script_police_ignore_player"),
    (N::SetMaxWanted, "script_set_max_wanted"),
    (N::SetWanted, "script_set_wanted"),
    (N::ApplyWanted, "script_apply_wanted"),
    (N::RunSpeed, "script_run_speed"),
    (N::VehicleCanBeDamaged, "script_vehicle_can_be_damaged"),
    (N::VehicleShowsDamage, "script_vehicle_shows_damage"),
    (N::VehicleProofs, "script_vehicle_proofs"),
    (N::VehicleTyresCanBurst, "script_vehicle_tyres_can_burst"),
    (N::SetTime, "script_set_time"),
    (N::ForceWeather, "script_force_weather"),
    (N::ReleaseWeather, "script_release_weather"),
    (N::TimeScale, "script_time_scale"),
    (N::GravityOff, "script_gravity_off"),
    (N::TextShadow, "script_text_shadow"),
    (N::Pack, "script_addon_pack"),
    (N::GameCheat, "script_game_cheat"),
    (N::ModelExists, "script_model_exists"),
    (N::FirstMarker, "script_first_marker"),
    (N::MarkerExists, "script_marker_exists"),
    (N::MarkerPosition, "script_marker_position"),
    (N::CopyVectors, "script_copy_vectors"),
    (N::RequestCollision, "script_request_collision"),
    (N::SetCharPosition, "script_set_char_position"),
    (N::CharInAir, "script_char_in_air"),
    (N::CharVelocity, "script_char_velocity"),
    (N::SetCharVelocity, "script_set_char_velocity"),
    (N::SetPlayerModel, "script_set_player_model"),
    (N::AddExplosion, "script_add_explosion"),
    (N::WeaponHits, "weapon_hits"),
    (N::PlayerCharacter, "player_character"),
];
/// How many of [`ROLES`], from the first, the menu cannot run without. A
/// game's hook file may lack any role after them, or the build its
/// function: the menu then has no row for what needs it.
const REQUIRED: usize = 53;
/// The address of a native past [`REQUIRED`] that this game lacks.
const ABSENT: u32 = 0;
/// What the teleport row and the super jump row call.
const TELEPORT: [N; 6] = [
    N::FirstMarker,
    N::MarkerExists,
    N::MarkerPosition,
    N::CopyVectors,
    N::RequestCollision,
    N::SetCharPosition,
];
const SUPER_JUMP: [N; 3] = [N::CharInAir, N::CharVelocity, N::SetCharVelocity];
/// What the explosive bullets row needs: [`N::WeaponHits`] is [`ABSENT`]
/// unless it was wrapped, which needs [`N::PlayerCharacter`] too.
const EXPLOSIVE_BULLETS: [N; 2] = [N::WeaponHits, N::AddExplosion];
/// Where the game's code goes on after its call of [`N::WeaponHits`] for a
/// gun's shot, by role in the hook file's `[data]`: a shot that hits at
/// once, and a travelling bullet (sniper rifles). Its other calls are
/// blows and vehicles' guns.
const SHOT_RETURNS: [&str; 2] = ["instant_hit_return", "delayed_hit_return"];
/// A shot's hit list as [`N::WeaponHits`] gets it: entries of `HIT_BYTES`,
/// at most `MAX_HITS`, in order along the shot, so things it went through
/// (glass) come first. Each starts with a word that is 0 for no hit; the
/// point hit, x, y and z, is at `HIT_POINT`.
const HIT_BYTES: u32 = 0x60;
const MAX_HITS: u32 = 40;
const HIT_POINT: u32 = 0x10;
/// The most impacts waiting for their explosion: the game keeps no more
/// than 8 explosions of this kind at once and drops the rest.
const MAX_IMPACTS: usize = 8;
/// The explosion at an impact, as the game's own exploding sniper rounds
/// make it: its first kind (a grenade's), at the kind's own size, heard,
/// not hidden, with the kind's own camera shake.
const IMPACT_KIND: u32 = 0;
const IMPACT_SIZE: f32 = 1.0;
const IMPACT_HEARD: u32 = 1;
const IMPACT_HIDDEN: u32 = 0;
const IMPACT_SHAKE: f32 = -1.0;
/// No impact this close to the player explodes (the game's units, metres).
/// In runs, a blast 1.7 m away killed the player and one 6.5 m away still
/// knocked them back and hurt them.
const SAFE_DISTANCE: f32 = 8.0;

/// Text lines: the title, the largest tab's rows, the status line and the
/// tab names, with room to spare.
const MAX_LINES: u32 = 16;
/// Bytes per line, its closing zero included; longer text is cut.
const LINE_BYTES: u32 = 64;
/// The guest block: call records, then the text key, then the lines. Each
/// line keeps its own place, as the game may read text after the call.
const TEXT_AT: u32 = CALL_BYTES;
/// Room for the text key: the game copies at most this many bytes of one.
const KEY_BYTES: u32 = 16;
const LINES_AT: u32 = TEXT_AT + KEY_BYTES;
/// Each line has a buffer for its name and one for its choice.
const BLOCK_BYTES: u32 = LINES_AT + 2 * MAX_LINES * LINE_BYTES;

/// The width of the game's own text for its height: its default scale is
/// 0.48 across and 1.12 down. Equal scales draw letters too wide.
const TEXT_WIDTH: f32 = 0.48 / 1.12;
/// The text-shadow native's arguments for none: amount, then a colour
/// (red, green, blue, alpha), as the game's scripts pass them.
const NO_SHADOW: [u32; 5] = [0, 0, 0, 0, 255];
const TITLE: &str = "Cheats";
const LEAVE_FIRST: &str = "Leave the vehicle first";
/// Full health and armour; the game caps them at its own maximum.
const FULL_HEALTH: u32 = 200;
const FULL_ARMOUR: u32 = 100;
/// Ammunition kept in the held weapon while infinite ammunition is on; the
/// game caps it at the weapon's own maximum.
const FULL_AMMO: u32 = 9999;
/// The toggles in [`REFRESHED`] and the helmet look are set again this
/// often, in case the game resets them (after a death, arrest or mission
/// start, or when it rebuilds the character).
const REFRESH_MS: u32 = 1000;
/// The toggles set again every [`REFRESH_MS`] while on. Infinite ammunition
/// runs every frame instead, and nothing resets gravity.
const REFRESHED: [Toggle; 5] = [
    Toggle::God,
    Toggle::NeverWanted,
    Toggle::FastRun,
    Toggle::VehicleGod,
    Toggle::SlowMotion,
];
/// The highest wanted level the player can gain while never wanted is on.
const NO_WANTED: u32 = 0;
/// Run speed multipliers; the game's own scripts go no higher than this.
const FAST_RUN: f32 = 1.45;
const NORMAL_RUN: f32 = 1.0;
/// Time scales.
const SLOW_MOTION: f32 = 0.4;
const NORMAL_TIME: f32 = 1.0;
/// The minute the time row sets with its hour.
const ON_THE_HOUR: u32 = 0;
const VEHICLE_FIRST: &str = "Get in a vehicle first";
/// Dialling this on the game's phone opens the menu. Short, so it is none
/// of the game's own numbers.
const MENU_NUMBER: &str = "1337";
/// The helmet look that leaves the pick to the game.
const RANDOM_HELMET: u32 = u32::MAX;
/// How long a model may take to load before the menu gives up on it.
const LOAD_TIMEOUT_MS: u32 = 5000;
/// The model hash that stands for the game's own model of the player.
const DEFAULT_MODEL: u32 = 0;
/// A height no ground is at: the set-position native, given one this low,
/// puts the character on the ground there itself.
const FIND_GROUND: f32 = -100.0;
/// The height collision is asked for at a waypoint, which has none of its
/// own.
const WAYPOINT_HEIGHT: f32 = 0.0;
/// The upward speed a super jump starts with, in the game's units a
/// second; a plain jump starts several times slower.
const SUPER_JUMP_UP: f32 = 15.0;
/// The least upward speed that counts as a jump: stepping off a ledge
/// starts at none.
const JUMP_MIN_UP: f32 = 1.0;
/// How long a status message stays.
const STATUS_MS: u32 = 3000;
/// Without a tick for this long (host ms) the menu counts as closed for the
/// pad: scripts stop while the game is paused or loading, and the game's
/// own screens need the buttons then.
const OPEN_STALE_MS: u32 = 250;
/// The give-weapon native's last argument: do not put the weapon in hand.
const KEEP_HELD_WEAPON: u32 = 0;
/// The create-vehicle native's last argument, as the game's scripts pass it.
const SCRIPT_OWNED: u32 = 1;
/// The remove-helmet native's last argument: at once, no animation.
const AT_ONCE: u32 = 1;

static STATE: Mutex<Option<Cheats>> = Mutex::new(None);
static WAIT: OnceLock<GuestFn> = OnceLock::new();
static HASH_KEY: OnceLock<GuestFn> = OnceLock::new();
static WEAPON_HITS: OnceLock<GuestFn> = OnceLock::new();
/// What [`weapon_hits`] needs of the game.
static SHOTS: OnceLock<Shots> = OnceLock::new();
/// Whether the explosive bullets toggle is on. The game handles a shot on
/// a thread of its own choosing, which cannot wait for the menu.
static EXPLOSIVE: AtomicBool = AtomicBool::new(false);
/// Where the player's shots stopped since the menu's last tick, which
/// makes their explosions: natives are called from a script only.
static IMPACTS: Mutex<Vec<[f32; 3]>> = Mutex::new(Vec::new());
/// The menu's number was dialled; the next tick opens the menu.
static DIALLED: AtomicBool = AtomicBool::new(false);
/// Whether the menu is installed, for [`game_pad`].
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Host time (ms, never 0) of the last tick that left the menu open; 0
/// when it is closed.
static OPEN_AT: AtomicU32 = AtomicU32::new(0);
/// Buttons the game must not see until they are let go.
static SWALLOWED: AtomicU16 = AtomicU16::new(0);

/// Turns the menu on for this run when its mod folder is there and on, the
/// game is offline and its hook file names every native it needs. Call
/// after the kernel is installed and before [`Runtime::share`].
pub fn install(rt: &mut Runtime, sha256: &str, home: &Path, net: NetMode) {
    let dir = home.join(MODS_DIR).join(MOD_DIR);
    match wanted(&dir, net) {
        Wanted::NoMod => return,
        Wanted::Off(why) => return log(why),
        Wanted::On => {}
    }
    let config = read_config(&dir, CONFIG_FILE);
    if config.text_key.is_empty() {
        return log("off: cheats.toml needs text_key, the game's text key for a literal string");
    }
    let names = ROLES.map(|r| r.1);
    let found = crate::hook_roles::each_role(sha256, names);
    if found[..REQUIRED].iter().any(Option::is_none) {
        return log("off: this game's hook file does not name the natives it needs");
    }
    let in_build = |a: &u32| rt.function(*a).is_some();
    let mut natives = found.map(|a| a.filter(in_build).unwrap_or(ABSENT));
    if let Some(i) = natives[..REQUIRED].iter().position(|&a| a == ABSENT) {
        return log(&format!("off: this build lacks the native {}", names[i]));
    }
    let (hits, player_character) = (N::WeaponHits as usize, natives[N::PlayerCharacter as usize]);
    let returns = crate::hook_roles::data(sha256, SHOT_RETURNS);
    if !wrap_weapon_hits(rt, natives[hits], player_character, returns) {
        natives[hits] = ABSENT;
    }
    let block = crate::kernel::k().pool_alloc(rt, BLOCK_BYTES);
    *STATE.lock().unwrap() = Some(Cheats::new(rt, natives, block, config, dir));
    crate::hook_roles::wrap(
        rt,
        [natives[N::Wait as usize], natives[N::HashKey as usize]],
        [(&WAIT, wait), (&HASH_KEY, hash_key)],
        "cheat menu",
    );
    ACTIVE.store(true, Ordering::Relaxed);
    log("on: click both sticks (C and X on the keyboard) to open it");
}

/// Where the game's calls of [`N::WeaponHits`] for a gun's shot return to,
/// and its function that names the player's character.
struct Shots {
    returns: [u32; 2],
    player_character: u32,
}

/// Whether the byte at `at` is none of the game's to read: past its
/// memory, or, with guarded memory, on a page it never got, where a read
/// would stop the run as a wild pointer of the game's.
fn outside(rt: &Runtime, at: u32) -> bool {
    at as usize >= rt.mem.len() || !xenon_rt::guard::readable(at, 1)
}

/// Wraps the game's function at `hits`, the role of [`N::WeaponHits`], for
/// the explosive bullets toggle, when the game has it, the function
/// `player_character` of [`N::PlayerCharacter`] and the `returns` of [`SHOT_RETURNS`].
/// Returns whether it did: without, the menu has no such row.
fn wrap_weapon_hits(
    rt: &mut Runtime,
    hits: u32,
    player_character: u32,
    returns: Option<[u32; 2]>,
) -> bool {
    let Some(returns) = returns.filter(|_| hits != ABSENT && player_character != ABSENT) else {
        return false;
    };
    let _ = SHOTS.set(Shots {
        returns,
        player_character,
    });
    crate::hook_roles::wrap(rt, [hits], [(&WEAPON_HITS, weapon_hits)], "cheat menu");
    true
}

/// The wrapped [`N::WeaponHits`]. While the toggle is on, a shot of the
/// player's gun notes where it stopped, and the menu's next tick makes an
/// explosion there. Every gun's shot comes here; the game's own exploding
/// rounds go off in one pack, for sniper rifles only.
fn weapon_hits(rt: &Runtime, c: &mut Context) {
    let on = EXPLOSIVE.load(Ordering::Relaxed);
    let shot = SHOTS
        .get()
        .filter(|s| on && s.returns.contains(&(c.lr as u32)));
    if let Some(s) = shot {
        note_impact(rt, c, s);
    }
    (WEAPON_HITS.get().unwrap())(rt, c)
}

/// Notes where the shot in `c`'s arguments stopped, when the player fired
/// it and it hit something.
fn note_impact(rt: &Runtime, c: &Context, s: &Shots) {
    let Some(at) = impact(&rt.mem, c.r[6] as u32, c.r[7] as u32 as i32) else {
        return;
    };
    // Only compared, never read: the shooter may be a vehicle.
    let shooter = c.r[4] as u32;
    if shooter == 0 || shooter != player_character(rt, c, s.player_character) {
        return;
    }
    let mut impacts = impacts();
    if impacts.len() < MAX_IMPACTS {
        impacts.push(at);
    }
}

/// The address of the player's character, from the game's own function at
/// `at`, run on a copy of the shot's context `c`; 0 for none.
fn player_character(rt: &Runtime, c: &Context, at: u32) -> u32 {
    let mut own = c.clone();
    rt.call(&mut own, at);
    own.r[3] as u32
}

/// Where a shot stopped: the point of the last of the first `count`
/// entries of its hit list at `list` that hit something, as those before
/// it are things it went through. None for a miss.
fn impact(m: &xenon_rt::GuestMemory, list: u32, count: i32) -> Option<[f32; 3]> {
    let count = count.clamp(0, MAX_HITS as i32) as u32;
    let hit = (0..count)
        .rev()
        .map(|i| list + i * HIT_BYTES)
        .find(|&e| m.read_u32(e) != 0)?;
    let word = |k: u32| f32::from_bits(m.read_u32(hit + HIT_POINT + 4 * k));
    Some([word(0), word(1), word(2)])
}

/// Whether the points `a` and `b` are closer than [`SAFE_DISTANCE`].
fn near(a: [f32; 3], b: [f32; 3]) -> bool {
    let squared: f32 = (0..3).map(|i| (a[i] - b[i]).powi(2)).sum();
    squared < SAFE_DISTANCE * SAFE_DISTANCE
}

/// [`IMPACTS`]; a panic while one is noted leaves it usable for the next.
fn impacts() -> std::sync::MutexGuard<'static, Vec<[f32; 3]>> {
    IMPACTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// `m` unless another thread holds it. A script error raised by a native
/// the menu called unwinds through the tick (a guest longjmp, see
/// `xenon_rt::jump`) and poisons [`STATE`]; the menu's state is host data
/// and stays usable, so the menu goes on instead of dying silently.
fn try_unpoisoned<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Poisoned(p)) => {
            log("a script error unwound through the menu's tick");
            m.clear_poison();
            Some(p.into_inner())
        }
    }
}

/// A line in the game's log, under the mod's name.
fn log(text: &str) {
    crate::log(&format!("cheat menu: {text}"));
}

/// The file of add-on pack `pack`'s own rows, beside [`CONFIG_FILE`].
fn pack_file(pack: u32) -> String {
    format!("cheats-pack{pack}.toml")
}

/// The mod's file `name` in `dir`, parsed. A missing file is an empty
/// config; every problem is logged under the file's name.
fn read_config(dir: &Path, name: &str) -> Config {
    let mut warn = Vec::new();
    let config = match std::fs::read_to_string(dir.join(name)) {
        Ok(text) => config::parse(&text, &mut warn),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(e) => {
            warn.push(e.to_string());
            Config::default()
        }
    };
    for w in warn {
        log(&format!("{name}: {w}"));
    }
    config
}

/// Whether the mod in `dir` should run in a game in network mode `net`.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    /// No mod folder: nothing to say.
    NoMod,
    /// Not this run, and why (for the log).
    Off(&'static str),
    On,
}

fn wanted(dir: &Path, net: NetMode) -> Wanted {
    if !dir.is_dir() {
        Wanted::NoMod
    } else if net != NetMode::Offline {
        Wanted::Off("off: single player only")
    } else if dir.join(MOD_OFF).exists() {
        Wanted::Off("switched off in the launcher")
    } else {
        Wanted::On
    }
}

/// The wrapped per-frame native: the menu's tick, then the game's own.
/// Scripts call it hundreds of times a frame, so everything past the
/// frame check runs once a frame.
fn wait(rt: &Runtime, c: &mut Context) {
    // Never block a script: a busy menu skips this call.
    if let Some(mut s) = try_unpoisoned(&STATE) {
        let due = s.as_mut().and_then(|s| Some((s.new_frame(rt, c)?, s)));
        if let Some((now, s)) = due {
            let buttons = crate::kernel::input::held_buttons();
            let was_open = s.menu.is_open();
            s.tick(rt, c, now, crate::vehicle::player().map(|p| p.0), buttons);
            if was_open {
                // A button the menu just used (B that closed it) stays
                // hidden from the game until it is let go.
                SWALLOWED.fetch_or(buttons & menu::MENU_BUTTONS, Ordering::Relaxed);
            }
            let open_at = if s.menu.is_open() {
                crate::ms().max(1)
            } else {
                0
            };
            OPEN_AT.store(open_at, Ordering::Relaxed);
        }
    }
    (WAIT.get().unwrap())(rt, c);
}

/// Whether a menu last ticked open at host time `open_at` (0: closed)
/// still holds its buttons at host time `now`.
fn holds_pad(open_at: u32, now: u32) -> bool {
    open_at != 0 && now.wrapping_sub(open_at) < OPEN_STALE_MS
}

/// The wrapped string hash: notes when the string is the menu's number,
/// then hashes as the game does. Other scripts hash other strings.
fn hash_key(rt: &Runtime, c: &mut Context) {
    // Before the original: its result overwrites the argument.
    let text = crate::natives::arg(rt, c.r[3] as u32, 0);
    if is_menu_number(rt, text) {
        DIALLED.store(true, Ordering::Relaxed);
    }
    (HASH_KEY.get().unwrap())(rt, c);
}

/// Whether the zero-ended string at `text` is exactly [`MENU_NUMBER`].
fn is_menu_number(rt: &Runtime, text: u32) -> bool {
    let want = MENU_NUMBER.as_bytes();
    let end = text.checked_add(want.len() as u32);
    // A string outside guest memory is not ours to read.
    if text == 0 || end.map_or(true, |e| e as usize >= rt.mem.len()) {
        return false;
    }
    let mut got = [0u8; MENU_NUMBER.len() + 1];
    rt.mem.read_bytes(text, &mut got);
    got[..want.len()] == *want && got[want.len()] == 0
}

/// The pad the game sees: without the menu's buttons while it is open, and
/// without a button the menu used until it is let go.
pub fn game_pad(p: Pad) -> Pad {
    if !ACTIVE.load(Ordering::Relaxed) {
        return p;
    }
    let open = holds_pad(OPEN_AT.load(Ordering::Relaxed), crate::ms());
    // One step, so a button the tick adds meanwhile is not lost.
    let mut before = SWALLOWED.load(Ordering::Relaxed);
    while let Err(now) = SWALLOWED.compare_exchange_weak(
        before,
        hide(p.buttons, open, before).1,
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        before = now;
    }
    Pad {
        buttons: hide(p.buttons, open, before).0,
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

/// What a model is loaded for, by its index in the config's list.
#[derive(Clone, Copy)]
enum Load {
    /// To spawn this vehicle.
    Vehicle(usize),
    /// To give the player this model.
    Player(usize),
}

/// A model being loaded, and when the menu gives up on it.
struct Loading {
    what: Load,
    until: u32,
}

/// The velocity that makes a jump a super jump, for a character on foot
/// that was or was not in the air a frame ago, is or is not now, and moves
/// at `v` (x, y, up); None when no jump has just started.
// shortcut: anything that throws the player up off the ground (a blast, a car, a ramp at speed) counts as a jump, read the jump button or the character's jump state once a role for one is known.
fn super_jump(was_in_air: bool, in_air: bool, v: [f32; 3]) -> Option<[f32; 3]> {
    (!was_in_air && in_air && v[2] > JUMP_MIN_UP).then_some([v[0], v[1], SUPER_JUMP_UP])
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
    /// The mod's folder, for the add-on packs' files.
    dir: PathBuf,
    /// The main file, as read.
    main: Config,
    /// The add-on pack `config` is for; 0: the base game.
    pack: u32,
    /// What the menu offers now: the main file, then the pack's file.
    config: Config,
    /// Model hash of each vehicle and each player model in the config.
    vehicle_models: Vec<u32>,
    player_models: Vec<u32>,
    menu: Menu,
    /// Game time of the last frame handled.
    frame: Option<u32>,
    /// When the toggles in [`REFRESHED`] and the helmet look are set again.
    refresh_at: u32,
    loading: Option<Loading>,
    /// Whether the player was in the air at the last tick with super jump
    /// on.
    in_air: bool,
    /// The game has built the player a new character since their handle
    /// was last asked for.
    rebuilt: bool,
    /// A message under the rows, and the game time it goes.
    status: Option<(String, u32)>,
}

impl Cheats {
    /// The menu for `config`, the main file of the mod folder `dir`,
    /// calling `natives` (in the order of [`N`]), with its guest block of
    /// [`BLOCK_BYTES`] at `block`.
    fn new(
        rt: &Runtime,
        natives: [u32; ROLES.len()],
        block: u32,
        config: Config,
        dir: PathBuf,
    ) -> Cheats {
        write_text(rt, block + TEXT_AT, &config.text_key);
        let mut cheats = Cheats {
            natives,
            caller: Caller::new(block),
            block,
            dir,
            main: config,
            pack: 0,
            config: Config::default(),
            vehicle_models: Vec::new(),
            player_models: Vec::new(),
            menu: Menu::new(0, 0, false, 0),
            frame: None,
            refresh_at: 0,
            loading: None,
            in_air: false,
            rebuilt: false,
            status: None,
        };
        cheats.use_pack(rt, 0);
        cheats
    }

    /// Makes the rows those of the add-on pack the game runs now (0: the
    /// base game): the main file's, then the pack's own file's. The menu
    /// starts over, closed and with its toggles off.
    // shortcut: a toggle left on in the game stays on there, unseen; carry the toggles over if a pack change turns out to keep the player's state.
    fn use_pack(&mut self, rt: &Runtime, pack: u32) {
        self.pack = pack;
        self.config = self.main.clone();
        if pack != 0 {
            let name = pack_file(pack);
            let extra = read_config(&self.dir, &name);
            if extra.has_other_keys() {
                log(&format!(
                    "{name}: only vehicles, models, weapons and game_cheats are read from a pack's file"
                ));
            }
            let left_out = self.config.add(extra);
            if left_out > 0 {
                let most = config::MAX_GAME_CHEATS;
                log(&format!(
                    "{name}: {left_out} game cheats left out, the menu has rows for {most}"
                ));
            }
        }
        for cheat in &mut self.config.game_cheats {
            if cheat.flag.is_some_and(|at| outside(rt, at)) {
                let name = &cheat.name;
                log(&format!(
                    "game cheat {name:?}: its flag is outside the game's memory, so its row shows no state"
                ));
                cheat.flag = None;
            }
        }
        let c = &self.config;
        let hashes = |list: &[config::Model]| -> Vec<u32> {
            (list.iter().map(|m| config::model_hash(&m.model))).collect()
        };
        self.vehicle_models = hashes(&c.vehicles);
        self.player_models = hashes(&c.models);
        let mut menu = Menu::new(
            c.weapons.len(),
            c.vehicles.len(),
            !c.colours.is_empty(),
            c.helmets as usize,
        );
        // The rows only some games and some players' files have.
        let (toggle, models) = (Row::Toggle, c.models.len());
        let extra = [
            (
                self.has(&EXPLOSIVE_BULLETS),
                Tab::Weapons,
                toggle(Toggle::ExplosiveBullets),
                0,
            ),
            (
                self.has(&SUPER_JUMP),
                Tab::Player,
                toggle(Toggle::SuperJump),
                0,
            ),
            // The first choice is the game's own model; alone it is no choice.
            (
                self.has(&[N::SetPlayerModel]) && models > 0,
                Tab::Player,
                Row::Model,
                models + 1,
            ),
            (
                self.has(&TELEPORT) && c.waypoint_sprite.is_some(),
                Tab::World,
                Row::Teleport,
                0,
            ),
        ];
        for (_, tab, row, choices) in extra.into_iter().filter(|e| e.0) {
            menu = menu.with_row(tab, row, choices);
        }
        self.menu = menu.with_game_cheats(c.game_cheats.len());
        // A pending load names its model by its place in the old list.
        self.loading = None;
        if pack != 0 {
            let (v, w, g) = (c.vehicles.len(), c.weapons.len(), c.game_cheats.len());
            log(&format!(
                "add-on pack {pack}: {v} vehicles, {w} weapon sets, {g} game cheats"
            ));
        }
    }

    fn call<const K: usize>(&self, rt: &Runtime, c: &mut Context, n: N, args: [Arg; K]) -> Reply {
        self.caller.call(rt, c, self.natives[n as usize], args)
    }

    /// Whether this game has every one of `natives`.
    fn has(&self, natives: &[N]) -> bool {
        natives.iter().all(|&n| self.natives[n as usize] != ABSENT)
    }

    /// The player `player` with their character as the game names it now;
    /// None while they have none. The handle changes when the game builds
    /// the character anew, and the natives do not check a stale one.
    fn me(&mut self, rt: &Runtime, c: &mut Context, player: u32) -> Option<Me> {
        self.rebuilt = false;
        let char = self
            .call(rt, c, N::PlayerChar, [Arg::Int(player), Arg::Slot(0)])
            .slot(0);
        (char != 0).then_some(Me { player, char })
    }

    /// `me`, asked for again if a model change has built the player a new
    /// character since.
    fn fresh(&mut self, rt: &Runtime, c: &mut Context, me: Me) -> Option<Me> {
        if self.rebuilt {
            self.me(rt, c, me.player)
        } else {
            Some(me)
        }
    }

    /// The game time, when this is the first call of a new game frame.
    fn new_frame(&mut self, rt: &Runtime, c: &mut Context) -> Option<u32> {
        let now = self.call(rt, c, N::GameTimer, [Arg::Slot(0)]).slot(0);
        let before = self.frame.replace(now);
        if before.is_some_and(|b| !reached(now, b)) {
            // A save load set the game's clock back to the save's. What was
            // timed on the old clock would wait for it to catch up, for
            // hours: the refresh is due now, and the message, the vehicle
            // being loaded and the shots' impacts belong to the game that
            // was left.
            self.refresh_at = now;
            self.status = None;
            self.loading = None;
            impacts().clear();
        }
        (before != Some(now)).then_some(now)
    }

    /// Once a game frame, at game time `now`, for the player `player`
    /// (None until a script names them) holding `buttons`: the toggles
    /// that are on, a pending spawn, the asked-for action and the drawing.
    fn tick(&mut self, rt: &Runtime, c: &mut Context, now: u32, player: Option<u32>, buttons: u16) {
        // Taken every frame, first, so none waits for a later frame.
        let impacts = std::mem::take(&mut *impacts());
        let Some(player) = player else {
            return;
        };
        // Asked every frame, not kept.
        let Some(me) = self.me(rt, c, player) else {
            return;
        };
        // Asked every frame, first: the game can change pack without
        // restarting (another pack's save, a new game from its menu), and
        // nothing of the old pack may be asked for after that. Not with the
        // refresh below: a save load sets the game's clock to the save's,
        // which can put the next refresh hours off.
        let pack = self.call(rt, c, N::Pack, []).result;
        if pack != self.pack {
            self.use_pack(rt, pack);
        }
        if DIALLED.swap(false, Ordering::Relaxed) {
            self.menu.open();
        }
        if reached(now, self.refresh_at) {
            self.refresh_at = now.wrapping_add(REFRESH_MS);
            for t in REFRESHED {
                if self.menu.is_on(t) {
                    self.switch(rt, c, me, t, true);
                }
            }
            if let Some(look) = self.menu.helmet() {
                self.call(rt, c, N::HelmetLook, [Arg::Int(me.char), Arg::Int(look)]);
            }
        }
        if self.menu.is_on(Toggle::InfiniteAmmo) {
            self.fill_weapon(rt, c, me);
        }
        if self.menu.is_on(Toggle::SuperJump) {
            self.boost_jump(rt, c, me);
        }
        if let Some(l) = self.loading.take() {
            self.loading = self.load(rt, c, me, l, now);
        }
        let Some(me) = self.fresh(rt, c, me) else {
            return;
        };
        if let Some(a) = self.menu.update(buttons, now) {
            self.act(rt, c, me, a, now);
        }
        let explosive = self.menu.is_on(Toggle::ExplosiveBullets);
        EXPLOSIVE.store(explosive, Ordering::Relaxed);
        let Some(me) = self.fresh(rt, c, me) else {
            return;
        };
        if explosive && !impacts.is_empty() {
            self.explode(rt, c, me, &impacts);
        }
        if self.menu.is_open() {
            self.draw(rt, c, me, now);
        }
    }

    fn say(&mut self, text: String, now: u32) {
        self.status = Some((text, now.wrapping_add(STATUS_MS)));
    }

    /// An explosion at each of `impacts`, where shots of the player's
    /// stopped, but none within [`SAFE_DISTANCE`] of the player `me`.
    fn explode(&self, rt: &Runtime, c: &mut Context, me: Me, impacts: &[[f32; 3]]) {
        let (f, int, slot) = (Arg::Float, Arg::Int, Arg::Slot);
        let at = self.call(
            rt,
            c,
            N::CharPosition,
            [int(me.char), slot(0), slot(0), slot(0)],
        );
        let me_at = [0, 1, 2].map(|i| at.slot_f32(i));
        let (kind, size, heard) = (int(IMPACT_KIND), f(IMPACT_SIZE), int(IMPACT_HEARD));
        let (hidden, shake) = (int(IMPACT_HIDDEN), f(IMPACT_SHAKE));
        for &[x, y, z] in impacts.iter().filter(|&&p| !near(p, me_at)) {
            let args = [f(x), f(y), f(z), kind, size, heard, hidden, shake];
            self.call(rt, c, N::AddExplosion, args);
        }
    }

    fn act(&mut self, rt: &Runtime, c: &mut Context, me: Me, a: Action, now: u32) {
        let int = Arg::Int;
        match a {
            Action::AddMoney(n) => {
                self.call(rt, c, N::AddMoney, [int(me.player), int(n)]);
                self.say(format!("Added {}", menu::dollars(n)), now);
            }
            Action::Helmet(look) => {
                let index = look.unwrap_or(RANDOM_HELMET);
                self.call(rt, c, N::HelmetLook, [int(me.char), int(index)]);
                // The look is read when a helmet goes on: swap the one worn
                // now, so the player sees each look as they pick it.
                if self.vehicle(rt, c, me).is_some() {
                    self.call(rt, c, N::RemoveHelmet, [int(me.player), int(AT_ONCE)]);
                    self.call(rt, c, N::GiveHelmet, [int(me.player)]);
                }
                let shown = look.map_or("random".into(), |n| (n + 1).to_string());
                self.say(format!("Bike helmet: {shown}"), now);
            }
            Action::Toggle(t, on) => {
                self.switch(rt, c, me, t, on);
                if on && t == Toggle::God {
                    self.heal(rt, c, me);
                }
                if t == Toggle::SuperJump {
                    // Switched on in mid-air is no jump starting.
                    self.in_air = true;
                }
                self.say(format!("{} {}", t.name(), on_or_off(on)), now);
            }
            Action::Heal => {
                self.heal(rt, c, me);
                self.say("Health and armour full".into(), now);
            }
            Action::Wanted(level) => {
                if self.menu.is_on(Toggle::NeverWanted) {
                    return self.say("Switch Never wanted off first".into(), now);
                }
                // Never wanted, since switched off, may have left the cap low.
                self.call(rt, c, N::SetMaxWanted, [int(menu::MAX_WANTED)]);
                self.call(rt, c, N::SetWanted, [int(me.player), int(level)]);
                self.call(rt, c, N::ApplyWanted, [int(me.player)]);
                self.say(format!("Wanted level {level}"), now);
            }
            Action::Weapons(i) => {
                let set = &self.config.weapons[i];
                let (give, name) = (set.give.clone(), set.name.clone());
                for g in give {
                    self.call(
                        rt,
                        c,
                        N::GiveWeapon,
                        [
                            int(me.char),
                            int(g.weapon),
                            int(g.ammo),
                            int(KEEP_HELD_WEAPON),
                        ],
                    );
                }
                self.say(format!("Weapons: {name}"), now);
            }
            Action::ClearWanted => {
                self.call(rt, c, N::ClearWanted, [int(me.player)]);
                self.say("Wanted level cleared".into(), now);
            }
            Action::Spawn(i) => self.start_load(rt, c, me, Load::Vehicle(i), now),
            Action::Model(Some(i)) => self.start_load(rt, c, me, Load::Player(i), now),
            Action::Model(None) => {
                // A model still loading for the player is wanted no more:
                // it would replace this one as it arrives.
                if let Some(l) = self.loading.take_if(|l| matches!(l.what, Load::Player(_))) {
                    let (hash, _) = self.model(l.what);
                    self.call(rt, c, N::ModelUnneeded, [int(hash)]);
                }
                self.set_model(rt, c, me, DEFAULT_MODEL, now);
                self.say("Model: default".into(), now);
            }
            Action::Teleport => self.teleport(rt, c, me, now),
            Action::Colour { part, step } => match self.vehicle(rt, c, me) {
                Some(car) => {
                    let mut cols = self.colours(rt, c, car);
                    cols[part] = step_colour(cols[part], step, self.config.colours.len() as u32);
                    self.call(
                        rt,
                        c,
                        N::SetVehicleColours,
                        [int(car), int(cols[0]), int(cols[1])],
                    );
                }
                None => self.say(VEHICLE_FIRST.into(), now),
            },
            Action::Repair => match self.vehicle(rt, c, me) {
                Some(car) => {
                    self.call(rt, c, N::RepairVehicle, [int(car)]);
                    self.say("Vehicle repaired".into(), now);
                }
                None => self.say(VEHICLE_FIRST.into(), now),
            },
            Action::Time(hour) => {
                self.call(rt, c, N::SetTime, [int(hour), int(ON_THE_HOUR)]);
                self.say(format!("Time {hour:02}:00"), now);
            }
            Action::Weather(None) => {
                self.call(rt, c, N::ReleaseWeather, []);
                self.say("Weather: the game's own".into(), now);
            }
            Action::Weather(Some(kind)) => {
                // The native does not check its type: only a listed one goes.
                let Some(name) = menu::WEATHERS.get(kind as usize) else {
                    return;
                };
                self.call(rt, c, N::ForceWeather, [int(kind)]);
                self.say(format!("Weather: {name}"), now);
            }
            Action::GameCheat(i) => {
                let cheat = &self.config.game_cheats[i];
                self.call(rt, c, N::GameCheat, [int(cheat.number)]);
                let name = &cheat.name;
                // The game's own flag after the cheat ran: the truth.
                let text = match flag_on(rt, cheat) {
                    Some(on) => format!("{name} {}", on_or_off(on)),
                    None => name.clone(),
                };
                self.say(text, now);
            }
        }
    }

    /// Switches a toggle on or off in the game; also the refresh of one
    /// that is on.
    fn switch(&self, rt: &Runtime, c: &mut Context, me: Me, toggle: Toggle, on: bool) {
        let (int, float, flag) = (Arg::Int, Arg::Float, Arg::Int(on as u32));
        match toggle {
            Toggle::God => {
                self.call(rt, c, N::PlayerInvincible, [int(me.player), flag]);
            }
            // Nothing to switch: the tick fills the held weapon while on,
            // boosts a jump as it starts, and tells the bullet-hit wrapper.
            Toggle::InfiniteAmmo | Toggle::SuperJump | Toggle::ExplosiveBullets => {}
            Toggle::NeverWanted => {
                let cap = if on { NO_WANTED } else { menu::MAX_WANTED };
                self.call(rt, c, N::SetMaxWanted, [int(cap)]);
                if on {
                    self.call(rt, c, N::ClearWanted, [int(me.player)]);
                }
                self.call(rt, c, N::PoliceIgnorePlayer, [int(me.player), flag]);
            }
            Toggle::FastRun => {
                let speed = if on { FAST_RUN } else { NORMAL_RUN };
                self.call(rt, c, N::RunSpeed, [int(me.char), float(speed)]);
            }
            // shortcut: a vehicle left while the mode was on stays protected, track the handles if players mind.
            Toggle::VehicleGod => {
                let Some(car) = self.vehicle(rt, c, me) else {
                    return;
                };
                let (car, harm, proof) = (int(car), int(!on as u32), flag);
                self.call(rt, c, N::VehicleCanBeDamaged, [car, harm]);
                self.call(rt, c, N::VehicleShowsDamage, [car, harm]);
                // Bullets, fire, explosions, collisions and melee.
                let proofs = [car, proof, proof, proof, proof, proof];
                self.call(rt, c, N::VehicleProofs, proofs);
                self.call(rt, c, N::VehicleTyresCanBurst, [car, harm]);
            }
            Toggle::SlowMotion => {
                let scale = if on { SLOW_MOTION } else { NORMAL_TIME };
                self.call(rt, c, N::TimeScale, [float(scale)]);
            }
            Toggle::NoGravity => {
                self.call(rt, c, N::GravityOff, [flag]);
            }
        }
    }

    fn heal(&self, rt: &Runtime, c: &mut Context, me: Me) {
        self.call(
            rt,
            c,
            N::SetHealth,
            [Arg::Int(me.char), Arg::Int(FULL_HEALTH)],
        );
        self.call(
            rt,
            c,
            N::AddArmour,
            [Arg::Int(me.char), Arg::Int(FULL_ARMOUR)],
        );
    }

    /// Keeps the held weapon's clip and ammunition full, so it neither
    /// runs out nor reloads. A weapon without a clip (fists) is left alone.
    fn fill_weapon(&self, rt: &Runtime, c: &mut Context, me: Me) {
        let (int, slot) = (Arg::Int, Arg::Slot);
        let weapon = self
            .call(rt, c, N::CurrentWeapon, [int(me.char), slot(0)])
            .slot(0);
        let clip = self
            .call(rt, c, N::MaxClip, [int(me.char), int(weapon), slot(0)])
            .slot(0);
        if clip == 0 {
            return;
        }
        self.call(rt, c, N::SetClip, [int(me.char), int(weapon), int(clip)]);
        self.call(
            rt,
            c,
            N::SetAmmo,
            [int(me.char), int(weapon), int(FULL_AMMO)],
        );
    }

    /// The vehicle the player is in, if any.
    fn vehicle(&self, rt: &Runtime, c: &mut Context, me: Me) -> Option<u32> {
        if self.call(rt, c, N::InVehicle, [Arg::Int(me.char)]).result == 0 {
            return None;
        }
        let car = self
            .call(rt, c, N::VehicleOfChar, [Arg::Int(me.char), Arg::Slot(0)])
            .slot(0);
        (car != 0).then_some(car)
    }

    fn colours(&self, rt: &Runtime, c: &mut Context, car: u32) -> [u32; 2] {
        let r = self.call(
            rt,
            c,
            N::VehicleColours,
            [Arg::Int(car), Arg::Slot(0), Arg::Slot(0)],
        );
        [r.slot(0), r.slot(1)]
    }

    /// One frame of super jump for a player on foot: a jump that has just
    /// left the ground is sent up faster. Set once, in the air, as the game
    /// may keep its own speed for a character on the ground.
    fn boost_jump(&mut self, rt: &Runtime, c: &mut Context, me: Me) {
        let (int, float, slot) = (Arg::Int, Arg::Float, Arg::Slot);
        if self.vehicle(rt, c, me).is_some() {
            // As in the air, so that getting out is no jump starting.
            self.in_air = true;
            return;
        }
        let in_air = self.call(rt, c, N::CharInAir, [int(me.char)]).result != 0;
        let was_in_air = std::mem::replace(&mut self.in_air, in_air);
        let v = self.call(
            rt,
            c,
            N::CharVelocity,
            [int(me.char), slot(0), slot(0), slot(0)],
        );
        let v = [v.slot_f32(0), v.slot_f32(1), v.slot_f32(2)];
        if let Some([x, y, up]) = super_jump(was_in_air, in_air, v) {
            let to = [int(me.char), float(x), float(y), float(up)];
            self.call(rt, c, N::SetCharVelocity, to);
        }
    }

    /// Puts the player at the waypoint set on the game's map, on the
    /// ground, in one frame.
    fn teleport(&mut self, rt: &Runtime, c: &mut Context, me: Me, now: u32) {
        let (int, float) = (Arg::Int, Arg::Float);
        let Some(sprite) = self.config.waypoint_sprite else {
            return;
        };
        let marker = self.call(rt, c, N::FirstMarker, [int(sprite)]).result;
        if marker == 0 || self.call(rt, c, N::MarkerExists, [int(marker)]).result == 0 {
            return self.say("No waypoint is set".into(), now);
        }
        let [position, copy_out] =
            [N::MarkerPosition, N::CopyVectors].map(|n| self.natives[n as usize]);
        let at = (self.caller).call_vectors(rt, c, position, copy_out, [int(marker), Arg::Vector]);
        // A waypoint has no height of its own.
        let [x, y, _] = at.vector(0);
        let ground = [float(x), float(y), float(WAYPOINT_HEIGHT)];
        self.call(rt, c, N::RequestCollision, ground);
        // shortcut: ground far away is not loaded yet and the game then picks a fixed height, wait for the collision over some frames if players land in the air or under the map.
        let to = [int(me.char), float(x), float(y), float(FIND_GROUND)];
        self.call(rt, c, N::SetCharPosition, to);
        self.say("Teleported to the waypoint".into(), now);
    }

    /// Gives the player the model with hash `hash`, which must be loaded;
    /// [`DEFAULT_MODEL`] always is. They keep their place and their
    /// vehicle.
    fn set_model(&mut self, rt: &Runtime, c: &mut Context, me: Me, hash: u32, now: u32) {
        self.call(
            rt,
            c,
            N::SetPlayerModel,
            [Arg::Int(me.player), Arg::Int(hash)],
        );
        // The game builds a new character for it, with a new handle and
        // none of what the toggles set on the old one: those are due again.
        self.rebuilt = true;
        self.refresh_at = now;
    }

    /// The hash and the shown name of the model `what` is loaded for.
    fn model(&self, what: Load) -> (u32, String) {
        let (hashes, list, i) = match what {
            Load::Vehicle(i) => (&self.vehicle_models, &self.config.vehicles, i),
            Load::Player(i) => (&self.player_models, &self.config.models, i),
        };
        (hashes[i], list[i].name.clone())
    }

    /// Asks the game to load the model for `what`; [`Cheats::tick`] uses
    /// it once loaded.
    fn start_load(&mut self, rt: &Runtime, c: &mut Context, me: Me, what: Load, now: u32) {
        if self.loading.is_some() {
            return self.say("Still loading the last model".into(), now);
        }
        // A new vehicle is made where the player is: not inside another.
        if matches!(what, Load::Vehicle(_)) && self.vehicle(rt, c, me).is_some() {
            return self.say(LEAVE_FIRST.into(), now);
        }
        let (hash, name) = self.model(what);
        // A name from the file may be wrong for this game or this add-on
        // pack, and the load natives read through a model they do not find.
        if self.call(rt, c, N::ModelExists, [Arg::Int(hash)]).result == 0 {
            return self.say(format!("This game has no {name}"), now);
        }
        self.call(rt, c, N::RequestModel, [Arg::Int(hash)]);
        self.loading = Some(Loading {
            what,
            until: now.wrapping_add(LOAD_TIMEOUT_MS),
        });
        self.say(format!("Loading {name}"), now);
    }

    /// One frame of a load: still loading (asked again, as scripts do),
    /// given up, or the model used for what it was loaded for and handed
    /// back to the game.
    fn load(
        &mut self,
        rt: &Runtime,
        c: &mut Context,
        me: Me,
        l: Loading,
        now: u32,
    ) -> Option<Loading> {
        let int = Arg::Int;
        let (hash, name) = self.model(l.what);
        if self.call(rt, c, N::ModelLoaded, [int(hash)]).result == 0 {
            if reached(now, l.until) {
                self.call(rt, c, N::ModelUnneeded, [int(hash)]);
                self.say(format!("Could not load {name}"), now);
                return None;
            }
            self.call(rt, c, N::RequestModel, [int(hash)]);
            return Some(l);
        }
        match l.what {
            Load::Vehicle(_) => self.spawn(rt, c, me, hash, &name, now),
            Load::Player(_) => {
                self.set_model(rt, c, me, hash, now);
                self.say(format!("Model: {name}"), now);
            }
        }
        self.call(rt, c, N::ModelUnneeded, [int(hash)]);
        None
    }

    /// Makes the vehicle `name`, whose model `hash` is loaded, where the
    /// player stands, facing their way, with the player in it.
    fn spawn(&mut self, rt: &Runtime, c: &mut Context, me: Me, hash: u32, name: &str, now: u32) {
        let (int, float, slot) = (Arg::Int, Arg::Float, Arg::Slot);
        if self.vehicle(rt, c, me).is_some() {
            return self.say(LEAVE_FIRST.into(), now);
        }
        let at = self.call(
            rt,
            c,
            N::CharPosition,
            [int(me.char), slot(0), slot(0), slot(0)],
        );
        let heading = self
            .call(rt, c, N::CharHeading, [int(me.char), slot(0)])
            .slot_f32(0);
        let (x, y, z) = (at.slot_f32(0), at.slot_f32(1), at.slot_f32(2));
        let made = self.call(
            rt,
            c,
            N::CreateVehicle,
            [
                int(hash),
                float(x),
                float(y),
                float(z),
                slot(0),
                int(SCRIPT_OWNED),
            ],
        );
        let car = made.slot(0);
        if car == 0 {
            return self.say(format!("Could not spawn {name}"), now);
        }
        self.call(rt, c, N::SetVehicleHeading, [int(car), float(heading)]);
        self.call(rt, c, N::WarpIntoVehicle, [int(me.char), int(car)]);
        // The game may clean it up once the player leaves it.
        self.call(rt, c, N::VehicleUnneeded, [slot(car)]);
        self.say(format!("Spawned {name}"), now);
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
        let colour_names: Vec<&str> = self
            .config
            .colours
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        let game_cheats: Vec<(&str, Option<bool>)> = (self.config.game_cheats.iter())
            .map(|g| (g.name.as_str(), flag_on(rt, g)))
            .collect();
        let models: Vec<&str> = (self.config.models.iter())
            .map(|m| m.name.as_str())
            .collect();
        let rows = (self.menu).texts(
            &weapons,
            &vehicles,
            &colour_names,
            colours,
            &game_cheats,
            &models,
        );
        lines.extend(rows);
        if self.status.as_ref().is_some_and(|s| reached(now, s.1)) {
            self.status = None;
        }
        // Always a status line, so the tab names keep their line numbers.
        lines.push(self.status.as_ref().map_or(String::new(), |s| s.0.clone()));
        let tabs = self.menu.tabs();
        lines.extend(tabs.iter().map(|t| t.to_string()));
        let rows = self.menu.rows();
        let swatches: Vec<(usize, [u8; 3])> = (rows.iter().enumerate())
            .filter_map(|(i, row)| match (row, colours) {
                (&menu::Row::Colour(part), Some(c)) => {
                    Some((i, self.config.colours.get(c[part] as usize)?.rgb))
                }
                _ => None,
            })
            .collect();
        let status = self.status.is_some();
        let accent = self.config.accent.unwrap_or(layout::ACCENT);
        let shapes = layout::layout(
            tabs.len(),
            self.menu.tab(),
            rows.len(),
            self.menu.selected(),
            status,
            &swatches,
            accent,
        );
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
                    self.call(rt, c, N::DrawRect, args);
                }
                Shape::Text {
                    x,
                    y,
                    scale,
                    rgba,
                    line,
                    value,
                    shadow,
                } => {
                    // A row's text is its name, two spaces, its choice; the
                    // title, the status line and the tab names are drawn whole.
                    let whole = (lines[line].as_str(), "");
                    let (name, choice) = if (1..=rows.len()).contains(&line) {
                        lines[line].split_once("  ").unwrap_or(whole)
                    } else {
                        whole
                    };
                    let part = if value { choice } else { name };
                    if part.is_empty() {
                        continue;
                    }
                    let slot = line as u32 + if value { MAX_LINES } else { 0 };
                    let at = self.block + LINES_AT + LINE_BYTES * slot;
                    write_text(rt, at, part);
                    let [r, g, b, a] = rgba.map(u32::from);
                    let width = scale * TEXT_WIDTH;
                    self.call(rt, c, N::TextScale, [float(width), float(scale)]);
                    if !shadow {
                        // Each text starts with the game's dark shadow on.
                        self.call(rt, c, N::TextShadow, NO_SHADOW.map(int));
                    }
                    self.call(rt, c, N::TextColour, [int(r), int(g), int(b), int(a)]);
                    let key = Arg::Ptr(self.block + TEXT_AT);
                    self.call(
                        rt,
                        c,
                        N::TextLiteral,
                        [float(x), float(y), key, Arg::Ptr(at)],
                    );
                }
            }
        }
    }
}

/// Whether a game cheat that stays on is on now, by its flag byte in the
/// game's memory; None for a cheat without one.
fn flag_on(rt: &Runtime, cheat: &GameCheat) -> Option<bool> {
    cheat.flag.map(|at| rt.mem.read_u8(at) != 0)
}

fn on_or_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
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
    const FRAME_MS: u32 = 16;
    /// The player's character after a model change.
    const NEW_CHAR: u32 = 0x78;
    /// The stand-in game's waypoint marker: its handle, its sprite number
    /// in [`CONFIG`] and where it is.
    const MARKER: u32 = 0x31;
    const SPRITE: u32 = 5;
    const WAYPOINT: [f32; 3] = [100.0, -200.0, 0.0];
    /// Where a call record keeps its count of vector results, the out
    /// pointer of the first and the first itself.
    const VECTOR_COUNT: u32 = 0x0c;
    const VECTOR_OUT: u32 = 0x10;
    const VECTOR_TEMP: u32 = 0x20;

    #[derive(Default)]
    struct World {
        time: u32,
        loaded: bool,
        in_car: bool,
        no_char: bool,
        /// The create-vehicle native fails: it leaves handle 0.
        no_car: bool,
        /// The held weapon and its clip size.
        weapon: (u32, u32),
        colours: [u32; 2],
        /// The add-on pack the game says it runs.
        pack: u32,
        /// The game has no model of the name asked for.
        no_model: bool,
        /// The handle of the map's waypoint marker; 0: none is set.
        marker: u32,
        /// The marker's handle is one the game no longer has.
        marker_gone: bool,
        in_air: bool,
        velocity: [f32; 3],
        /// The game has built the player a new character, [`NEW_CHAR`].
        rebuilt: bool,
        calls: Vec<(usize, Vec<u32>)>,
    }
    static WORLD: Mutex<Option<World>> = Mutex::new(None);

    /// The stand-ins' world; a failed test leaves it usable for the next.
    fn world_lock() -> std::sync::MutexGuard<'static, Option<World>> {
        WORLD.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A guest longjmp through a tick poisons the menu's lock; the next
    /// tick still gets it, and the one after finds it clean. A lock held
    /// elsewhere is skipped.
    #[test]
    fn a_longjmp_through_the_tick_leaves_the_menu_usable() {
        let m = Mutex::new(1);
        let unwound = std::panic::catch_unwind(|| {
            let _held = m.lock().unwrap();
            std::panic::resume_unwind(Box::new("a guest longjmp"));
        });
        assert!(unwound.is_err() && m.is_poisoned());
        assert_eq!(try_unpoisoned(&m).as_deref(), Some(&1));
        assert!(!m.is_poisoned());
        let _held = m.lock().unwrap();
        assert!(try_unpoisoned(&m).is_none());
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
            N::PlayerChar if w.no_char => out(1, 0),
            N::PlayerChar => out(1, if w.rebuilt { NEW_CHAR } else { CHAR }),
            N::SetPlayerModel => w.rebuilt = true,
            N::FirstMarker => rt.mem.write_u32(rt.mem.read_u32(rec), w.marker),
            N::MarkerExists => answer(!w.marker_gone),
            // A vector result, as the game's natives leave one: the out
            // pointer and the vector in the record's tail, and a count.
            N::MarkerPosition => {
                rt.mem.write_u32(rec + VECTOR_OUT, args[1]);
                for (i, v) in WAYPOINT.into_iter().enumerate() {
                    rt.mem
                        .write_u32(rec + VECTOR_TEMP + 4 * i as u32, v.to_bits());
                }
                rt.mem.write_u32(rec + VECTOR_COUNT, 1);
            }
            // The machine's step after a native: the vector goes out.
            N::CopyVectors if rt.mem.read_u32(rec + VECTOR_COUNT) == 1 => {
                let to = rt.mem.read_u32(rec + VECTOR_OUT);
                for i in (0..3).map(|i| 4 * i) {
                    let word = rt.mem.read_u32(rec + VECTOR_TEMP + i);
                    rt.mem.write_u32(to + i, word);
                }
                rt.mem.write_u32(rec + VECTOR_COUNT, 0);
            }
            N::CharInAir => answer(w.in_air),
            N::CharVelocity => (0..3).for_each(|i| out(1 + i, w.velocity[i].to_bits())),
            N::CurrentWeapon => out(1, w.weapon.0),
            N::MaxClip => out(2, w.weapon.1),
            N::ModelLoaded => answer(w.loaded),
            N::InVehicle => answer(w.in_car),
            N::CharPosition => (0..3).for_each(|i| out(1 + i, (10.0 * (i + 1) as f32).to_bits())),
            N::CharHeading => out(1, 90f32.to_bits()),
            N::CreateVehicle => out(4, if w.no_car { 0 } else { CAR }),
            N::VehicleOfChar => out(1, CAR),
            N::VehicleColours => (0..2).for_each(|i| out(1 + i, w.colours[i])),
            N::Pack => rt.mem.write_u32(rt.mem.read_u32(rec), w.pack),
            N::ModelExists => answer(!w.no_model),
            // As the game's own cheat that stays on does: it flips its flag.
            N::GameCheat if args[0] == FLAG_CHEAT => {
                rt.mem.write_u8(FLAG, (rt.mem.read_u8(FLAG) == 0) as u8)
            }
            _ => {}
        }
        w.calls.push((I, args));
    }

    macro_rules! fakes {
        ($($i:literal)*) => { [$(fake::<$i> as GuestFn),*] };
    }

    const CONFIG: &str = r#"
        text_key = "KEY"
        helmets = 3
        waypoint_sprite = 5
        colours = [
            { name = "c0", rgb = [200, 0, 0] }, { name = "c1", rgb = [1, 1, 1] },
            { name = "c2", rgb = [2, 2, 2] }, { name = "c3", rgb = [3, 3, 3] },
            { name = "c4", rgb = [0, 0, 204] }, { name = "c5", rgb = [5, 5, 5] },
            { name = "c6", rgb = [6, 6, 6] }, { name = "c7", rgb = [7, 7, 7] },
            { name = "c8", rgb = [8, 8, 8] }, { name = "c9", rgb = [9, 9, 9] },
        ]
        [[vehicles]]
        name = "Fast car"
        model = "fastcar"
        [[models]]
        name = "Other look"
        model = "otherlook"
        [[weapons]]
        name = "Level 1"
        give = [{ weapon = 7, ammo = 200 }, { weapon = 12, ammo = 500 }]
    "#;

    /// A menu wired to the stand-ins, and its runtime.
    fn rig() -> (Runtime, Cheats, std::sync::MutexGuard<'static, ()>) {
        rig_in(PathBuf::from("no such mod folder"))
    }

    /// [`rig`] with the mod folder `dir`, where the add-on packs' files are.
    fn rig_in(dir: PathBuf) -> (Runtime, Cheats, std::sync::MutexGuard<'static, ()>) {
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let lock = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        *world_lock() = Some(World::default());
        let mut rt = Runtime::new(xenon_rt::GuestMemory::new(1 << 16));
        let fns = fakes!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64 65);
        let mut natives = [0; ROLES.len()];
        for (i, f) in fns.into_iter().enumerate() {
            natives[i] = FAKE + 4 * i as u32;
            rt.register(natives[i], f);
        }
        let config = config::parse(CONFIG, &mut Vec::new());
        let cheats = Cheats::new(&rt, natives, BLOCK, config, dir);
        (rt, cheats, lock)
    }

    /// One game frame (16 ms) later with `buttons` held; returns the natives
    /// called, the tick's own questions (timer, character, pack) aside.
    fn frame(rt: &Runtime, s: &mut Cheats, buttons: u16) -> Vec<(N, Vec<u32>)> {
        {
            let mut g = world_lock();
            let w = g.as_mut().unwrap();
            w.time += FRAME_MS;
            w.calls.clear();
        }
        let mut c = Context::new();
        let now = s.new_frame(rt, &mut c).expect("a new frame");
        s.tick(rt, &mut c, now, Some(PLAYER), buttons);
        let mut g = world_lock();
        let calls = std::mem::take(&mut g.as_mut().unwrap().calls);
        calls
            .into_iter()
            .map(|(i, a)| (ROLES[i].0, a))
            .filter(|c| ![N::GameTimer, N::PlayerChar, N::Pack].contains(&c.0))
            .collect()
    }

    fn world(f: impl FnOnce(&mut World)) {
        f(world_lock().as_mut().unwrap());
    }

    /// Opens the menu if closed and moves to `row`, a frame per press: the
    /// next tab until one has it, then down to it.
    fn open_at(rt: &Runtime, s: &mut Cheats, row: menu::Row) {
        if !s.menu.is_open() {
            frame(rt, s, menu::OPEN_COMBO);
            frame(rt, s, 0);
        }
        while !s.menu.rows().contains(&row) {
            frame(rt, s, RIGHT_SHOULDER);
            frame(rt, s, 0);
        }
        while s.menu.rows()[s.menu.selected()] != row {
            frame(rt, s, 0x0002);
            frame(rt, s, 0);
        }
    }

    /// The zero-ended text at `p`.
    fn read_text(rt: &Runtime, p: u32) -> String {
        let mut b = [0u8; LINE_BYTES as usize];
        rt.mem.read_bytes(p, &mut b);
        String::from_utf8_lossy(&b[..b.iter().position(|&x| x == 0).unwrap()]).into_owned()
    }

    fn only(calls: &[(N, Vec<u32>)], n: N) -> Vec<&[u32]> {
        calls
            .iter()
            .filter(|c| c.0 == n)
            .map(|c| c.1.as_slice())
            .collect()
    }

    /// The texts `calls` drew, in order.
    fn drawn(rt: &Runtime, calls: &[(N, Vec<u32>)]) -> Vec<String> {
        (only(calls, N::TextLiteral).iter())
            .map(|t| read_text(rt, t[3]))
            .collect()
    }

    /// A mod folder of its own for one test, holding `files`.
    fn mod_dir(test: &str, files: &[(&str, &str)]) -> PathBuf {
        let name = format!("xenon-cheats-{test}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, text) in files {
            std::fs::write(dir.join(file), text).unwrap();
        }
        dir
    }

    /// A byte of the stand-in game's memory, clear of the menu's block.
    const FLAG: u32 = 0xf000;
    /// The number of the stand-in game's cheat that flips [`FLAG`].
    const FLAG_CHEAT: u32 = 30;
    /// An add-on pack's own file: a vehicle, a weapon set, a game cheat
    /// that stays on (its flag is [`FLAG`]) and one that only runs.
    const PACK_FILE: &str = r#"
        [[vehicles]]
        name = "Pack bike"
        model = "packbike"
        [[weapons]]
        name = "Pack set"
        give = [{ weapon = 21, ammo = 20 }]
        [[game_cheats]]
        name = "Stays on"
        number = 30
        flag = 0xf000
        [[game_cheats]]
        name = "Runs once"
        number = 7
    "#;

    /// The stand-in game now runs add-on pack `pack`; a frame passes, so the
    /// menu has asked.
    fn run_pack(rt: &Runtime, s: &mut Cheats, pack: u32) {
        world(|w| w.pack = pack);
        frame(rt, s, 0);
    }

    /// How many vehicles, weapon sets and game cheats the menu offers.
    fn offered(s: &Cheats) -> [usize; 3] {
        let c = &s.config;
        [c.vehicles.len(), c.weapons.len(), c.game_cheats.len()]
    }

    const A: u16 = 0x1000;
    const ME: Me = Me {
        player: PLAYER,
        char: CHAR,
    };
    const RIGHT_SHOULDER: u16 = 0x0200;
    const GOD: menu::Row = menu::Row::Toggle(Toggle::God);

    /// Opens the menu at `toggle`'s row and presses A: the natives called.
    fn press(rt: &Runtime, s: &mut Cheats, toggle: Toggle) -> Vec<(N, Vec<u32>)> {
        open_at(rt, s, menu::Row::Toggle(toggle));
        let calls = frame(rt, s, A);
        frame(rt, s, 0);
        calls
    }

    /// The calls of native `n` over the frames up to and including the next
    /// refresh.
    fn until_refresh(rt: &Runtime, s: &mut Cheats, n: N) -> Vec<Vec<u32>> {
        (0..(REFRESH_MS / FRAME_MS + 1))
            .flat_map(|_| frame(rt, s, 0))
            .filter(|c| c.0 == n)
            .map(|c| c.1)
            .collect()
    }

    #[test]
    fn runs_once_a_game_frame() {
        let (rt, mut s, _l) = rig();
        frame(&rt, &mut s, menu::OPEN_COMBO);
        // Another script's call in the same frame: the timer only.
        world(|w| w.calls.clear());
        assert_eq!(s.new_frame(&rt, &mut Context::new()), None);
        world(|w| assert_eq!(w.calls.len(), 1, "only the timer"));
        // Next frame: drawn again.
        assert!(!only(&frame(&rt, &mut s, 0), N::DrawRect).is_empty());
    }

    #[test]
    fn the_games_clock_going_back_starts_the_menus_timers_over() {
        let (rt, mut s, _l) = rig();
        world(|w| w.time = 100 * REFRESH_MS);
        press(&rt, &mut s, Toggle::God);
        open_at(&rt, &mut s, menu::Row::Spawn);
        frame(&rt, &mut s, A);
        assert!(s.status.is_some() && s.loading.is_some());
        // A save load puts the game's clock back to the save's. God mode is
        // set again within a second on the new clock, not once it has caught
        // up with the old one; the old game's message and spawn are gone.
        world(|w| w.time = 0);
        let set_again = until_refresh(&rt, &mut s, N::PlayerInvincible);
        assert_eq!(set_again, [[PLAYER, 1]]);
        assert!(s.status.is_none() && s.loading.is_none());
        // The clock wrapping round is not it going back: a message from
        // just before the wrap is still there just after it.
        world(|w| w.time = u32::MAX - FRAME_MS);
        frame(&rt, &mut s, 0);
        s.say("still here".into(), u32::MAX);
        world(|w| w.time = 0);
        frame(&rt, &mut s, 0);
        assert!(s.status.is_some());
    }

    #[test]
    fn nothing_happens_until_a_script_names_the_player() {
        let (rt, mut s, _l) = rig();
        s.tick(&rt, &mut Context::new(), 100, None, menu::OPEN_COMBO);
        assert!(!s.menu.is_open());
        // Nor while the game has no character for them.
        world(|w| w.no_char = true);
        s.tick(
            &rt,
            &mut Context::new(),
            200,
            Some(PLAYER),
            menu::OPEN_COMBO,
        );
        assert!(!s.menu.is_open());
        world(|w| assert!(w.calls.iter().all(|c| ROLES[c.0].0 == N::PlayerChar)));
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
        open_at(&rt, &mut s, GOD);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::PlayerInvincible), [&[PLAYER, 1][..]]);
        assert_eq!(only(&calls, N::SetHealth), [&[CHAR, FULL_HEALTH][..]]);
        let mut again = 0;
        for _ in 0..(REFRESH_MS / FRAME_MS + 1) {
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
    fn dialling_the_menus_number_opens_it() {
        let (rt, mut s, _l) = rig();
        rt.mem.write_bytes(0x200, b"1337\0");
        rt.mem.write_bytes(0x210, b"13370\0");
        rt.mem.write_bytes(0x220, b"133\0");
        assert!(is_menu_number(&rt, 0x200));
        assert!(!is_menu_number(&rt, 0x210) && !is_menu_number(&rt, 0x220));
        assert!(!is_menu_number(&rt, 0) && !is_menu_number(&rt, u32::MAX - 2));
        assert!(
            !is_menu_number(&rt, (1 << 16) - 2),
            "the end of guest memory"
        );
        DIALLED.store(true, Ordering::Relaxed);
        frame(&rt, &mut s, 0);
        assert!(s.menu.is_open());
        assert!(!DIALLED.load(Ordering::Relaxed), "taken once");
    }

    #[test]
    fn helmet_look_is_pinned_and_set_again() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::Helmet);
        frame(&rt, &mut s, 0x0008);
        frame(&rt, &mut s, 0);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::HelmetLook), [&[CHAR, 0][..]]);
        assert!(
            only(&calls, N::GiveHelmet).is_empty(),
            "on foot: no helmet put on"
        );
        // In a vehicle the worn helmet is swapped for the new look.
        world(|w| w.in_car = true);
        frame(&rt, &mut s, 0);
        let calls = frame(&rt, &mut s, A);
        let order: Vec<N> = calls.iter().map(|c| c.0).collect();
        let at = |n| order.iter().position(|&x| x == n).unwrap();
        assert!(at(N::HelmetLook) < at(N::RemoveHelmet) && at(N::RemoveHelmet) < at(N::GiveHelmet));
        assert_eq!(only(&calls, N::GiveHelmet), [&[PLAYER][..]]);
        world(|w| w.in_car = false);
        let mut again = 0;
        for _ in 0..(REFRESH_MS / FRAME_MS + 1) {
            again += only(&frame(&rt, &mut s, 0), N::HelmetLook).len();
        }
        assert_eq!(again, 1);
        // Back to random: told once, not pinned again.
        frame(&rt, &mut s, 0x0004);
        frame(&rt, &mut s, 0);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::HelmetLook), [&[CHAR, RANDOM_HELMET][..]]);
    }

    #[test]
    fn infinite_ammo_refills_the_held_weapon_every_frame() {
        let (rt, mut s, _l) = rig();
        world(|w| w.weapon = (12, 30));
        open_at(&rt, &mut s, menu::Row::Toggle(Toggle::InfiniteAmmo));
        assert!(
            only(&frame(&rt, &mut s, A), N::SetClip).is_empty(),
            "from the next frame"
        );
        for _ in 0..2 {
            let calls = frame(&rt, &mut s, 0);
            assert_eq!(only(&calls, N::SetClip), [&[CHAR, 12, 30][..]]);
            assert_eq!(only(&calls, N::SetAmmo), [&[CHAR, 12, FULL_AMMO][..]]);
        }
        // Fists have no clip: left alone.
        world(|w| w.weapon = (0, 0));
        let calls = frame(&rt, &mut s, 0);
        assert!(only(&calls, N::SetClip).is_empty() && only(&calls, N::SetAmmo).is_empty());
        // Off again.
        world(|w| w.weapon = (12, 30));
        frame(&rt, &mut s, A);
        assert!(only(&frame(&rt, &mut s, 0), N::SetClip).is_empty());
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
    fn spawn_asks_for_no_model_the_game_lacks() {
        let (rt, mut s, _l) = rig();
        world(|w| w.no_model = true);
        open_at(&rt, &mut s, menu::Row::Spawn);
        let calls = frame(&rt, &mut s, A);
        let hash = config::model_hash("fastcar");
        assert_eq!(only(&calls, N::ModelExists), [&[hash][..]]);
        // Neither load native is called: both read through a missing model.
        let loads = [N::RequestModel, N::ModelLoaded, N::CreateVehicle];
        assert!(calls.iter().all(|c| !loads.contains(&c.0)), "{calls:?}");
        assert!(s.loading.is_none());
        assert_eq!(s.status.as_ref().unwrap().0, "This game has no Fast car");
    }

    #[test]
    fn spawn_gives_up_on_a_model_that_never_loads() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::Spawn);
        frame(&rt, &mut s, A);
        let mut unneeded = 0;
        for _ in 0..(LOAD_TIMEOUT_MS / FRAME_MS + 2) {
            unneeded += only(&frame(&rt, &mut s, 0), N::ModelUnneeded).len();
        }
        assert_eq!(unneeded, 1);
        assert!(s.loading.is_none());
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
        // The row shows the colour's name from the config.
        world(|w| w.colours = [0, 4]);
        let calls = frame(&rt, &mut s, 0);
        let shown = drawn(&rt, &calls);
        let at = shown.iter().position(|t| t == "Colour 1").unwrap();
        assert_eq!(shown[at + 1], "< 0 c0 >");
        // And a swatch of each of the vehicle's two colours.
        let boxes = only(&calls, N::DrawRect);
        for rgb in [[200, 0, 0], [0, 0, 204]] {
            assert!(boxes.iter().any(|b| b[4..7] == rgb), "{rgb:?}");
        }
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
        // Title bar, panel, the current tab's cell and the selected row.
        assert_eq!(only(&calls, N::DrawRect).len(), 4);
        let texts = only(&calls, N::TextLiteral);
        // The title, each row's name, a choice where the row has one, and
        // the tab names.
        let tabs = s.menu.tabs();
        assert!(texts.len() > 1 + s.menu.rows().len() + tabs.len());
        assert!(texts.len() <= 1 + 2 * s.menu.rows().len() + tabs.len());
        let read = |p: u32| read_text(&rt, p);
        assert_eq!(read(texts[0][2]), "KEY");
        assert_eq!(read(texts[0][3]), TITLE);
        assert_eq!(read(texts[1][3]), "Add money");
        assert_eq!(read(texts[2][3]), "< $10,000 >");
        // Text is as wide for its height as the game's own.
        let scales = only(&calls, N::TextScale);
        assert!(scales
            .iter()
            .all(|s| f32::from_bits(s[0]) == f32::from_bits(s[1]) * TEXT_WIDTH));
        // The dark text on the two highlights (the current tab and the
        // selected row, name and choice) is drawn without the shadow.
        assert_eq!(only(&calls, N::TextShadow), [&NO_SHADOW[..]; 3]);
        // The choice starts in its own column, right of the name.
        assert!(f32::from_bits(texts[2][0]) > f32::from_bits(texts[1][0]));
        // The status line is drawn whole, double spaces and all.
        let now = world_lock().as_ref().unwrap().time;
        s.say("Spawned a  b".into(), now);
        let calls = frame(&rt, &mut s, 0);
        let shown = drawn(&rt, &calls);
        // Then the tab names, whole, last; without a status line too.
        let (status, names) = shown.split_at(shown.len() - tabs.len());
        assert_eq!(status.last().unwrap(), "Spawned a  b");
        assert_eq!(names, tabs);
        assert_eq!(texts[texts.len() - tabs.len()..].len(), tabs.len());
        let first_tab = texts[texts.len() - tabs.len()];
        assert_eq!(read(first_tab[3]), "Player");
        // Closed: nothing drawn.
        frame(&rt, &mut s, 0x2000);
        assert!(only(&frame(&rt, &mut s, 0), N::DrawRect).is_empty());
    }

    #[test]
    fn a_packs_rows_come_and_go_with_the_pack() {
        let dir = mod_dir("pack", &[("cheats-pack2.toml", PACK_FILE)]);
        let (rt, mut s, _l) = rig_in(dir.clone());
        run_pack(&rt, &mut s, 0);
        assert_eq!((s.pack, offered(&s)), (0, [1, 1, 0]), "the base game");
        // The game starts pack 2: its file's rows follow the main file's.
        run_pack(&rt, &mut s, 2);
        assert_eq!((s.pack, offered(&s)), (2, [2, 2, 2]));
        open_at(&rt, &mut s, menu::Row::Spawn);
        frame(&rt, &mut s, 0x0008);
        frame(&rt, &mut s, 0);
        let calls = frame(&rt, &mut s, A);
        let bike = config::model_hash("packbike");
        assert_eq!(only(&calls, N::RequestModel), [&[bike][..]]);
        assert!(s.loading.is_some(), "still loading");
        // The game changes pack with that spawn pending. On the very next
        // frame the old pack's model is asked for no more: the natives that
        // load one read through a model the game does not have.
        world(|w| w.pack = 1);
        let calls = frame(&rt, &mut s, 0);
        let loads = [N::RequestModel, N::ModelLoaded, N::ModelUnneeded];
        assert!(calls.iter().all(|c| !loads.contains(&c.0)), "{calls:?}");
        // Pack 1 has no file: the main file's rows alone, and the menu
        // starts over.
        assert_eq!((s.pack, offered(&s)), (1, [1, 1, 0]));
        assert!(s.loading.is_none() && !s.menu.is_open());
        // Back to pack 2, then to the base game: the file is read again,
        // and nothing of it stays behind.
        run_pack(&rt, &mut s, 2);
        assert_eq!(offered(&s), [2, 2, 2]);
        run_pack(&rt, &mut s, 0);
        assert_eq!((s.pack, offered(&s)), (0, [1, 1, 0]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_pack_change_shows_though_a_save_load_set_the_clock_back() {
        let dir = mod_dir("clock-back", &[("cheats-pack1.toml", PACK_FILE)]);
        let (rt, mut s, _l) = rig_in(dir.clone());
        world(|w| w.time = 10 * REFRESH_MS);
        frame(&rt, &mut s, 0);
        // Another pack's save, made earlier in its game: the game's clock
        // is now the save's, far before the menu's next refresh.
        world(|w| w.time = 0);
        run_pack(&rt, &mut s, 1);
        assert_eq!((s.pack, offered(&s)), (1, [2, 2, 2]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn game_cheat_rows_run_the_cheat_and_show_the_games_flag() {
        let dir = mod_dir("gamecheat", &[("cheats-pack2.toml", PACK_FILE)]);
        let (rt, mut s, _l) = rig_in(dir.clone());
        run_pack(&rt, &mut s, 2);
        // What the menu shows right of the row named "Stays on".
        let state = |s: &mut Cheats| {
            let texts = drawn(&rt, &frame(&rt, s, 0));
            texts[texts.iter().position(|t| t == "Stays on").unwrap() + 1].clone()
        };
        open_at(&rt, &mut s, menu::Row::GameCheat(0));
        assert_eq!(state(&mut s), "Off");
        // A runs the game's cheat by its number, and the game flips its
        // flag: the message and the row show the flag as it is afterwards.
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::GameCheat), [&[FLAG_CHEAT][..]]);
        assert_eq!(s.status.as_ref().unwrap().0, "Stays on on");
        assert_eq!(state(&mut s), "On");
        frame(&rt, &mut s, A);
        assert_eq!(s.status.as_ref().unwrap().0, "Stays on off");
        assert_eq!(state(&mut s), "Off");
        // The game clears or sets the flag itself at times (a death, a save
        // load, its phone): the row follows the game, not the menu's presses.
        rt.mem.write_u8(FLAG, 1);
        assert_eq!(state(&mut s), "On");
        // One without a flag only runs, and says its name.
        open_at(&rt, &mut s, menu::Row::GameCheat(1));
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::GameCheat), [&[7][..]]);
        assert_eq!(s.status.as_ref().unwrap().0, "Runs once");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_flag_outside_the_games_memory_is_dropped() {
        let cheat = |name: &str, flag: usize| {
            format!("[[game_cheats]]\nname = \"{name}\"\nnumber = 1\nflag = {flag}\n")
        };
        let (rt, s, lock) = rig();
        let last = rt.mem.len() - 1;
        drop((s, lock));
        let text = cheat("Last byte", last) + &cheat("Past the end", last + 1);
        let dir = mod_dir("farflag", &[("cheats-pack1.toml", text.as_str())]);
        let (rt, mut s, _l) = rig_in(dir.clone());
        run_pack(&rt, &mut s, 1);
        let flags: Vec<Option<u32>> = s.config.game_cheats.iter().map(|g| g.flag).collect();
        assert_eq!(flags, [Some(last as u32), None]);
        // Its row still runs the cheat, and shows no state.
        open_at(&rt, &mut s, menu::Row::GameCheat(1));
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::GameCheat), [&[1][..]]);
        assert_eq!(s.status.as_ref().unwrap().0, "Past the end");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn roles_follow_the_native_order() {
        for (i, (n, _)) in ROLES.iter().enumerate() {
            assert_eq!(*n as usize, i, "{n:?}");
        }
        assert_eq!(ROLES[REQUIRED].0, N::FirstMarker, "the first optional one");
        // The fullest menu: every optional row and every game cheat row.
        let game_cheats: String = (0..config::MAX_GAME_CHEATS)
            .map(|i| format!("[[game_cheats]]\nname = \"c{i}\"\nnumber = {i}\n"))
            .collect();
        let (rt, mut s, _l) = rig();
        s.main = config::parse(&(CONFIG.to_string() + &game_cheats), &mut Vec::new());
        s.use_pack(&rt, 0);
        let mut m = s.menu;
        m.open();
        let tabs = m.tabs().len();
        let mut most_rows = 0;
        for _ in 0..tabs {
            most_rows = most_rows.max(m.rows().len());
            m.update(RIGHT_SHOULDER, 0);
            m.update(0, 0);
        }
        assert!(
            MAX_LINES as usize >= 1 + most_rows + 1 + tabs,
            "title, the largest tab's rows, a status line and the tab names"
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
        // The shoulders switch tabs while it is open, and are the game's
        // again once closed and let go.
        const SHOULDERS: u16 = 0x0100 | RIGHT_SHOULDER;
        assert_eq!(hide(SHOULDERS | X, true, 0), (X, SHOULDERS));
        assert_eq!(hide(SHOULDERS, false, 0), (SHOULDERS, 0));
        assert_eq!(hide(RIGHT_SHOULDER, false, SHOULDERS), (0, RIGHT_SHOULDER));
        // Closed with B still held: B stays hidden until it is let go.
        const B: u16 = 0x2000;
        assert_eq!(hide(B, false, B), (0, B));
        assert_eq!(hide(0, false, B), (0, 0));
        assert_eq!(hide(B, false, 0), (B, 0));
    }

    #[test]
    fn a_menu_that_stopped_ticking_gives_the_pad_back() {
        assert!(!holds_pad(0, 5000), "closed");
        assert!(holds_pad(1000, 1000) && holds_pad(1000, 1000 + OPEN_STALE_MS - 1));
        assert!(!holds_pad(1000, 1000 + OPEN_STALE_MS), "paused or loading");
        assert!(holds_pad(u32::MAX, 10), "across the clock wrapping");
    }

    #[test]
    fn only_a_folder_that_is_on_and_offline_runs() {
        let dir = std::env::temp_dir().join(format!("xenon-cheats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(wanted(&dir, NetMode::Offline), Wanted::NoMod);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(wanted(&dir, NetMode::Offline), Wanted::On);
        std::fs::write(dir.join(MOD_OFF), b"").unwrap();
        assert!(matches!(wanted(&dir, NetMode::Offline), Wanted::Off(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dialled_numbers_are_read_before_the_game_overwrites_them() {
        // DIALLED is shared: hold off the rig tests, whose frames take it.
        let (_, _, _l) = rig();
        // The game's record: the result lands on argument slot 0.
        fn game_hash(rt: &Runtime, c: &mut Context) {
            let rec = c.r[3] as u32;
            rt.mem.write_u32(rt.mem.read_u32(rec), 0xabcd);
        }
        let _ = HASH_KEY.set(game_hash);
        let rt = Runtime::new(xenon_rt::GuestMemory::new(1 << 16));
        let m = &rt.mem;
        m.write_bytes(0x400, b"1337\0");
        m.write_u32(0x100, 0x300);
        m.write_u32(0x108, 0x300);
        m.write_u32(0x300, 0x400);
        let mut c = Context::new();
        c.r[3] = 0x100;
        DIALLED.store(false, Ordering::Relaxed);
        hash_key(&rt, &mut c);
        assert!(DIALLED.swap(false, Ordering::Relaxed));
        assert_eq!(
            m.read_u32(0x300),
            0xabcd,
            "the game's hash still comes back"
        );
    }

    #[test]
    fn clear_wanted_heal_and_repair_name_the_right_one() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::ClearWanted);
        assert_eq!(
            only(&frame(&rt, &mut s, A), N::ClearWanted),
            [&[PLAYER][..]]
        );
        frame(&rt, &mut s, 0);
        open_at(&rt, &mut s, menu::Row::Repair);
        assert!(
            only(&frame(&rt, &mut s, A), N::RepairVehicle).is_empty(),
            "on foot"
        );
        assert_eq!(s.status.as_ref().unwrap().0, "Get in a vehicle first");
        world(|w| w.in_car = true);
        frame(&rt, &mut s, 0);
        assert_eq!(only(&frame(&rt, &mut s, A), N::RepairVehicle), [&[CAR][..]]);
        frame(&rt, &mut s, 0);
        open_at(&rt, &mut s, menu::Row::Heal);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::SetHealth), [&[CHAR, FULL_HEALTH][..]]);
        assert_eq!(only(&calls, N::AddArmour), [&[CHAR, FULL_ARMOUR][..]]);
    }

    #[test]
    fn spawn_is_refused_in_a_vehicle_and_survives_a_failed_create() {
        let (rt, mut s, _l) = rig();
        world(|w| w.in_car = true);
        open_at(&rt, &mut s, menu::Row::Spawn);
        assert!(only(&frame(&rt, &mut s, A), N::RequestModel).is_empty());
        assert_eq!(s.status.as_ref().unwrap().0, LEAVE_FIRST);
        // On foot, but the game makes no vehicle: the model is let go, the
        // player is not warped, and a second press while loading is refused.
        world(|w| (w.in_car, w.no_car) = (false, true));
        frame(&rt, &mut s, 0);
        frame(&rt, &mut s, A);
        frame(&rt, &mut s, 0);
        assert!(only(&frame(&rt, &mut s, A), N::CreateVehicle).is_empty());
        assert_eq!(s.status.as_ref().unwrap().0, "Still loading the last model");
        world(|w| w.loaded = true);
        let calls = frame(&rt, &mut s, 0);
        assert_eq!(only(&calls, N::CreateVehicle).len(), 1);
        assert_eq!(only(&calls, N::ModelUnneeded).len(), 1);
        assert!(only(&calls, N::WarpIntoVehicle).is_empty());
        assert!(s.loading.is_none());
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

    #[test]
    fn never_wanted_caps_the_level_and_is_set_again() {
        let (rt, mut s, _l) = rig();
        let calls = press(&rt, &mut s, Toggle::NeverWanted);
        let on: [(N, &[u32]); 3] = [
            (N::SetMaxWanted, &[NO_WANTED]),
            (N::ClearWanted, &[PLAYER]),
            (N::PoliceIgnorePlayer, &[PLAYER, 1]),
        ];
        for (n, args) in on {
            assert_eq!(only(&calls, n), [args], "{n:?}");
        }
        // A mission may reset it: set again each second.
        assert_eq!(until_refresh(&rt, &mut s, N::SetMaxWanted), [[NO_WANTED]]);
        assert_eq!(
            until_refresh(&rt, &mut s, N::PoliceIgnorePlayer),
            [[PLAYER, 1]]
        );
        // A wanted level is refused meanwhile.
        open_at(&rt, &mut s, menu::Row::Wanted);
        let calls = frame(&rt, &mut s, A);
        for n in [N::SetMaxWanted, N::SetWanted, N::ApplyWanted] {
            assert!(only(&calls, n).is_empty(), "{n:?}");
        }
        assert_eq!(
            s.status.as_ref().unwrap().0,
            "Switch Never wanted off first"
        );
        frame(&rt, &mut s, 0);
        let calls = press(&rt, &mut s, Toggle::NeverWanted);
        assert_eq!(only(&calls, N::SetMaxWanted), [&[menu::MAX_WANTED][..]]);
        assert_eq!(only(&calls, N::PoliceIgnorePlayer), [&[PLAYER, 0][..]]);
        assert!(only(&calls, N::ClearWanted).is_empty());
        assert!(
            until_refresh(&rt, &mut s, N::SetMaxWanted).is_empty(),
            "off stays off"
        );
    }

    #[test]
    fn wanted_level_is_set_and_applied_at_once() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::Wanted);
        frame(&rt, &mut s, 0x0008);
        frame(&rt, &mut s, 0);
        let calls = frame(&rt, &mut s, A);
        let order: Vec<N> = calls.iter().map(|c| c.0).collect();
        let at = |n| order.iter().position(|&x| x == n).unwrap();
        assert!(at(N::SetMaxWanted) < at(N::SetWanted) && at(N::SetWanted) < at(N::ApplyWanted));
        assert_eq!(only(&calls, N::SetMaxWanted), [&[menu::MAX_WANTED][..]]);
        assert_eq!(only(&calls, N::SetWanted), [&[PLAYER, 2][..]]);
        assert_eq!(only(&calls, N::ApplyWanted), [&[PLAYER][..]]);
        assert_eq!(s.status.as_ref().unwrap().0, "Wanted level 2");
    }

    #[test]
    fn fast_run_and_slow_motion_are_set_again_and_put_back() {
        let (rt, mut s, _l) = rig();
        let fast = [CHAR, FAST_RUN.to_bits()];
        let calls = press(&rt, &mut s, Toggle::FastRun);
        assert_eq!(only(&calls, N::RunSpeed), [&fast[..]]);
        // The game rebuilding the character resets it: set again.
        assert_eq!(until_refresh(&rt, &mut s, N::RunSpeed), [fast]);
        let calls = press(&rt, &mut s, Toggle::FastRun);
        assert_eq!(
            only(&calls, N::RunSpeed),
            [&[CHAR, NORMAL_RUN.to_bits()][..]]
        );
        assert!(until_refresh(&rt, &mut s, N::RunSpeed).is_empty());

        let slow = [SLOW_MOTION.to_bits()];
        let calls = press(&rt, &mut s, Toggle::SlowMotion);
        assert_eq!(only(&calls, N::TimeScale), [&slow[..]]);
        assert_eq!(until_refresh(&rt, &mut s, N::TimeScale), [slow]);
        let calls = press(&rt, &mut s, Toggle::SlowMotion);
        assert_eq!(only(&calls, N::TimeScale), [&[NORMAL_TIME.to_bits()][..]]);
        assert!(until_refresh(&rt, &mut s, N::TimeScale).is_empty());
    }

    #[test]
    fn vehicle_god_mode_protects_the_vehicle_the_player_is_in() {
        let (rt, mut s, _l) = rig();
        const GUARDS: [N; 4] = [
            N::VehicleCanBeDamaged,
            N::VehicleShowsDamage,
            N::VehicleProofs,
            N::VehicleTyresCanBurst,
        ];
        let guards = |calls: &[(N, Vec<u32>)]| -> Vec<(N, Vec<u32>)> {
            (calls.iter().filter(|c| GUARDS.contains(&c.0)))
                .cloned()
                .collect()
        };
        let set = |harm: u32, proof: u32| {
            vec![
                (N::VehicleCanBeDamaged, vec![CAR, harm]),
                (N::VehicleShowsDamage, vec![CAR, harm]),
                (
                    N::VehicleProofs,
                    vec![CAR, proof, proof, proof, proof, proof],
                ),
                (N::VehicleTyresCanBurst, vec![CAR, harm]),
            ]
        };
        // On foot: nothing to protect yet, nor at a refresh.
        assert!(guards(&press(&rt, &mut s, Toggle::VehicleGod)).is_empty());
        let mut seen = Vec::new();
        for _ in 0..(REFRESH_MS / FRAME_MS + 1) {
            seen.extend(guards(&frame(&rt, &mut s, 0)));
        }
        assert!(seen.is_empty());
        // In a vehicle: the next refresh protects it.
        world(|w| w.in_car = true);
        for _ in 0..(REFRESH_MS / FRAME_MS + 1) {
            seen.extend(guards(&frame(&rt, &mut s, 0)));
        }
        assert_eq!(seen, set(0, 1));
        // Off: the reverse, at once; on again: at once too.
        assert_eq!(guards(&press(&rt, &mut s, Toggle::VehicleGod)), set(1, 0));
        assert_eq!(guards(&press(&rt, &mut s, Toggle::VehicleGod)), set(0, 1));
    }

    #[test]
    fn no_gravity_is_switched_once_each_way() {
        let (rt, mut s, _l) = rig();
        let calls = press(&rt, &mut s, Toggle::NoGravity);
        assert_eq!(only(&calls, N::GravityOff), [&[1][..]]);
        assert!(
            until_refresh(&rt, &mut s, N::GravityOff).is_empty(),
            "not set again"
        );
        let calls = press(&rt, &mut s, Toggle::NoGravity);
        assert_eq!(only(&calls, N::GravityOff), [&[0][..]]);
    }

    #[test]
    fn time_row_sets_the_hour_on_the_hour() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::Time);
        assert_eq!(only(&frame(&rt, &mut s, A), N::SetTime), [&[0, 0][..]]);
        frame(&rt, &mut s, 0);
        frame(&rt, &mut s, 0x0004); // left from midnight: the last hour
        frame(&rt, &mut s, 0);
        assert_eq!(only(&frame(&rt, &mut s, A), N::SetTime), [&[23, 0][..]]);
        assert_eq!(s.status.as_ref().unwrap().0, "Time 23:00");
    }

    #[test]
    fn weather_row_forces_a_known_type_or_hands_it_back() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, menu::Row::Weather);
        let types = menu::WEATHERS.len() as u32;
        let mut forced = Vec::new();
        let mut released = 0;
        // Every choice once, and round again past the wrap.
        for _ in 0..2 * (types + 1) {
            let calls = frame(&rt, &mut s, A);
            forced.extend(only(&calls, N::ForceWeather).iter().map(|a| a.to_vec()));
            released += only(&calls, N::ReleaseWeather).len();
            frame(&rt, &mut s, 0);
            frame(&rt, &mut s, 0x0008);
            frame(&rt, &mut s, 0);
        }
        let each: Vec<Vec<u32>> = (0..types).map(|t| vec![t]).collect();
        assert_eq!(forced, [each.clone(), each].concat());
        assert_eq!(released, 2, "the game's own: once a round");
        // A type the game does not have never reaches it.
        let mut c = Context::new();
        world(|w| w.calls.clear());
        s.act(&rt, &mut c, ME, Action::Weather(Some(types)), 0);
        world(|w| assert!(w.calls.is_empty()));
    }
    /// Whether any tab of the menu has `row`.
    fn has_row(s: &mut Cheats, row: Row) -> bool {
        (0..s.menu.tabs().len()).any(|_| {
            let has = s.menu.rows().contains(&row);
            s.menu.update(RIGHT_SHOULDER, 0);
            s.menu.update(0, 0);
            has
        })
    }

    #[test]
    fn a_game_or_a_file_without_the_newer_cheats_has_no_rows_for_them() {
        use Toggle::{ExplosiveBullets, SuperJump};
        let (rt, mut s, _l) = rig();
        s.menu.open();
        let toggles = [Row::Toggle(SuperJump), Row::Toggle(ExplosiveBullets)];
        for row in [Row::Teleport, Row::Model].into_iter().chain(toggles) {
            assert!(has_row(&mut s, row), "{row:?}");
        }
        // The player's file names no waypoint sprite and no models.
        let full = std::mem::replace(
            &mut s.main,
            config::parse("text_key = \"KEY\"", &mut Vec::new()),
        );
        s.use_pack(&rt, 0);
        s.menu.open();
        assert!(!has_row(&mut s, Row::Teleport) && !has_row(&mut s, Row::Model));
        assert!(toggles.into_iter().all(|row| has_row(&mut s, row)));
        // The hook file lacks one native of several a row needs.
        s.main = full;
        let all = s.natives;
        let needs = [
            (&TELEPORT[..], Row::Teleport),
            (&EXPLOSIVE_BULLETS[..], Row::Toggle(ExplosiveBullets)),
        ];
        for (n, row) in needs
            .into_iter()
            .flat_map(|(ns, r)| ns.iter().map(move |&n| (n, r)))
        {
            s.natives = all;
            s.natives[n as usize] = ABSENT;
            s.use_pack(&rt, 0);
            s.menu.open();
            assert!(!has_row(&mut s, row), "{n:?}");
            assert!(has_row(&mut s, Row::Model));
        }
        // It lacks them all: the menu as it was before them, and working.
        s.natives[REQUIRED..].fill(ABSENT);
        s.use_pack(&rt, 0);
        s.menu.open();
        for row in [Row::Teleport, Row::Model].into_iter().chain(toggles) {
            assert!(!has_row(&mut s, row), "{row:?}");
        }
        open_at(&rt, &mut s, Row::Money);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::AddMoney), [&[PLAYER, 10_000][..]]);
        assert!(!only(&frame(&rt, &mut s, 0), N::DrawRect).is_empty());
    }

    #[test]
    fn teleport_puts_the_player_on_the_ground_at_the_waypoint() {
        let (rt, mut s, _l) = rig();
        open_at(&rt, &mut s, Row::Teleport);
        let moves = [N::MarkerPosition, N::RequestCollision, N::SetCharPosition];
        // No waypoint on the map: nobody moves, and the menu says so.
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::FirstMarker), [&[SPRITE][..]]);
        assert!(calls.iter().all(|c| !moves.contains(&c.0)), "{calls:?}");
        assert_eq!(s.status.take().unwrap().0, "No waypoint is set");
        frame(&rt, &mut s, 0);
        // Nor with a marker the game no longer has.
        world(|w| (w.marker, w.marker_gone) = (MARKER, true));
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::MarkerExists), [&[MARKER][..]]);
        assert!(calls.iter().all(|c| !moves.contains(&c.0)), "{calls:?}");
        assert_eq!(s.status.take().unwrap().0, "No waypoint is set");
        frame(&rt, &mut s, 0);
        // A waypoint: collision is asked for there, and the player is put
        // there at the height that makes the game find the ground.
        world(|w| w.marker_gone = false);
        let calls = frame(&rt, &mut s, A);
        let [x, y, _] = WAYPOINT.map(f32::to_bits);
        assert_eq!(only(&calls, N::MarkerPosition)[0][0], MARKER);
        assert_eq!(
            only(&calls, N::RequestCollision),
            [&[x, y, WAYPOINT_HEIGHT.to_bits()][..]]
        );
        assert_eq!(
            only(&calls, N::SetCharPosition),
            [&[CHAR, x, y, FIND_GROUND.to_bits()][..]]
        );
        let order: Vec<N> = calls.iter().map(|c| c.0).collect();
        let at = |n| order.iter().position(|&x| x == n).unwrap();
        assert_eq!(at(N::CopyVectors), at(N::MarkerPosition) + 1);
        assert!(at(N::RequestCollision) < at(N::SetCharPosition));
        assert_eq!(s.status.as_ref().unwrap().0, "Teleported to the waypoint");
    }

    #[test]
    fn a_jump_is_leaving_the_ground_going_up() {
        let v = [1.0, 2.0, 3.0];
        assert_eq!(super_jump(false, true, v), Some([1.0, 2.0, SUPER_JUMP_UP]));
        assert_eq!(super_jump(true, true, v), None, "already in the air");
        assert_eq!(super_jump(false, false, v), None, "on the ground");
        let ledge = [1.0, 2.0, JUMP_MIN_UP];
        assert_eq!(super_jump(false, true, ledge), None, "not fast enough up");
        assert_eq!(super_jump(false, true, [0.0, 0.0, -5.0]), None, "falling");
    }

    #[test]
    fn super_jump_boosts_a_jump_once_as_it_starts() {
        let (rt, mut s, _l) = rig();
        let set = |calls: &[(N, Vec<u32>)]| -> Vec<Vec<u32>> {
            (only(calls, N::SetCharVelocity).iter())
                .map(|a| a.to_vec())
                .collect()
        };
        press(&rt, &mut s, Toggle::SuperJump);
        assert!(set(&frame(&rt, &mut s, 0)).is_empty(), "on the ground");
        world(|w| (w.in_air, w.velocity) = (true, [1.0, 2.0, 3.0]));
        let calls = frame(&rt, &mut s, 0);
        assert_eq!(only(&calls, N::CharInAir), [&[CHAR][..]]);
        let boosted = [1.0, 2.0, SUPER_JUMP_UP].map(f32::to_bits);
        assert_eq!(set(&calls), [[&[CHAR][..], &boosted[..]].concat()]);
        assert!(set(&frame(&rt, &mut s, 0)).is_empty(), "once a jump");
        // Landed, then off a ledge: no jump.
        world(|w| w.in_air = false);
        frame(&rt, &mut s, 0);
        world(|w| (w.in_air, w.velocity) = (true, [1.0, 0.0, -0.5]));
        assert!(set(&frame(&rt, &mut s, 0)).is_empty());
        // In a vehicle that leaves the ground the player is not asked
        // about, and getting out of it in the air is no jump either.
        world(|w| w.in_air = false);
        frame(&rt, &mut s, 0);
        world(|w| (w.in_car, w.in_air, w.velocity) = (true, true, [0.0, 0.0, 3.0]));
        let calls = frame(&rt, &mut s, 0);
        assert!(only(&calls, N::CharInAir).is_empty() && set(&calls).is_empty());
        world(|w| w.in_car = false);
        assert!(set(&frame(&rt, &mut s, 0)).is_empty());
        // Off: a jump is the game's own again.
        world(|w| w.in_air = false);
        press(&rt, &mut s, Toggle::SuperJump);
        world(|w| w.in_air = true);
        let calls = frame(&rt, &mut s, 0);
        assert!(only(&calls, N::CharInAir).is_empty() && set(&calls).is_empty());
    }

    #[test]
    fn model_row_gives_the_default_at_once_and_another_once_loaded() {
        let (rt, mut s, _l) = rig();
        let hash = config::model_hash("otherlook");
        let loaders = [
            N::ModelExists,
            N::RequestModel,
            N::ModelLoaded,
            N::ModelUnneeded,
        ];
        open_at(&rt, &mut s, Row::Model);
        // The game's own model is no model to load.
        let calls = frame(&rt, &mut s, A);
        assert_eq!(
            only(&calls, N::SetPlayerModel),
            [&[PLAYER, DEFAULT_MODEL][..]]
        );
        assert!(calls.iter().all(|c| !loaders.contains(&c.0)), "{calls:?}");
        assert_eq!(s.status.as_ref().unwrap().0, "Model: default");
        frame(&rt, &mut s, 0);
        frame(&rt, &mut s, 0x0008);
        frame(&rt, &mut s, 0);
        // One the game lacks is asked about, and for nothing more.
        world(|w| w.no_model = true);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::ModelExists), [&[hash][..]]);
        let after = [N::RequestModel, N::ModelLoaded, N::SetPlayerModel];
        assert!(calls.iter().all(|c| !after.contains(&c.0)), "{calls:?}");
        assert!(s.loading.is_none());
        assert_eq!(s.status.as_ref().unwrap().0, "This game has no Other look");
        frame(&rt, &mut s, 0);
        // One it has is asked for, and given only once it has loaded.
        world(|w| w.no_model = false);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::RequestModel), [&[hash][..]]);
        let calls = frame(&rt, &mut s, 0);
        assert_eq!(only(&calls, N::RequestModel).len(), 1, "asked again");
        assert!(only(&calls, N::SetPlayerModel).is_empty());
        world(|w| w.loaded = true);
        let calls = frame(&rt, &mut s, 0);
        assert_eq!(only(&calls, N::SetPlayerModel), [&[PLAYER, hash][..]]);
        assert_eq!(only(&calls, N::ModelUnneeded), [&[hash][..]]);
        let order: Vec<N> = calls.iter().map(|c| c.0).collect();
        let at = |n| order.iter().position(|&x| x == n).unwrap();
        assert!(at(N::SetPlayerModel) < at(N::ModelUnneeded));
        assert!(s.loading.is_none());
        assert_eq!(s.status.as_ref().unwrap().0, "Model: Other look");
        let calls = frame(&rt, &mut s, 0);
        assert!(only(&calls, N::SetPlayerModel).is_empty(), "once");
    }

    #[test]
    fn the_default_model_drops_one_still_loading() {
        let (rt, mut s, _l) = rig();
        let hash = config::model_hash("otherlook");
        open_at(&rt, &mut s, Row::Model);
        frame(&rt, &mut s, 0x0008);
        frame(&rt, &mut s, 0);
        frame(&rt, &mut s, A);
        frame(&rt, &mut s, 0);
        assert!(s.loading.is_some());
        // Back to the default before the other has loaded.
        frame(&rt, &mut s, 0x0004);
        frame(&rt, &mut s, 0);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(
            only(&calls, N::SetPlayerModel),
            [&[PLAYER, DEFAULT_MODEL][..]]
        );
        assert_eq!(only(&calls, N::ModelUnneeded), [&[hash][..]]);
        assert!(s.loading.is_none());
        // The other arrives too late to replace the last choice.
        world(|w| w.loaded = true);
        let calls = frame(&rt, &mut s, 0);
        assert!(only(&calls, N::SetPlayerModel).is_empty(), "{calls:?}");
        assert_eq!(s.status.as_ref().unwrap().0, "Model: default");
    }

    #[test]
    fn a_model_change_leaves_no_stale_character_behind() {
        let (rt, mut s, _l) = rig();
        press(&rt, &mut s, Toggle::FastRun);
        open_at(&rt, &mut s, Row::Model);
        frame(&rt, &mut s, 0x0008);
        frame(&rt, &mut s, 0);
        frame(&rt, &mut s, A);
        frame(&rt, &mut s, 0);
        open_at(&rt, &mut s, Row::Heal);
        assert!(s.loading.is_some());
        // The model arrives in the frame the player asks for health: the
        // game has built a new character by then, and that one gets it.
        world(|w| w.loaded = true);
        let calls = frame(&rt, &mut s, A);
        assert_eq!(only(&calls, N::SetPlayerModel).len(), 1);
        assert_eq!(only(&calls, N::SetHealth), [&[NEW_CHAR, FULL_HEALTH][..]]);
        // The new character runs at the game's own speed: fast run is set
        // again on the next frame, not up to a second later.
        let calls = frame(&rt, &mut s, 0);
        assert_eq!(
            only(&calls, N::RunSpeed),
            [&[NEW_CHAR, FAST_RUN.to_bits()][..]]
        );
    }

    /// The stand-in game's shots: where its code goes on after each kind of
    /// call of its hit function at `HITS_FN`, its function that names the
    /// player's character at `PLAYER_CHARACTER_FN` (it reads `PLAYER_AT`), and a
    /// shot's hit list at `HIT_LIST`. The hit function counts its runs at
    /// `RAN`, and notes the weapon it was given (r3) at `RAN + 4`.
    const SHOT_RETURN: u32 = FAKE - 0x300;
    const SNIPER_RETURN: u32 = FAKE - 0x304;
    const BLOW_RETURN: u32 = FAKE - 0x308;
    const RETURNS: Option<[u32; 2]> = Some([SHOT_RETURN, SNIPER_RETURN]);
    const HITS_FN: u32 = FAKE - 0x100;
    const PLAYER_CHARACTER_FN: u32 = FAKE - 0x200;
    const PLAYER_AT: u32 = 0xf040;
    const RAN: u32 = 0xf050;
    const HIT_LIST: u32 = 0xc000;
    const PLAYER_CHARACTER: u32 = 0x4000_1230;
    const WEAPON: u32 = 0x4000_2000;
    /// A non-zero first word of a hit list entry: what was hit.
    const SOMETHING: u32 = 0x4000_0100;
    const GLASS: [f32; 3] = [1.0, 2.0, 3.0];
    const WALL: [f32; 3] = [-4.5, 5.0, 60.25];
    /// Points just within and just past [`SAFE_DISTANCE`] of the stand-in
    /// game's player, who stands at 10, 20, 30.
    const BESIDE: [f32; 3] = [10.0, 20.0 + SAFE_DISTANCE - 0.1, 30.0];
    const JUST_PAST: [f32; 3] = [10.0, 20.0, 30.0 - SAFE_DISTANCE - 0.1];
    const NO_BLASTS: Vec<[f32; 3]> = Vec::new();

    fn game_player_character(rt: &Runtime, c: &mut Context) {
        c.r[3] = rt.mem.read_u32(PLAYER_AT) as u64;
    }

    fn game_hits(rt: &Runtime, c: &mut Context) {
        rt.mem.write_u32(RAN, rt.mem.read_u32(RAN) + 1);
        rt.mem.write_u32(RAN + 4, c.r[3] as u32);
    }

    /// A runtime and menu whose game has the stand-ins above, the player's
    /// character set, and the hit function wrapped when `wrapped`.
    fn shooting_rig(wrapped: bool) -> (Runtime, Cheats, std::sync::MutexGuard<'static, ()>) {
        let (mut rt, s, l) = rig();
        rt.register(HITS_FN, game_hits);
        rt.register(PLAYER_CHARACTER_FN, game_player_character);
        rt.mem.write_u32(PLAYER_AT, PLAYER_CHARACTER);
        if wrapped {
            assert!(wrap_weapon_hits(
                &mut rt,
                HITS_FN,
                PLAYER_CHARACTER_FN,
                RETURNS
            ));
        }
        (rt, s, l)
    }

    /// A shot of `shooter`'s whose call of the hit function returns to
    /// `to`, with the hit list `hits` (None: an entry that hit nothing).
    fn shoot(rt: &Runtime, to: u32, shooter: u32, hits: &[Option<[f32; 3]>]) {
        for (i, hit) in hits.iter().enumerate() {
            let entry = HIT_LIST + i as u32 * HIT_BYTES;
            rt.mem
                .write_u32(entry, if hit.is_some() { SOMETHING } else { 0 });
            for (k, v) in hit.unwrap_or_default().into_iter().enumerate() {
                rt.mem
                    .write_u32(entry + HIT_POINT + 4 * k as u32, v.to_bits());
            }
        }
        let mut c = Context::new();
        c.lr = to as u64;
        (c.r[3], c.r[4]) = (WEAPON as u64, shooter as u64);
        (c.r[6], c.r[7]) = (HIT_LIST as u64, hits.len() as u64);
        rt.call(&mut c, HITS_FN);
    }

    /// The points of the next frame's explosions, each made as the game's
    /// own exploding rounds make theirs.
    fn blasts(rt: &Runtime, s: &mut Cheats) -> Vec<[f32; 3]> {
        let shape = [
            IMPACT_KIND,
            IMPACT_SIZE.to_bits(),
            IMPACT_HEARD,
            IMPACT_HIDDEN,
            IMPACT_SHAKE.to_bits(),
        ];
        let calls = frame(rt, s, 0);
        let each = only(&calls, N::AddExplosion).into_iter().map(|a| {
            assert_eq!(a[3..], shape);
            [0, 1, 2].map(|k| f32::from_bits(a[k]))
        });
        each.collect()
    }

    #[test]
    fn explosive_bullets_blow_up_where_the_players_shots_stop() {
        let (rt, mut s, _l) = shooting_rig(true);
        let ran = |rt: &Runtime| rt.mem.read_u32(RAN);
        frame(&rt, &mut s, 0);
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(WALL)]);
        assert_eq!((blasts(&rt, &mut s), ran(&rt)), (NO_BLASTS, 1), "off");
        press(&rt, &mut s, Toggle::ExplosiveBullets);
        // Through glass into a wall: one explosion, at the wall, the next
        // frame. The game's own function still runs.
        shoot(
            &rt,
            SHOT_RETURN,
            PLAYER_CHARACTER,
            &[Some(GLASS), Some(WALL), None],
        );
        assert_eq!((blasts(&rt, &mut s), ran(&rt)), (vec![WALL], 2));
        assert_eq!(rt.mem.read_u32(RAN + 4), WEAPON, "its own arguments");
        assert_eq!(blasts(&rt, &mut s), NO_BLASTS, "once");
        // A sniper rifle's travelling bullet too.
        shoot(&rt, SNIPER_RETURN, PLAYER_CHARACTER, &[Some(GLASS)]);
        assert_eq!(blasts(&rt, &mut s), vec![GLASS]);
        // None right beside the player, where it would knock them down.
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(BESIDE)]);
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(JUST_PAST)]);
        assert_eq!(blasts(&rt, &mut s), vec![JUST_PAST]);
        // Not someone else's shot, a blow or a vehicle's gun, a miss, a
        // list that hit nothing, nor a shot while the game has no player.
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER + 0x10, &[Some(WALL)]);
        shoot(&rt, BLOW_RETURN, PLAYER_CHARACTER, &[Some(WALL)]);
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[]);
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[None, None]);
        rt.mem.write_u32(PLAYER_AT, 0);
        shoot(&rt, SHOT_RETURN, 0, &[Some(WALL)]);
        rt.mem.write_u32(PLAYER_AT, PLAYER_CHARACTER);
        assert_eq!((blasts(&rt, &mut s), ran(&rt)), (NO_BLASTS, 10));
        // A save load sets the game's clock back: a shot from just before
        // it belongs to the game that was left.
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(WALL)]);
        world(|w| w.time = 0);
        assert_eq!(blasts(&rt, &mut s), NO_BLASTS);
        // A burst faster than the game keeps explosions: the rest go.
        for _ in 0..MAX_IMPACTS + 2 {
            shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(WALL)]);
        }
        assert_eq!(blasts(&rt, &mut s), vec![WALL; MAX_IMPACTS]);
        // A shot just before the menu starts over (another pack), which
        // switches the toggle off: no explosion, then or later.
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(WALL)]);
        world(|w| w.pack = 1);
        assert_eq!(blasts(&rt, &mut s), NO_BLASTS);
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(WALL)]);
        assert_eq!(blasts(&rt, &mut s), NO_BLASTS);
    }

    #[test]
    fn a_shot_stops_at_its_last_hit_within_the_lists_room() {
        let m = xenon_rt::GuestMemory::new(1 << 16);
        let entry = |i: u32| HIT_LIST + i * HIT_BYTES;
        // The last entry there is room for, and one past it.
        for i in [MAX_HITS - 1, MAX_HITS] {
            m.write_u32(entry(i), SOMETHING);
            m.write_u32(entry(i) + HIT_POINT, (i as f32).to_bits());
        }
        let x = |count: i32| impact(&m, HIT_LIST, count).map(|p| p[0]);
        let last = (MAX_HITS - 1) as f32;
        assert_eq!(x(MAX_HITS as i32 + 5), Some(last), "no further than room");
        assert_eq!(x(MAX_HITS as i32), Some(last));
        assert_eq!(x(MAX_HITS as i32 - 1), None);
        assert_eq!(x(0), None);
        assert_eq!(x(-1), None, "a count below 0 is a miss");
    }

    #[test]
    fn weapon_hits_is_wrapped_only_with_all_it_needs() {
        let (mut rt, mut s, _l) = shooting_rig(false);
        frame(&rt, &mut s, 0);
        press(&rt, &mut s, Toggle::ExplosiveBullets);
        // No wrapper for a game without the hook file's returns, or a
        // build without either function.
        assert!(!wrap_weapon_hits(
            &mut rt,
            HITS_FN,
            PLAYER_CHARACTER_FN,
            None
        ));
        assert!(!wrap_weapon_hits(
            &mut rt,
            ABSENT,
            PLAYER_CHARACTER_FN,
            RETURNS
        ));
        assert!(!wrap_weapon_hits(&mut rt, HITS_FN, ABSENT, RETURNS));
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(WALL)]);
        assert_eq!(blasts(&rt, &mut s), NO_BLASTS, "the game's function alone");
        assert!(wrap_weapon_hits(
            &mut rt,
            HITS_FN,
            PLAYER_CHARACTER_FN,
            RETURNS
        ));
        shoot(&rt, SHOT_RETURN, PLAYER_CHARACTER, &[Some(WALL)]);
        assert_eq!(blasts(&rt, &mut s), vec![WALL]);
    }
}
