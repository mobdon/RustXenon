//! Whether the player is in a vehicle, read from the game's own script
//! natives, so the keyboard's vehicle keys (W gas, S brake) follow the game.
//!
//! A title's script machine calls each native through a table of function
//! pointers with one argument, a call record: the result pointer at +0 and
//! the argument array at +8. Two natives, named by role in the game's
//! `hooks.toml` (baked in by `build.rs`), are wrapped at run time, so the
//! generated code needs no rebuild:
//!
//! - `script_player_char` (player index, out character handle): remembers
//!   the player and their character handle (also for the cheat menu).
//! - `script_in_vehicle` (character handle, returns a flag): when the
//!   character is the player's, hands the result to the window.
//!
//! Scripts ask the second one about the player many times a second; the
//! window drops the answer when it goes stale. A game without the roles
//! keeps the keys on foot.

use crate::natives::{arg, result};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::OnceLock;
use xenon_rt::{Context, GuestFn, Runtime};

/// No player seen yet.
const NOBODY: u64 = u64::MAX;
/// The player (high word) and their character handle (low word), as the
/// last `script_player_char` gave them; one word, so the two always match.
static PLAYER: AtomicU64 = AtomicU64::new(NOBODY);
/// The last answer for the player, for the log: 0 none yet, 1 no, 2 yes.
static LAST: AtomicU8 = AtomicU8::new(0);
static PLAYER_CHAR: OnceLock<GuestFn> = OnceLock::new();
static IN_VEHICLE: OnceLock<GuestFn> = OnceLock::new();

/// Wraps the game's natives, when its hook file names them. Call before
/// [`Runtime::share`], after the game's functions are registered.
pub fn install(rt: &mut Runtime, sha256: &str) {
    crate::hook_roles::wrap_roles(
        rt,
        sha256,
        ["script_player_char", "script_in_vehicle"],
        [(&PLAYER_CHAR, player_char), (&IN_VEHICLE, in_vehicle)],
        "vehicle keys",
    );
}

/// The player and their character handle, once a script has asked for them.
pub fn player() -> Option<(u32, u32)> {
    let p = PLAYER.load(Ordering::Relaxed);
    (p != NOBODY).then_some(((p >> 32) as u32, p as u32))
}

fn player_char(rt: &Runtime, c: &mut Context) {
    let record = c.r[3] as u32;
    // Before the original: a native's result lands on argument slot 0.
    let (who, out) = (arg(rt, record, 0), arg(rt, record, 1));
    (PLAYER_CHAR.get().unwrap())(rt, c);
    let char = rt.mem.read_u32(out);
    PLAYER.store((who as u64) << 32 | char as u64, Ordering::Relaxed);
}

fn in_vehicle(rt: &Runtime, c: &mut Context) {
    let record = c.r[3] as u32;
    let who = arg(rt, record, 0);
    (IN_VEHICLE.get().unwrap())(rt, c);
    if player().map(|p| p.1) != Some(who) {
        return;
    }
    let on = result(rt, record) != 0;
    if LAST.swap(1 + on as u8, Ordering::Relaxed) != 1 + on as u8 {
        crate::log(&format!(
            "player {} a vehicle",
            if on { "in" } else { "not in" }
        ));
    }
    if let Some(w) = crate::kernel::input::WINDOW.get() {
        w.set_vehicle(on);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xenon_rt::GuestMemory;

    /// Stand-ins for the game's natives: the player is character 7 and
    /// sits in a vehicle; everyone else is on foot.
    fn game_player_char(rt: &Runtime, c: &mut Context) {
        let record = c.r[3] as u32;
        rt.mem.write_u32(arg(rt, record, 1), 7);
        // As the game may: a result word, over argument slot 0.
        rt.mem.write_u32(rt.mem.read_u32(record), 0xbad);
        c.r[3] = 0xdead;
    }
    fn game_in_vehicle(rt: &Runtime, c: &mut Context) {
        let r = c.r[3] as u32;
        let on = arg(rt, r, 0) == 7;
        rt.mem.write_u32(rt.mem.read_u32(r), on as u32);
        c.r[3] = 0xdead;
    }

    #[test]
    fn wraps_the_natives_and_watches_only_the_player() {
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(0x8200_0100, game_player_char);
        rt.register(0x8200_0200, game_in_vehicle);
        let _ = PLAYER_CHAR.set(game_player_char);
        let _ = IN_VEHICLE.set(game_in_vehicle);
        rt.set_override(0x8200_0100, player_char);
        rt.set_override(0x8200_0200, in_vehicle);
        // A call record at 0x100, as the game builds one: arguments at
        // 0x300, and the result on argument slot 0.
        let m = &rt.mem;
        m.write_u32(0x100, 0x300);
        m.write_u32(0x108, 0x300);
        m.write_u32(0x304, 0x400); // where the player's handle goes
        let mut c = Context::new();
        c.r[3] = 0x100;
        m.write_u32(0x300, 2); // player 2 asks
        rt.call(&mut c, 0x8200_0100);
        assert_eq!(player(), Some((2, 7)));
        // Someone else on foot: the game's answer passes through, unwatched.
        m.write_u32(0x300, 9);
        c.r[3] = 0x100;
        rt.call(&mut c, 0x8200_0200);
        assert_eq!((m.read_u32(0x300), c.r[3]), (0, 0xdead));
        assert_eq!(LAST.load(Ordering::Relaxed), 0);
        // The player, in a vehicle.
        m.write_u32(0x300, 7);
        c.r[3] = 0x100;
        rt.call(&mut c, 0x8200_0200);
        assert_eq!(m.read_u32(0x300), 1);
        assert_eq!(LAST.load(Ordering::Relaxed), 2);
    }
}
