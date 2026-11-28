//! Sleeps instead of spinning while a title waits for the GPU to catch up
//! with the frames it already queued.
//!
//! Some titles poll a frame-count query in a tight loop until fewer frames
//! are in flight, with no kernel call in the loop, so the host thread burns
//! a core for most of every frame. Two functions, named by role in the
//! game's `hooks.toml` (baked in by `build.rs`), are wrapped at run time, so
//! the generated code needs no rebuild:
//!
//! - `frames_in_flight_wait`: the waiting loop. Wrapped only to mark where a
//!   wait starts.
//! - `frame_counts` (device, out buffer): the query the loop polls. Writes
//!   three words to the out buffer.
//!
//! The first query of a wait runs as before. A repeat whose answer is the
//! same as the one before it sleeps in [`wait_any`] until the answer
//! changes, so the guest sees the same answers, only fewer repeats. The
//! counters change in the title's graphics interrupt callback, which the
//! host runs after [`signal_any`](xenon_rt::sync::signal_any); a change
//! made without a signal is still seen within `wait_any`'s 1 ms nap. A game
//! without the roles keeps the spin.

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Duration;
use xenon_rt::sync::wait_any;
use xenon_rt::{Context, GuestFn, Runtime};

/// Longest sleep in one query. Running out only hands the unchanged answer
/// back to the guest, which asks again, so this bounds a sleep without
/// changing what the guest sees.
const PATIENCE: Duration = Duration::from_millis(100);

/// Words the query writes to its out buffer.
const ANSWER_WORDS: u32 = 3;

type Answer = [u32; ANSWER_WORDS as usize];

static WAIT: OnceLock<GuestFn> = OnceLock::new();
static QUERY: OnceLock<GuestFn> = OnceLock::new();

thread_local! {
    /// This thread's previous answer in the current wait; none at its start.
    static LAST: Cell<Option<Answer>> = const { Cell::new(None) };
}

/// The two roles' addresses (wait, query) in the hook file `text`, when it
/// has both.
fn roles(text: &str, sha256: &str) -> Option<(u32, u32)> {
    let h = xenon_recomp::hooks::Hooks::parse(text, sha256).ok()?;
    Some((
        *h.hooks.get("frames_in_flight_wait")?,
        *h.hooks.get("frame_counts")?,
    ))
}

/// Wraps the game's wait and query, when its hook file names them. Call
/// before [`Runtime::share`], after the game's functions are registered.
pub fn install(rt: &mut Runtime, sha256: &str) {
    let Some((wait, query)) = crate::hook_file(sha256).and_then(|t| roles(t, sha256)) else {
        return;
    };
    let (Some(w), Some(q)) = (rt.function(wait), rt.function(query)) else {
        crate::log("frame wait: the hook file names functions this build lacks");
        return;
    };
    let _ = WAIT.set(w);
    let _ = QUERY.set(q);
    rt.set_override(wait, frames_in_flight_wait);
    rt.set_override(query, frame_counts);
}

fn frames_in_flight_wait(rt: &Runtime, c: &mut Context) {
    LAST.with(|l| l.set(None));
    (WAIT.get().unwrap())(rt, c);
}

/// Runs the game's query and reads back what it wrote to the buffer at `out`.
fn ask(rt: &Runtime, c: &mut Context, out: u32) -> Answer {
    (QUERY.get().unwrap())(rt, c);
    std::array::from_fn(|i| rt.mem.read_u32(out + 4 * i as u32))
}

fn frame_counts(rt: &Runtime, c: &mut Context) {
    let out = c.r[4] as u32;
    let mut answer = ask(rt, c, out);
    if LAST.with(Cell::get) == Some(answer) {
        // Each check re-runs the query, so the last run leaves the buffer
        // and registers exactly as one plain call would.
        let seen = answer;
        answer = wait_any(Some(PATIENCE), || {
            Some(ask(rt, c, out)).filter(|a| *a != seen)
        })
        .unwrap_or(seen);
    }
    LAST.with(|l| l.set(Some(answer)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use xenon_rt::sync::signal_any;
    use xenon_rt::GuestMemory;

    const SHA: &str = "00000000000000000000000000000000000000000000000000000000000000aa";
    const WAIT_AT: u32 = 0x8200_0100;
    const QUERY_AT: u32 = 0x8200_0200;
    /// Stand-in device counters: frames submitted, frames retired.
    const SUBMITTED: u32 = 0x100;
    const RETIRED: u32 = 0x104;
    /// The query's out buffer.
    const OUT: u32 = 0x200;
    /// Frames the stand-in wait lets be in flight.
    const MAX_IN_FLIGHT: u32 = 2;

    thread_local! {
        /// Query calls the stand-in game made on this thread.
        static QUERIES: Cell<u32> = const { Cell::new(0) };
    }

    #[test]
    fn reads_both_roles_or_none() {
        let both = format!(
            "sha256 = \"{SHA}\"\n[hooks]\nframes_in_flight_wait = 0x82000100\n\
             frame_counts = 0x82000200\nframe_present = 0x82000300\n"
        );
        assert_eq!(roles(&both, SHA), Some((WAIT_AT, QUERY_AT)));
        let one = "[hooks]\nframes_in_flight_wait = 0x82000100\n";
        assert_eq!(roles(one, SHA), None);
        assert_eq!(roles(&both, &SHA.replace("aa", "bb")), None); // another game's file
        assert_eq!(roles("not toml [", SHA), None);
    }

    /// Stand-in for the game's query: (0, submitted, submitted - retired),
    /// clobbering a scratch register as the real one does.
    fn game_query(rt: &Runtime, c: &mut Context) {
        QUERIES.with(|q| q.set(q.get() + 1));
        let (s, r) = (rt.mem.read_u32(SUBMITTED), rt.mem.read_u32(RETIRED));
        let out = c.r[4] as u32;
        rt.mem.write_u32(out, 0);
        rt.mem.write_u32(out + 4, s);
        rt.mem.write_u32(out + 8, s.wrapping_sub(r));
        c.r[11] = s.wrapping_sub(r) as u64;
    }

    /// Stand-in for the game's wait: polls the query until fewer than
    /// [`MAX_IN_FLIGHT`] frames are in flight.
    fn game_wait(rt: &Runtime, c: &mut Context) {
        loop {
            c.r[4] = OUT as u64;
            rt.call(c, QUERY_AT);
            if rt.mem.read_u32(OUT + 8) < MAX_IN_FLIGHT {
                return;
            }
        }
    }

    /// A runtime with the stand-ins wrapped, `in_flight` frames queued.
    fn game(in_flight: u32) -> Runtime {
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(WAIT_AT, game_wait);
        rt.register(QUERY_AT, game_query);
        let _ = WAIT.set(game_wait);
        let _ = QUERY.set(game_query);
        rt.set_override(WAIT_AT, frames_in_flight_wait);
        rt.set_override(QUERY_AT, frame_counts);
        rt.mem.write_u32(SUBMITTED, 10);
        rt.mem.write_u32(RETIRED, 10 - in_flight);
        rt
    }

    fn query(rt: &Runtime, c: &mut Context) {
        c.r[4] = OUT as u64;
        rt.call(c, QUERY_AT);
    }

    #[test]
    fn first_query_and_changed_answers_return_at_once() {
        let rt = game(2);
        let mut c = Context::new();
        LAST.with(|l| l.set(None));
        let t = Instant::now();
        query(&rt, &mut c);
        assert_eq!(rt.mem.read_u32(OUT + 8), 2);
        rt.mem.write_u32(RETIRED, 9); // a frame retired between the calls
        query(&rt, &mut c);
        assert_eq!(rt.mem.read_u32(OUT + 8), 1);
        assert_eq!(c.r[11], 1, "registers as the plain query leaves them");
        assert!(t.elapsed() < PATIENCE / 2, "{:?}", t.elapsed());
    }

    #[test]
    fn a_repeat_sleeps_until_a_signalled_change() {
        let rt = game(2);
        let mut c = Context::new();
        LAST.with(|l| l.set(None));
        query(&rt, &mut c);
        let delay = Duration::from_millis(30);
        let t = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(delay);
                rt.mem.write_u32(RETIRED, 9);
                signal_any();
            });
            query(&rt, &mut c);
        });
        assert!(t.elapsed() >= delay, "{:?}", t.elapsed());
        assert!(t.elapsed() < PATIENCE, "{:?}", t.elapsed());
        assert_eq!(rt.mem.read_u32(OUT + 8), 1);
    }

    #[test]
    fn an_unsignalled_change_is_still_seen() {
        let rt = game(2);
        let mut c = Context::new();
        LAST.with(|l| l.set(None));
        query(&rt, &mut c);
        let t = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(10));
                rt.mem.write_u32(RETIRED, 9); // no signal_any
            });
            query(&rt, &mut c);
        });
        assert!(t.elapsed() < PATIENCE, "{:?}", t.elapsed());
        assert_eq!(rt.mem.read_u32(OUT + 8), 1);
    }

    #[test]
    fn a_repeat_with_no_change_returns_after_patience() {
        let rt = game(2);
        let mut c = Context::new();
        LAST.with(|l| l.set(None));
        query(&rt, &mut c);
        let t = Instant::now();
        query(&rt, &mut c);
        assert!(t.elapsed() >= PATIENCE, "{:?}", t.elapsed());
        assert_eq!(rt.mem.read_u32(OUT + 8), 2, "the unchanged answer");
        assert_eq!(c.r[11], 2);
    }

    #[test]
    fn the_wait_ends_when_frames_retire_without_spinning() {
        let rt = game(3);
        let mut c = Context::new();
        let before = QUERIES.with(Cell::get);
        std::thread::scope(|s| {
            s.spawn(|| {
                for retired in [8, 9] {
                    std::thread::sleep(Duration::from_millis(10));
                    rt.mem.write_u32(RETIRED, retired);
                    signal_any();
                }
            });
            rt.call(&mut c, WAIT_AT);
        });
        assert_eq!(rt.mem.read_u32(OUT + 8), 1);
        // A spin makes thousands of queries in 20 ms; a sleep, one per nap.
        let calls = QUERIES.with(Cell::get) - before;
        assert!(calls < 200, "{calls} queries");
    }

    #[test]
    fn a_new_wait_never_sleeps_on_the_first_query() {
        let rt = game(1);
        let mut c = Context::new();
        rt.call(&mut c, WAIT_AT); // ends with one in flight
        let t = Instant::now();
        rt.call(&mut c, WAIT_AT); // same answer, but a new wait
        assert!(t.elapsed() < PATIENCE / 2, "{:?}", t.elapsed());
    }

    #[test]
    fn a_game_without_the_roles_installs_nothing() {
        let mut rt = Runtime::new(GuestMemory::new(1 << 16));
        rt.register(QUERY_AT, game_query);
        install(&mut rt, SHA); // no hook file for this hash
        let mut c = Context::new();
        rt.mem.write_u32(SUBMITTED, 4);
        rt.mem.write_u32(RETIRED, 2);
        let t = Instant::now();
        query(&rt, &mut c);
        query(&rt, &mut c);
        assert!(t.elapsed() < PATIENCE / 2, "{:?}", t.elapsed());
    }
}
