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

/// How often the watch thread asks the GPU which submissions it finished.
pub(crate) const EVERY: Duration = Duration::from_millis(50);

/// A finish seen this long after the look before it is late (the process
/// stalled): the submission may have finished any time since, so only a
/// lower bound of its time is known. A timed finish is thus exact to this,
/// well under [`SLOW`].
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
    /// For a finish seen late ([`LATE_LOOK`]): the last time it was known
    /// unfinished (the look before, or its own submission if later), so
    /// it took at least until then.
    seen_open: Option<Instant>,
    /// Reported as unfinished already.
    late: bool,
}

impl<I> Entry<I> {
    /// How long it took, and whether that is only a lower bound (its finish
    /// was seen late), once it finished.
    fn took(&self) -> Option<(Duration, bool)> {
        let done = self.done?;
        Some(match self.seen_open {
            Some(open) => (open.saturating_duration_since(self.at), true),
            None => (done.saturating_duration_since(self.at), false),
        })
    }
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
            seen_open: None,
            late: false,
        });
        self.next += 1;
    }

    /// The oldest submission not seen finished: its number and index.
    pub(crate) fn oldest_unfinished(&self) -> Option<(u64, I)> {
        let e = self.entries.iter().find(|e| e.done.is_none())?;
        Some((e.seq, e.index.clone()))
    }

    /// Marks submission `seq`, and every one before it, seen finished at
    /// `at`. `before` is a time the look before saw them unfinished (each
    /// one submitted later was unfinished at its own submission). Returns
    /// the report when one took the longest yet, from [`SLOW`] up. A finish
    /// seen late ([`LATE_LOOK`]) counts only its lower bound, up to the last
    /// time it was known unfinished: the stall's time is no measure of the
    /// GPU, and would hide later slow submissions below it.
    pub(crate) fn finished(&mut self, seq: u64, at: Instant, before: Instant) -> Option<String> {
        let mut slow = None;
        for e in self
            .entries
            .iter_mut()
            .filter(|e| e.seq <= seq && e.done.is_none())
        {
            let open = before.max(e.at);
            let late = at.saturating_duration_since(open) > LATE_LOOK;
            e.done = Some(at);
            e.seen_open = late.then_some(open);
            let Some((took, _)) = e.took() else { continue };
            if took > self.longest {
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
    let state = match e.took() {
        Some((took, false)) => format!("took {} ms", took.as_millis()),
        Some((took, true)) => format!("took at least {} ms (seen late)", took.as_millis()),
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
        r.finished(0, t0 + 3 * UNFINISHED, t0 + 3 * UNFINISHED);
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
            reports.extend(r.finished(seq as u64, t0 + took * MS, t0 + took * MS - EVERY));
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
    fn a_finish_seen_late_counts_only_up_to_the_look_before() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        r.submitted((), t0, 1, 1);
        // Seen unfinished at 100 ms, finished by 900 ms after a stall.
        assert_eq!(r.finished(0, t0 + 900 * MS, t0 + 100 * MS), None);
        assert_eq!(r.counts(), (1, 0), "finished all the same");
        assert_eq!(
            r.dump(t0 + 900 * MS),
            ["GPU submission 0 (1 batches, 1 command buffers) took at least 100 ms (seen late)"]
        );
        // A real slow one after it is still the longest yet.
        r.submitted((), t0, 1, 1);
        assert_eq!(
            r.finished(1, t0 + 300 * MS, t0 + 260 * MS).as_deref(),
            Some("GPU submission 1 (1 batches, 1 command buffers) took 300 ms, the longest yet")
        );
        // A stall that hides a slow one still reports its lower bound.
        r.submitted((), t0, 1, 1);
        assert_eq!(
            r.finished(2, t0 + 2000 * MS, t0 + 400 * MS).as_deref(),
            Some(
                "GPU submission 2 (1 batches, 1 command buffers) took at least 400 ms (seen late), the longest yet"
            )
        );
    }

    #[test]
    fn one_submitted_after_the_look_before_is_timed_from_its_submission() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        // The look before was at t0; this one comes 105 ms later and finds
        // a submission made 10 ms before it finished.
        r.submitted((), t0 + 95 * MS, 1, 1);
        r.finished(0, t0 + 105 * MS, t0);
        assert!(r.dump(t0)[0].ends_with("took 10 ms"), "{:?}", r.dump(t0));
    }

    #[test]
    fn a_finish_just_inside_the_late_bound_is_timed() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        r.submitted((), t0, 1, 1);
        r.finished(0, t0 + LATE_LOOK + 10 * MS, t0 + 10 * MS);
        assert!(r.dump(t0)[0].ends_with("took 110 ms"), "{:?}", r.dump(t0));
    }

    #[test]
    fn finishing_one_finishes_those_before_it() {
        let t0 = Instant::now();
        let mut r = Ring::default();
        for i in 0..3 {
            r.submitted(i, t0, 1, 1);
        }
        r.finished(1, t0 + 10 * MS, t0);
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
                r.finished(i as u64, t0, t0);
            }
        }
        r.submitted((), t0, 1, 1);
        let dump = r.dump(t0);
        assert!(dump[0].starts_with("GPU submission 1 "), "{}", dump[0]);
        assert_eq!(r.counts(), (KEPT as u64 + 1, KEPT - 3));
    }
}
