//! The last GPU submissions and when the GPU was seen to have finished
//! each, so a log tells a GPU hang or a slow submission apart from a CPU
//! stall ([`crate::Drawer::watch_submits`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Submissions kept, for the dump when the device is lost.
pub(crate) const KEPT: usize = 32;

/// A submission the GPU has not finished after this long is reported, once.
pub(crate) const UNFINISHED: Duration = Duration::from_secs(1);

/// A finished submission this long or longer is reported when it is the
/// longest yet.
pub(crate) const SLOW: Duration = Duration::from_millis(250);

/// How often the watch thread asks the GPU which submissions it finished:
/// the error of a reported time, well under [`SLOW`].
pub(crate) const EVERY: Duration = Duration::from_millis(50);

/// A look at the GPU this long after the one before woke late (the process
/// stalled): a submission it finds finished may have finished any time
/// since, so its time says nothing about the GPU.
pub(crate) const LATE_LOOK: Duration = EVERY.saturating_mul(2);

struct Entry<I> {
    seq: u64,
    /// The queue's handle of the submission, to ask whether it finished.
    index: I,
    at: Instant,
    /// Batches merged into the submission, and its command buffers.
    jobs: usize,
    buffers: usize,
    done: Option<Instant>,
    /// Reported as unfinished already.
    late: bool,
}

/// The last [`KEPT`] submissions, in submission order.
pub(crate) struct Ring<I> {
    entries: VecDeque<Entry<I>>,
    next: u64,
    longest: Duration,
}

impl<I> Default for Ring<I> {
    fn default() -> Self {
        Ring {
            entries: VecDeque::new(),
            next: 0,
            longest: Duration::ZERO,
        }
    }
}

impl<I: Clone> Ring<I> {
    /// Notes submission `index` of `jobs` batches in `buffers` command
    /// buffers, made at `at`. A full ring drops its oldest finished entry,
    /// or else its second oldest: the oldest unfinished one is what a hang
    /// is stuck on (the GPU finishes submissions in order).
    pub(crate) fn submitted(&mut self, index: I, at: Instant, jobs: usize, buffers: usize) {
        if self.entries.len() == KEPT {
            let drop = self.entries.iter().position(|e| e.done.is_some());
            self.entries.remove(drop.unwrap_or(1));
        }
        self.entries.push_back(Entry {
            seq: self.next,
            index,
            at,
            jobs,
            buffers,
            done: None,
            late: false,
        });
        self.next += 1;
    }

    /// The oldest submission not seen finished: its number and index.
    pub(crate) fn oldest_unfinished(&self) -> Option<(u64, I)> {
        let e = self.entries.iter().find(|e| e.done.is_none())?;
        Some((e.seq, e.index.clone()))
    }

    /// Marks submission `seq`, and every one before it, finished at `at`.
    /// Returns the report when it was the longest yet, from [`SLOW`] up;
    /// never for a look that `woke_late` ([`LATE_LOOK`]), which is no
    /// measure of the GPU and would hide later slow ones below it.
    pub(crate) fn finished(&mut self, seq: u64, at: Instant, woke_late: bool) -> Option<String> {
        let mut slow = None;
        for e in self
            .entries
            .iter_mut()
            .filter(|e| e.seq <= seq && e.done.is_none())
        {
            e.done = Some(at);
            let took = at.saturating_duration_since(e.at);
            if !woke_late && took > self.longest {
                self.longest = took;
                slow = (took >= SLOW).then(|| format!("{}, the longest yet", describe(e, at)));
            }
        }
        slow
    }

    /// Each submission still unfinished after [`UNFINISHED`] at `now` that
    /// was not reported yet.
    pub(crate) fn late(&mut self, now: Instant) -> Vec<String> {
        let mut out = Vec::new();
        for e in &mut self.entries {
            if e.done.is_none() && !e.late && now.saturating_duration_since(e.at) >= UNFINISHED {
                e.late = true;
                out.push(describe(e, now));
            }
        }
        out
    }

    /// Every kept submission, oldest first, for a lost device.
    pub(crate) fn dump(&self, now: Instant) -> Vec<String> {
        self.entries.iter().map(|e| describe(e, now)).collect()
    }

    /// Submissions noted, and those of the kept ones not seen finished.
    pub(crate) fn counts(&self) -> (u64, usize) {
        let open = self.entries.iter().filter(|e| e.done.is_none()).count();
        (self.next, open)
    }
}

/// One line for a submission, as of `now`.
fn describe<I>(e: &Entry<I>, now: Instant) -> String {
    let state = match e.done {
        Some(d) => format!("took {} ms", d.saturating_duration_since(e.at).as_millis()),
        None => format!(
            "unfinished after {} ms",
            now.saturating_duration_since(e.at).as_millis()
        ),
    };
    format!(
        "GPU submission {} ({} batches, {} command buffers) {state}",
        e.seq, e.jobs, e.buffers
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn an_unfinished_submission_is_reported_once_after_a_second() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        r.submitted((), t0, 2, 3);
        assert!(r.late(t0 + 999 * MS).is_empty());
        assert_eq!(
            r.late(t0 + UNFINISHED),
            ["GPU submission 0 (2 batches, 3 command buffers) unfinished after 1000 ms"]
        );
        assert!(r.late(t0 + 2 * UNFINISHED).is_empty(), "once");
        assert_eq!(r.oldest_unfinished(), Some((0, ())));
        r.finished(0, t0 + 3 * UNFINISHED, false);
        assert_eq!(r.counts(), (1, 0));
        assert_eq!(r.oldest_unfinished(), None);
    }

    #[test]
    fn only_a_new_longest_from_slow_up_is_reported() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        let mut reports = Vec::new();
        for (seq, took) in [100, 300, 260, 400].into_iter().enumerate() {
            r.submitted((), t0, 1, 1);
            reports.extend(r.finished(seq as u64, t0 + took * MS, false));
        }
        // 100 ms is the longest yet but fast; 260 is not the longest.
        assert_eq!(
            reports,
            [
                "GPU submission 1 (1 batches, 1 command buffers) took 300 ms, the longest yet",
                "GPU submission 3 (1 batches, 1 command buffers) took 400 ms, the longest yet",
            ]
        );
    }

    #[test]
    fn a_late_look_is_neither_reported_nor_the_longest() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        r.submitted((), t0, 1, 1);
        assert_eq!(r.finished(0, t0 + 900 * MS, true), None, "a stall");
        assert_eq!(r.counts(), (1, 0), "finished all the same");
        r.submitted((), t0, 1, 1);
        assert_eq!(
            r.finished(1, t0 + 300 * MS, false).as_deref(),
            Some("GPU submission 1 (1 batches, 1 command buffers) took 300 ms, the longest yet")
        );
    }

    #[test]
    fn finishing_one_finishes_those_before_it() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        for i in 0..3 {
            r.submitted(i, t0, 1, 1);
        }
        r.finished(1, t0 + 10 * MS, false);
        assert_eq!(r.oldest_unfinished(), Some((2, 2)));
        assert_eq!(r.counts(), (3, 1));
    }

    #[test]
    fn a_full_ring_keeps_the_submission_a_hang_is_stuck_on() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        // The GPU never finishes the first one; the CPU keeps submitting.
        for i in 0..KEPT + 10 {
            r.submitted((), t0 + i as u32 * MS, 1, 1);
        }
        let dump = r.dump(t0 + UNFINISHED);
        assert_eq!(dump.len(), KEPT);
        assert!(dump[0].starts_with("GPU submission 0 "), "{}", dump[0]);
        assert!(dump[1].starts_with("GPU submission 11 "), "{}", dump[1]);
        assert_eq!(r.late(t0 + UNFINISHED)[0], dump[0]);
    }

    #[test]
    fn a_full_ring_drops_finished_submissions_first() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        for i in 0..KEPT {
            r.submitted((), t0, 1, 1);
            if i < 4 {
                r.finished(i as u64, t0, false);
            }
        }
        r.submitted((), t0, 1, 1);
        let dump = r.dump(t0);
        assert!(dump[0].starts_with("GPU submission 1 "), "{}", dump[0]);
        assert_eq!(r.counts(), (KEPT as u64 + 1, KEPT - 3));
    }
}
