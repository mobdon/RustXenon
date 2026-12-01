//! Run-time wrappers for game functions named by role in the game's
//! `hooks.toml` (baked in by `build.rs`), and the drawing changes it names.
//! One path for every feature that reads that file, so a fix to the lookup
//! lands once.
//!
//! A guest longjmp unwinds through every host frame between it and its
//! setjmp (`xenon_rt::jump`). So a hook that calls the game's code keeps
//! what must happen after the call in a drop guard, or lets it be skipped,
//! and holds no std `Mutex` across the call unless it handles the poison.

use std::sync::OnceLock;
use xenon_rt::{GuestFn, Runtime};

include!(concat!(env!("OUT_DIR"), "/games.rs"));

/// One function to wrap: where the game's original goes, and the hook that
/// replaces it (and calls the original through that slot).
pub(crate) type Wrap<'a> = (&'a OnceLock<GuestFn>, GuestFn);

/// The text of the hook file baked in for the executable `sha256`, if any.
fn hook_file(sha256: &str) -> Option<&'static str> {
    GAMES
        .iter()
        .find(|g| g.0.eq_ignore_ascii_case(sha256))
        .map(|g| g.1)
}

/// The pixel shader constants that turn the distance blur of the game
/// `sha256` off (its hook file's `[draw] no_distance_blur`); none without.
pub(crate) fn no_distance_blur(sha256: &str) -> Vec<xenon_draw::PsConstant> {
    hook_file(sha256).map_or_else(Vec::new, |t| no_blur_in(t, sha256))
}

/// [`no_distance_blur`] from the hook file `text` for `sha256`.
fn no_blur_in(text: &str, sha256: &str) -> Vec<xenon_draw::PsConstant> {
    let hooks = xenon_recomp::hooks::Hooks::parse(text, sha256).ok();
    (hooks.iter().flat_map(|h| &h.draw.no_distance_blur))
        .filter_map(|p| Some((p.hash()?, p.c, p.value)))
        .collect()
}

/// One of a hook file's tables of role names and guest addresses.
type Table = fn(&xenon_recomp::hooks::Hooks) -> &std::collections::BTreeMap<String, u32>;
/// The functions by role, and the other addresses by role: pieces of the
/// game's data, and places in its code such as where a call returns.
const HOOKS: Table = |h| &h.hooks;
const DATA: Table = |h| &h.data;

/// The address of each of `names` in `table` of the hook file `text` for
/// `sha256`; None for a name it lacks.
fn each_in<const N: usize>(
    text: &str,
    sha256: &str,
    table: Table,
    names: [&str; N],
) -> [Option<u32>; N] {
    let h = xenon_recomp::hooks::Hooks::parse(text, sha256).ok();
    names.map(|name| table(h.as_ref()?).get(name).copied())
}

/// `found` when every address is there.
fn all<const N: usize>(found: [Option<u32>; N]) -> Option<[u32; N]> {
    let whole = found.iter().all(Option::is_some);
    whole.then(|| found.map(Option::unwrap_or_default))
}

/// The address of each of the roles `names` in the hook file baked in for
/// the executable `sha256`; None for a role it lacks. For features that
/// work with some of their roles missing.
pub(crate) fn each_role<const N: usize>(sha256: &str, names: [&str; N]) -> [Option<u32>; N] {
    hook_file(sha256).map_or([None; N], |t| each_in(t, sha256, HOOKS, names))
}

/// The addresses of the roles `names` in the hook file baked in for the
/// executable `sha256`, when it names them all.
pub(crate) fn roles<const N: usize>(sha256: &str, names: [&str; N]) -> Option<[u32; N]> {
    all(each_role(sha256, names))
}

/// The addresses of the roles `names` in the hook file's `[data]` (pieces
/// of the game's data, or places in its code that are not function starts)
/// for the executable `sha256`, when it names them all.
pub(crate) fn data<const N: usize>(sha256: &str, names: [&str; N]) -> Option<[u32; N]> {
    hook_file(sha256).and_then(|t| all(each_in(t, sha256, DATA, names)))
}

/// Wraps the functions at the roles `names` with `wraps`, in the same
/// order, when this game's hook file names them all. `what` names the
/// feature in the log. Call before [`Runtime::share`], after the game's
/// functions are registered.
pub(crate) fn wrap_roles<const N: usize>(
    rt: &mut Runtime,
    sha256: &str,
    names: [&str; N],
    wraps: [Wrap; N],
    what: &str,
) {
    if let Some(addrs) = roles(sha256, names) {
        wrap(rt, addrs, wraps, what);
    }
}

/// Wraps the functions at `addrs` with `wraps`, or none of them when the
/// build lacks any: a hook with an empty original slot would panic.
pub(crate) fn wrap<const N: usize>(
    rt: &mut Runtime,
    addrs: [u32; N],
    wraps: [Wrap; N],
    what: &str,
) {
    let originals = addrs.map(|a| rt.function(a));
    if originals.iter().any(Option::is_none) {
        crate::log(&format!(
            "{what}: the hook file names functions this build lacks"
        ));
        return;
    }
    for ((addr, original), (slot, hook)) in addrs.into_iter().zip(originals).zip(wraps) {
        let _ = slot.set(original.unwrap());
        rt.set_override(addr, hook);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xenon_rt::{Context, GuestMemory};

    const SHA: &str = "00000000000000000000000000000000000000000000000000000000000000aa";
    const NAMES: [&str; 2] = ["first_role", "second_role"];

    #[test]
    fn reads_all_roles_or_none() {
        let both = format!(
            "sha256 = \"{SHA}\"\n[hooks]\nfirst_role = 0x82000100\n\
             second_role = 0x82000200\nframe_present = 0x82000300\n"
        );
        assert_eq!(
            all(each_in(&both, SHA, HOOKS, NAMES)),
            Some([0x8200_0100, 0x8200_0200])
        );
        let one = "[hooks]\nsecond_role = 0x82000200\n";
        // Each alone, for a feature that can do without some.
        assert_eq!(each_in(one, SHA, HOOKS, NAMES), [None, Some(0x8200_0200)]);
        // Data has its own table: a function's role is not found in it.
        let data = "[hooks]\nfirst_role = 0x82000100\n[data]\nsecond_role = 0x82f00000\n";
        assert_eq!(each_in(data, SHA, DATA, NAMES), [None, Some(0x82f0_0000)]);
        assert_eq!(all(each_in(one, SHA, HOOKS, NAMES)), None);
        let other_game = SHA.replace("aa", "bb");
        assert_eq!(all(each_in(&both, &other_game, HOOKS, NAMES)), None);
        assert_eq!(all(each_in("not toml [", SHA, HOOKS, NAMES)), None);
    }

    #[test]
    fn reads_the_distance_blur_constants_of_this_game_only() {
        let text = format!(
            "sha256 = \"{SHA}\"\n[[draw.no_distance_blur]]\nps = \"00000000000000ab\"\n\
             c = 211\nvalue = [0.0, 0.0, 0.0, 0.0]\n"
        );
        assert_eq!(no_blur_in(&text, SHA), [(0xAB, 211, [0.0; 4])]);
        assert_eq!(no_blur_in(&text, &SHA.replace("aa", "bb")), []);
        assert_eq!(no_blur_in("[hooks]\n", SHA), []);
        assert_eq!(
            no_distance_blur(&SHA.replace("aa", "cc")),
            [],
            "no hook file"
        );
    }

    /// A hook file that does not parse turns its game's hooks off with no
    /// word in the log, so each one in git is parsed here.
    #[test]
    fn every_hook_file_in_git_parses() {
        for (sha, text) in GAMES {
            xenon_recomp::hooks::Hooks::parse(text, sha).unwrap_or_else(|e| panic!("{sha}: {e}"));
        }
    }

    #[test]
    fn a_game_without_a_hook_file_wraps_nothing() {
        static SLOT: OnceLock<GuestFn> = OnceLock::new();
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(0x8200_0100, plain);
        wrap_roles(&mut rt, SHA, ["first_role"], [(&SLOT, hook)], "test");
        assert!(SLOT.get().is_none());
    }

    /// Stand-ins that say which ran: the game's function, and a hook.
    fn plain(_: &Runtime, c: &mut Context) {
        c.r[3] = 1;
    }
    fn hook(_: &Runtime, c: &mut Context) {
        c.r[3] = 2;
    }

    #[test]
    fn a_build_lacking_one_function_wraps_none() {
        static FIRST: OnceLock<GuestFn> = OnceLock::new();
        static SECOND: OnceLock<GuestFn> = OnceLock::new();
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(0x8200_0100, plain); // 0x82000200 is missing
        wrap(
            &mut rt,
            [0x8200_0100, 0x8200_0200],
            [(&FIRST, hook), (&SECOND, hook)],
            "test",
        );
        assert!(FIRST.get().is_none() && SECOND.get().is_none());
        let mut c = Context::new();
        rt.call(&mut c, 0x8200_0100);
        assert_eq!(c.r[3], 1, "the plain function still runs");
    }

    #[test]
    fn wraps_every_function_when_all_are_there() {
        static ONLY: OnceLock<GuestFn> = OnceLock::new();
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(0x8200_0100, plain);
        wrap(&mut rt, [0x8200_0100], [(&ONLY, hook)], "test");
        assert!(ONLY.get().is_some());
        let mut c = Context::new();
        rt.call(&mut c, 0x8200_0100);
        assert_eq!(c.r[3], 2, "the hook runs");
    }
}
