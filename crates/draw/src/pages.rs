//! A bitmap of guest pages: one bit per [`PAGE`] bytes over a fixed size,
//! set, cleared and counted over byte ranges a word at a time; and a pair
//! of them for the pages a GPU copy of guest memory would hold.

/// Bytes of a guest page: the write watch's granularity.
pub const PAGE: u64 = 4096;

/// Pages one word of a [`PageBits`] holds.
const WORD_PAGES: u64 = u64::BITS as u64;

/// One bit per guest page of `[0, size)`. Each operation takes a byte
/// range `[lo, hi)` and acts on the pages it meets, clamped to the size;
/// an empty or inverted range meets none.
pub(crate) struct PageBits {
    words: Vec<u64>,
    /// Pages covered: the size in pages, rounded up.
    size_pages: u64,
}

impl PageBits {
    /// All clear, over the pages of `size` bytes.
    pub(crate) fn new(size: u64) -> Self {
        let size_pages = size.div_ceil(PAGE);
        Self {
            words: vec![0; size_pages.div_ceil(WORD_PAGES) as usize],
            size_pages,
        }
    }

    /// Sets the bits of the pages `[lo, hi)` meets; returns how many were
    /// clear.
    pub(crate) fn set(&mut self, lo: u64, hi: u64) -> u64 {
        let (first, end) = self.page_range(lo, hi);
        (word_masks(first, end))
            .map(|(i, m)| {
                let w = &mut self.words[i];
                let was = *w;
                *w |= m;
                u64::from((m & !was).count_ones())
            })
            .sum()
    }

    /// Clears the bits of the pages `[lo, hi)` meets; returns how many
    /// were set.
    pub(crate) fn clear(&mut self, lo: u64, hi: u64) -> u64 {
        let (first, end) = self.page_range(lo, hi);
        (word_masks(first, end))
            .map(|(i, m)| {
                let w = &mut self.words[i];
                let was = *w;
                *w &= !m;
                u64::from((m & was).count_ones())
            })
            .sum()
    }

    /// Set bits among the pages `[lo, hi)` meets.
    pub(crate) fn count(&self, lo: u64, hi: u64) -> u64 {
        let (first, end) = self.page_range(lo, hi);
        (word_masks(first, end))
            .map(|(i, m)| u64::from((m & self.words[i]).count_ones()))
            .sum()
    }

    /// Pages `[lo, hi)` meets, set or not.
    pub(crate) fn pages(&self, lo: u64, hi: u64) -> u64 {
        let (first, end) = self.page_range(lo, hi);
        end - first
    }

    /// Clears every page.
    pub(crate) fn clear_all(&mut self) {
        self.words.fill(0);
    }

    /// The first page `[lo, hi)` meets and the one past its last, clamped
    /// to the size; `(0, 0)` when it meets none.
    fn page_range(&self, lo: u64, hi: u64) -> (u64, u64) {
        let (first, end) = (lo / PAGE, hi.div_ceil(PAGE).min(self.size_pages));
        if lo < hi && first < end {
            (first, end)
        } else {
            (0, 0)
        }
    }
}

/// The guest pages a GPU copy of guest memory would hold (resident: read
/// since the last [`Self::clear_all`]) and, of them, those up to date
/// (valid: not written since they were last read). Valid pages are always
/// resident, which lets a read of valid pages skip the resident bitmap.
pub(crate) struct Residency {
    resident: PageBits,
    valid: PageBits,
}

impl Residency {
    /// None resident, over the pages of `size` bytes.
    pub(crate) fn new(size: u64) -> Self {
        Self {
            resident: PageBits::new(size),
            valid: PageBits::new(size),
        }
    }

    /// A guest write over `[lo, hi)`: none of its pages stays valid.
    /// Returns the pages it meets and, of them, the resident ones (what
    /// the copy would upload again at once).
    pub(crate) fn written(&mut self, lo: u64, hi: u64) -> (u64, u64) {
        let listed = self.valid.pages(lo, hi);
        let resident = self.resident.count(lo, hi);
        self.valid.clear(lo, hi);
        (listed, resident)
    }

    /// A read of `[lo, hi)`: its pages become resident and valid. Returns
    /// how many were not valid (what the copy would upload when read) and,
    /// of them, how many were not resident (read for the first time).
    pub(crate) fn read(&mut self, lo: u64, hi: u64) -> (u64, u64) {
        let stale = self.valid.set(lo, hi);
        // With every page valid, every page is resident too.
        let new = match stale {
            0 => 0,
            _ => self.resident.set(lo, hi),
        };
        (stale, new)
    }

    /// Any page may have changed: none is resident.
    pub(crate) fn clear_all(&mut self) {
        self.resident.clear_all();
        self.valid.clear_all();
    }
}

/// Each word holding a page of `[first, end)` and the mask of those pages
/// in it: whole words but at the ends.
fn word_masks(first: u64, end: u64) -> impl Iterator<Item = (usize, u64)> {
    (first / WORD_PAGES..end.div_ceil(WORD_PAGES)).map(move |w| {
        let base = w * WORD_PAGES;
        let (lo, hi) = (first.max(base) - base, end.min(base + WORD_PAGES) - base);
        // `hi - lo` is 1 to 64: a range meeting the word meets a page of it.
        (w as usize, (u64::MAX >> (WORD_PAGES - (hi - lo))) << lo)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bitmap of 300 pages: four whole words and one partial.
    fn bits() -> PageBits {
        PageBits::new(300 * PAGE)
    }

    #[test]
    fn a_range_inside_one_page_meets_it() {
        let mut b = bits();
        assert_eq!(b.set(PAGE + 10, PAGE + 20), 1);
        assert_eq!(b.count(0, PAGE), 0);
        assert_eq!(b.count(PAGE, 2 * PAGE), 1);
        assert_eq!(b.pages(PAGE + 10, PAGE + 20), 1);
    }

    #[test]
    fn one_byte_past_a_boundary_meets_the_next_page() {
        let mut b = bits();
        assert_eq!(b.set(PAGE - 1, PAGE + 1), 2);
        assert_eq!(b.count(0, 2 * PAGE), 2);
        assert_eq!(b.count(2 * PAGE, 3 * PAGE), 0);
    }

    #[test]
    fn an_end_on_a_boundary_does_not_take_the_next_page() {
        let mut b = bits();
        assert_eq!(b.set(PAGE, 3 * PAGE), 2);
        assert_eq!(b.count(0, PAGE), 0);
        assert_eq!(b.count(3 * PAGE, 4 * PAGE), 0);
        assert_eq!(b.pages(PAGE, 3 * PAGE), 2);
        assert_eq!(b.pages(PAGE - 1, PAGE), 1);
    }

    #[test]
    fn a_range_over_several_words_masks_its_ends() {
        let mut b = bits();
        // Pages 5 to 140: the end of word 0, all of word 1 and the start
        // of word 2.
        assert_eq!(b.set(5 * PAGE + 7, 140 * PAGE + 1), 136);
        assert_eq!(b.count(0, 5 * PAGE), 0);
        assert_eq!(b.count(141 * PAGE, 300 * PAGE), 0);
        assert_eq!(b.count(63 * PAGE, 65 * PAGE), 2);
        assert_eq!(b.count(128 * PAGE, 129 * PAGE), 1);
        assert_eq!(b.count(0, u64::MAX), 136);
        assert_eq!(b.clear(64 * PAGE, 128 * PAGE), 64);
        assert_eq!(b.count(0, u64::MAX), 72);
    }

    #[test]
    fn setting_set_pages_again_finds_none_clear() {
        let mut b = bits();
        assert_eq!(b.set(0, 70 * PAGE), 70);
        assert_eq!(b.set(0, 70 * PAGE), 0);
        assert_eq!(b.set(60 * PAGE, 72 * PAGE), 2);
    }

    #[test]
    fn clear_returns_the_pages_that_were_set() {
        let mut b = bits();
        b.set(0, 10 * PAGE);
        assert_eq!(b.clear(5 * PAGE, 20 * PAGE), 5);
        assert_eq!(b.clear(5 * PAGE, 20 * PAGE), 0);
        assert_eq!(b.count(0, u64::MAX), 5);
    }

    #[test]
    fn ranges_past_the_size_are_clamped() {
        let mut b = bits();
        assert_eq!(b.set(290 * PAGE, u64::MAX), 10);
        assert_eq!(b.pages(290 * PAGE, u64::MAX), 10);
        assert_eq!(b.set(400 * PAGE, 500 * PAGE), 0);
        assert_eq!(b.pages(400 * PAGE, 500 * PAGE), 0);
        assert_eq!(b.clear(0, u64::MAX), 10);
        // A size between pages covers the page it ends in.
        let mut b = PageBits::new(PAGE + 1);
        assert_eq!(b.set(0, u64::MAX), 2);
    }

    #[test]
    fn empty_and_inverted_ranges_meet_nothing() {
        let mut b = bits();
        for (lo, hi) in [(5, 5), (PAGE, PAGE), (2 * PAGE, PAGE), (u64::MAX, 0)] {
            assert_eq!(b.set(lo, hi), 0);
            assert_eq!(b.clear(lo, hi), 0);
            assert_eq!(b.count(lo, hi), 0);
            assert_eq!(b.pages(lo, hi), 0);
        }
        assert_eq!(b.count(0, u64::MAX), 0);
    }

    #[test]
    fn clear_all_clears_every_page() {
        let mut b = bits();
        b.set(0, 3 * PAGE);
        b.set(200 * PAGE, 300 * PAGE);
        b.clear_all();
        assert_eq!(b.count(0, u64::MAX), 0);
        assert_eq!(b.set(0, u64::MAX), 300);
    }

    #[test]
    fn a_read_after_a_write_is_stale_but_not_new() {
        let mut r = Residency::new(300 * PAGE);
        // First reads: stale and new.
        assert_eq!(r.read(0, 4 * PAGE), (4, 4));
        assert_eq!(r.read(0, 4 * PAGE), (0, 0));
        // A write over pages 2 to 5, of which 2 and 3 were read.
        assert_eq!(r.written(2 * PAGE, 6 * PAGE), (4, 2));
        assert_eq!(r.written(2 * PAGE, 6 * PAGE), (4, 2));
        // Pages 2 and 3 are read again, pages 4 and 5 for the first time.
        assert_eq!(r.read(0, 6 * PAGE), (4, 2));
        assert_eq!(r.read(0, 6 * PAGE), (0, 0));
    }

    #[test]
    fn clear_all_makes_every_read_new() {
        let mut r = Residency::new(300 * PAGE);
        r.read(PAGE, 3 * PAGE);
        r.clear_all();
        assert_eq!(r.written(0, 4 * PAGE), (4, 0));
        assert_eq!(r.read(0, 4 * PAGE), (4, 4));
        assert_eq!(r.read(0, 0), (0, 0));
    }
}
