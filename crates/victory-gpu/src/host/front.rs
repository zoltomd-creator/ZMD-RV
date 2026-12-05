//! Per-list incremental front-refresh folding ([`FrontAcc`], [`ListFront`])
//! and submission-wide join / parallel planning ([`Plan`], [`front_spans`],
//! [`join_whole`], [`join_fronts`]).

use super::*;

/// Incremental [`ListFront`] accumulator maintained on [`Deferred`] during
/// parallel command-list recording (`defer_refresh`, `defer_gpu_write`,
/// `defer_texture`), avoiding O(steps) rescanning on `victory-submit`.
pub(super) struct FrontAcc {
    copies: Vec<(usize, usize, usize, bool)>,
    copies_at: ByCopy<usize>,
    copies_last: usize,
    whole: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    whole_at: ByCopy<usize>,
    whole_last: usize,
    textures: Vec<std::sync::Arc<crate::texture::Staging>>,
    #[cfg(feature = "diagnostics")]
    exact: Vec<(usize, usize)>,
    /// Set if `put_refreshes` spliced steps out of order; falls back to
    /// [`list_front`].
    pub(super) dirty: bool,
}

impl Default for FrontAcc {
    fn default() -> Self {
        Self {
            copies: Vec::new(),
            copies_at: ByCopy::default(),
            copies_last: usize::MAX,
            whole: Vec::new(),
            whole_at: ByCopy::default(),
            whole_last: usize::MAX,
            textures: Vec::new(),
            #[cfg(feature = "diagnostics")]
            exact: Vec::new(),
            dirty: false,
        }
    }
}

impl FrontAcc {
    #[inline]
    pub(super) fn on_refresh(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, from: usize, len: usize) {
        self.on_refresh_inner(shadow, from, len, false);
    }

    /// Folds a refresh spliced before any `GpuWrite` in the list, updating the
    /// pre-write span in `copies` even if a later `GpuWrite` already set `c.3`.
    #[inline]
    pub(super) fn on_refresh_before_write(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, from: usize, len: usize) {
        self.on_refresh_inner(shadow, from, len, true);
    }

    #[inline]
    fn on_refresh_inner(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, from: usize, len: usize, before_write: bool) {
        if self.dirty {
            return;
        }
        let to = from + len;
        #[cfg(feature = "diagnostics")]
        if shadow.asked_ahead() {
            match self.exact.last_mut() {
                Some(r) if from <= r.1 && r.0 <= to => (r.0, r.1) = (r.0.min(from), r.1.max(to)),
                _ => self.exact.push((from, to)),
            }
        }
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        let wi = if self
            .whole
            .get(self.whole_last)
            .is_some_and(|w| std::sync::Arc::as_ptr(&w.0) as usize == key)
        {
            self.whole_last
        } else {
            *self.whole_at.entry(key).or_insert_with(|| {
                self.whole.push((shadow.clone(), usize::MAX, 0));
                self.whole.len() - 1
            })
        };
        self.whole_last = wi;
        let w = &mut self.whole[wi];
        (w.1, w.2) = (w.1.min(from), w.2.max(to));

        let ci = if self.copies.get(self.copies_last).is_some_and(|c| c.0 == key) {
            self.copies_last
        } else {
            *self.copies_at.entry(key).or_insert_with(|| {
                self.copies.push((key, usize::MAX, 0, false));
                self.copies.len() - 1
            })
        };
        self.copies_last = ci;
        let c = &mut self.copies[ci];
        if before_write || !c.3 {
            (c.1, c.2) = (c.1.min(from), c.2.max(to));
        }
    }

    #[inline]
    pub(super) fn is_written(&self, key: usize) -> bool {
        self.copies_at.get(&key).is_some_and(|&ci| self.copies[ci].3)
    }

    #[inline]
    pub(super) fn on_gpu_write(&mut self, key: usize) {
        if self.dirty {
            return;
        }
        let ci = if self.copies.get(self.copies_last).is_some_and(|c| c.0 == key) {
            self.copies_last
        } else {
            *self.copies_at.entry(key).or_insert_with(|| {
                self.copies.push((key, usize::MAX, 0, false));
                self.copies.len() - 1
            })
        };
        self.copies_last = ci;
        self.copies[ci].3 = true;
    }

    #[inline]
    pub(super) fn on_texture(&mut self, staging: &std::sync::Arc<crate::texture::Staging>) {
        if !self.dirty {
            self.textures.push(staging.clone());
        }
    }

    pub(super) fn clear(&mut self, cap_most: usize) {
        self.copies.clear();
        if self.copies.capacity() > cap_most {
            self.copies.shrink_to(cap_most);
        }
        self.copies_at.clear();
        if self.copies_at.capacity() > cap_most {
            self.copies_at.shrink_to(cap_most);
        }
        self.copies_last = usize::MAX;
        self.whole.clear();
        if self.whole.capacity() > cap_most {
            self.whole.shrink_to(cap_most);
        }
        self.whole_at.clear();
        if self.whole_at.capacity() > cap_most {
            self.whole_at.shrink_to(cap_most);
        }
        self.whole_last = usize::MAX;
        self.textures.clear();
        if self.textures.capacity() > cap_most {
            self.textures.shrink_to(cap_most);
        }
        #[cfg(feature = "diagnostics")]
        {
            self.exact.clear();
            if self.exact.capacity() > cap_most {
                self.exact.shrink_to(cap_most);
            }
        }
        self.dirty = false;
    }

    pub(super) fn to_front(&self, steps: &[Step], textures: bool) -> ListFront {
        if self.dirty {
            return list_front(steps, textures);
        }
        ListFront {
            copies: self.copies.clone(),
            whole: self.whole.clone(),
            textures: if textures { self.textures.clone() } else { Vec::new() },
            #[cfg(feature = "diagnostics")]
            exact: self.exact.clone(),
        }
    }
}

/// Per copy what is refreshed in front of a submission's steps, as
/// [`written_spans`]'s but of all copies, up to the copy's first write by
/// shaders in each part of the submission (`Touch::Part`: another begins).
/// What a part refreshes of a copy it has given to its shaders stays where it
/// stands: around what they write. What a later part refreshes is the
/// title's bytes of before either.
pub(super) fn front_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    // (Copy, from, to), in the order they come, and the part that gave it to
    // shaders last.
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut given: Vec<u32> = Vec::new();
    let (mut part, mut last) = (1, usize::MAX);
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                // (Most come several times on end.)
                let i = if spans.get(last).is_some_and(|s| s.0 == copy) {
                    last
                } else {
                    *at.entry(copy).or_insert_with(|| {
                        spans.push((copy, usize::MAX, 0));
                        given.push(0);
                        spans.len() - 1
                    })
                };
                last = i;
                if given[i] != part {
                    let span = &mut spans[i];
                    (span.1, span.2) = (span.1.min(from), span.2.max(to));
                }
            }
            Touch::Write(copy) => {
                let i = *at.entry(copy).or_insert_with(|| {
                    spans.push((copy, usize::MAX, 0));
                    given.push(0);
                    spans.len() - 1
                });
                given[i] = part;
            }
            Touch::Part => part += 1,
            Touch::Title | Touch::Nothing => {}
        }
    }
    spans.retain(|s| s.1 < s.2);
    spans
}

/// Steps of a submission's lists from which [`Batch::refresh_front`] makes
/// each list's part beside the submitting thread (renderer port #6).
pub(super) const WIDE_PLAN_STEPS: usize = 4096;

/// One list's part of [`front_spans`] (renderer port #6, [`list_front`]).
#[derive(Default)]
pub(super) struct ListFront {
    /// The copies it touches, in the order of their first touch, each with
    /// the span its refreshes cover before the list's first write of it by
    /// shaders (`usize::MAX, 0`: none) and whether it writes it: what
    /// [`join_fronts`] takes.
    pub(super) copies: Vec<(usize, usize, usize, bool)>,
    /// Each copy the list refreshes, in the order of its first refresh, with
    /// the span of all its refreshes (written by shaders or not): what the
    /// submission's asking and the look under flights' writes take
    /// ([`join_whole`]).
    pub(super) whole: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// The textures to bring up to date, in order.
    pub(super) textures: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// Diagnostics ([`ASK_COVER`]): the title ranges of its refreshes of
    /// copies asked about ahead, those that touch the one before joined.
    #[cfg(feature = "diagnostics")]
    pub(super) exact: Vec<(usize, usize)>,
}

/// Diagnostics, since the last frame-rate line, of one submission in eight
/// (the submitting thread does it): the title memory the submission's asking
/// covers, per copy from its first refreshed byte to its last ([`join_whole`]),
/// all copies joined; the bytes of that the lists really refresh; samples.
/// An asking walks every page of its range (some 6 ns a page: 2.1 GB a
/// frame, 3.2-3.6 ms, in the runs of 2026-11-27), whatever was written.
#[cfg(feature = "diagnostics")]
pub(super) static ASK_COVER: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// The bytes `ranges` (from, to) cover, overlaps once.
#[cfg(feature = "diagnostics")]
fn covered(mut ranges: Vec<(usize, usize)>) -> u64 {
    ranges.sort_unstable();
    let (mut bytes, mut end) = (0u64, 0usize);
    for (from, to) in ranges {
        let from = from.max(end);
        if to > from {
            bytes += (to - from) as u64;
            end = to;
        }
    }
    bytes
}

#[cfg(all(test, feature = "diagnostics"))]
mod cover_tests {
    use super::covered;

    #[test]
    fn overlapping_and_touching_ranges_count_once() {
        assert_eq!(covered(Vec::new()), 0);
        assert_eq!(covered(vec![(10, 20)]), 10);
        assert_eq!(covered(vec![(30, 40), (10, 20), (15, 35)]), 30);
        assert_eq!(covered(vec![(0, 10), (10, 20), (5, 6), (100, 101)]), 21);
        assert_eq!(covered(vec![(5, 5), (0, 100), (20, 30)]), 100);
    }
}

/// Notes a sampled submission in [`ASK_COVER`].
#[cfg(feature = "diagnostics")]
pub(super) fn note_ask_cover(fronts: &[ListFront], whole: &[(&std::sync::Arc<crate::shadow::Shadow>, usize, usize)]) {
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !SEEN.fetch_add(1, Ordering::Relaxed).is_multiple_of(8) {
        return;
    }
    let spans = covered(whole.iter().filter(|w| w.0.asked_ahead()).map(|w| (w.1, w.2)).collect());
    let exact = covered(fronts.iter().flat_map(|f| f.exact.iter().copied()).collect());
    ASK_COVER[0].fetch_add(spans, Ordering::Relaxed);
    ASK_COVER[1].fetch_add(exact, Ordering::Relaxed);
    ASK_COVER[2].fetch_add(1, Ordering::Relaxed);
}

/// A list's steps as [`front_spans`] takes them, folded per copy
/// ([`ListFront`]) in a single pass.
pub(super) fn list_front(steps: &[Step], textures: bool) -> ListFront {
    let mut copies: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut copies_at: ByCopy<usize> = ByCopy::default();
    let mut copies_last = usize::MAX;
    let mut whole: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    let mut whole_at: ByCopy<usize> = ByCopy::default();
    let mut whole_last = usize::MAX;
    let mut staged: Vec<std::sync::Arc<crate::texture::Staging>> = Vec::new();
    #[cfg(feature = "diagnostics")]
    let mut exact: Vec<(usize, usize)> = Vec::new();
    for step in steps {
        match step {
            Step::Refresh(shadow, from, len) => {
                let to = *from + *len;
                #[cfg(feature = "diagnostics")]
                if shadow.asked_ahead() {
                    match exact.last_mut() {
                        Some(r) if *from <= r.1 && r.0 <= to => (r.0, r.1) = (r.0.min(*from), r.1.max(to)),
                        _ => exact.push((*from, to)),
                    }
                }
                let key = std::sync::Arc::as_ptr(shadow) as usize;
                let wi = if whole.get(whole_last).is_some_and(|w| std::sync::Arc::as_ptr(&w.0) as usize == key) {
                    whole_last
                } else {
                    *whole_at.entry(key).or_insert_with(|| {
                        whole.push((shadow.clone(), usize::MAX, 0));
                        whole.len() - 1
                    })
                };
                whole_last = wi;
                let w = &mut whole[wi];
                (w.1, w.2) = (w.1.min(*from), w.2.max(to));

                let ci = if copies.get(copies_last).is_some_and(|c| c.0 == key) {
                    copies_last
                } else {
                    *copies_at.entry(key).or_insert_with(|| {
                        copies.push((key, usize::MAX, 0, false));
                        copies.len() - 1
                    })
                };
                copies_last = ci;
                let c = &mut copies[ci];
                if !c.3 {
                    (c.1, c.2) = (c.1.min(*from), c.2.max(to));
                }
            }
            Step::GpuWrite(shadow, ..) => {
                let key = std::sync::Arc::as_ptr(shadow) as usize;
                let ci = if copies.get(copies_last).is_some_and(|c| c.0 == key) {
                    copies_last
                } else {
                    *copies_at.entry(key).or_insert_with(|| {
                        copies.push((key, usize::MAX, 0, false));
                        copies.len() - 1
                    })
                };
                copies_last = ci;
                copies[ci].3 = true;
            }
            Step::Texture(upload) if textures => {
                staged.push(upload.staging.clone());
            }
            _ => {}
        }
    }
    ListFront {
        copies,
        whole,
        textures: staged,
        #[cfg(feature = "diagnostics")]
        exact,
    }
}

/// Per copy the span of everything `fronts` refresh, in the order of the
/// copies' first refreshes: what going over all the lists' steps found
/// before (the asking's ranges, the copies under flights' writes).
pub(super) fn join_whole(fronts: &[ListFront]) -> Vec<(&std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    let most = fronts.iter().map(|f| f.whole.len()).sum();
    let mut at: ByCopy<usize> = ByCopy::with_capacity_and_hasher(most, Default::default());
    let mut out: Vec<(&std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::with_capacity(most);
    for front in fronts {
        for (shadow, from, to) in &front.whole {
            match at.entry(std::sync::Arc::as_ptr(shadow) as usize) {
                std::collections::hash_map::Entry::Occupied(i) => {
                    let s = &mut out[*i.get()];
                    (s.1, s.2) = (s.1.min(*from), s.2.max(*to));
                }
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(out.len());
                    out.push((shadow, *from, *to));
                }
            }
        }
    }
    out
}

/// Fold submission lists per copy on helper threads while waiting for flights
/// and asking write watch whenever `refresh_front()` is active.
pub(super) fn plan_ahead() -> bool {
    refresh_front()
}

/// Since the last frame-rate line ([`plan_ahead`]): submissions planned
/// ahead, lists folded beside, folds made where taken (the list's lock was
/// held, its steps changed, or it was our own list), nanoseconds waited for
/// the folds beside.
pub(super) static PLANNED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// A list's steps as they were folded: how many, and where they lay.
pub(super) fn steps_mark(steps: &[Step]) -> (usize, usize) {
    (steps.len(), steps.as_ptr() as usize)
}

/// The folds of a submission's lists made beside ([`plan_ahead`]).
pub(super) struct Plan {
    /// The lists, by address.
    lists: Vec<usize>,
    folds: std::sync::Arc<Vec<std::sync::Mutex<Option<(ListFront, (usize, usize))>>>>,
    /// The jobs: waited for before the lists may go (on drop at the latest).
    spawned: Option<crate::shadow::Spawned>,
}

impl Plan {
    /// Begins folding dirty `runs` beside, the longest first. Lists whose
    /// incremental [`FrontAcc`] is clean are taken directly in [`Plan::take`]
    /// without waking worker threads.
    pub(super) fn start(runs: &[&HostList]) -> Plan {
        let lists: Vec<usize> = runs.iter().map(|&l| std::ptr::from_ref(l) as usize).collect();
        let folds: std::sync::Arc<Vec<std::sync::Mutex<Option<(ListFront, (usize, usize))>>>> =
            std::sync::Arc::new((0..runs.len()).map(|_| std::sync::Mutex::new(None)).collect());
        let dirty_lens: Vec<usize> = runs
            .iter()
            .map(|l| {
                let d = l.deferred_read();
                if d.front.dirty { d.copies.len() } else { 0 }
            })
            .collect();
        if dirty_lens.iter().sum::<usize>() < WIDE_PLAN_STEPS {
            return Plan { lists, folds, spawned: None };
        }
        PLANNED[0].fetch_add(1, Ordering::Relaxed);
        let mut order: Vec<usize> = (0..runs.len()).filter(|&n| dirty_lens[n] > 0).collect();
        order.sort_by_key(|&n| std::cmp::Reverse(dirty_lens[n]));
        let textures = wide_textures();
        let jobs: Vec<crate::shadow::Job> = order
            .into_iter()
            .map(|n| {
                let (list, folds) = (lists[n], folds.clone());
                Box::new(move || {
                    // SAFETY: the list outlives the plan, which waits for its
                    // jobs before it is dropped ([`crate::shadow::Spawned`]).
                    let list = unsafe { &*(list as *const HostList) };
                    // Never waits for a list's lock: the submitting thread
                    // may hold a write lock while it does jobs of the queue,
                    // while readers (`blocked_by`, `card_steps`) share `try_read`.
                    let Ok(deferred) = list.deferred.try_read() else {
                        return;
                    };
                    let fold = (deferred.front.to_front(&deferred.copies, textures), steps_mark(&deferred.copies));
                    drop(deferred);
                    *folds[n].lock().unwrap_or_else(|e| e.into_inner()) = Some(fold);
                }) as crate::shadow::Job
            })
            .collect();
        Plan { lists, folds, spawned: Some(crate::shadow::wide_spawn(jobs)) }
    }

    /// The folds of `runs` (those planned, after one more of ours at most),
    /// in order: waited for, and made here where there is none or the list's
    /// steps changed since.
    pub(super) fn take(&mut self, runs: &[&HostList]) -> Vec<ListFront> {
        if let Some(spawned) = self.spawned.take() {
            let waiting = std::time::Instant::now();
            spawned.wait();
            PLANNED[3].fetch_add(waiting.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        let textures = wide_textures();
        let ours = runs.len().saturating_sub(self.lists.len());
        let mut out = Vec::with_capacity(runs.len());
        for (n, list) in runs.iter().enumerate() {
            let deferred = list.deferred_read();
            let planned = n
                .checked_sub(ours)
                .filter(|&k| self.lists.get(k) == Some(&(std::ptr::from_ref(*list) as usize)))
                .and_then(|k| self.folds[k].lock().unwrap_or_else(|e| e.into_inner()).take())
                .filter(|(_, mark)| *mark == steps_mark(&deferred.copies));
            match planned {
                Some((fold, _)) => {
                    PLANNED[1].fetch_add(1, Ordering::Relaxed);
                    out.push(fold);
                }
                None => {
                    if self.lists.len() >= 2 && deferred.front.dirty {
                        PLANNED[2].fetch_add(1, Ordering::Relaxed);
                    }
                    out.push(deferred.front.to_front(&deferred.copies, textures));
                }
            }
        }
        out
    }
}

/// Touches of one list, per copy in the order of their first touch: the span
/// of its refreshes before its first write, and whether it is written.
#[cfg(test)]
fn fold_touches(touches: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize, bool)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut copies: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut last = usize::MAX;
    for touch in touches {
        let (key, range) = match touch {
            Touch::Refresh(key, from, to) => (key, Some((from, to))),
            Touch::Write(key) => (key, None),
            _ => continue,
        };
        // (Most come several times on end.)
        let i = if copies.get(last).is_some_and(|c| c.0 == key) {
            last
        } else {
            *at.entry(key).or_insert_with(|| {
                copies.push((key, usize::MAX, 0, false));
                copies.len() - 1
            })
        };
        last = i;
        let c = &mut copies[i];
        match range {
            Some((from, to)) if !c.3 => (c.1, c.2) = (c.1.min(from), c.2.max(to)),
            Some(_) => {}
            None => c.3 = true,
        }
    }
    copies
}

/// [`front_spans`] of the lists whose parts are `lists` ([`fold_touches`]), a
/// new part of the submission beginning at each of `parts`: the same spans,
/// in the same order (`front_tests`).
fn join_keys<'a>(lists: impl Iterator<Item = &'a [(usize, usize, usize, bool)]>, parts: &[usize]) -> Vec<(usize, usize, usize)> {
    let lists: Vec<&[(usize, usize, usize, bool)]> = lists.collect();
    // (As many copies as the longest list has, at least.)
    let room = lists.iter().map(|l| l.len()).max().unwrap_or(0);
    let mut at: ByCopy<usize> = ByCopy::with_capacity_and_hasher(room, Default::default());
    let mut spans: Vec<(usize, usize, usize)> = Vec::with_capacity(room);
    let mut given: Vec<u32> = Vec::with_capacity(room);
    let mut part = 1;
    for (n, copies) in lists.into_iter().enumerate() {
        if parts.contains(&n) {
            part += 1;
        }
        for &(key, from, to, written) in copies {
            let i = *at.entry(key).or_insert_with(|| {
                spans.push((key, usize::MAX, 0));
                given.push(0);
                spans.len() - 1
            });
            // What the list refreshes before it writes the copy counts unless
            // an earlier list of this part gave the copy to shaders.
            if given[i] != part && from < to {
                (spans[i].1, spans[i].2) = (spans[i].1.min(from), spans[i].2.max(to));
            }
            if written {
                given[i] = part;
            }
        }
    }
    spans.retain(|s| s.1 < s.2);
    spans
}

/// [`join_keys`] of the lists' parts, with their copies.
pub(super) fn join_fronts(fronts: &[ListFront], parts: &[usize]) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    let most = fronts.iter().map(|f| f.whole.len()).sum();
    let mut shadows: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::with_capacity_and_hasher(most, Default::default());
    for front in fronts {
        for (shadow, ..) in &front.whole {
            shadows.entry(std::sync::Arc::as_ptr(shadow) as usize).or_insert_with(|| shadow.clone());
        }
    }
    let spans = join_keys(fronts.iter().map(|f| f.copies.as_slice()), parts);
    let mut out = Vec::with_capacity(spans.len());
    out.extend(spans.into_iter().filter_map(|(key, from, to)| Some((shadows.remove(&key)?, from, to))));
    out
}

#[cfg(test)]
mod front_tests {
    use super::{Touch, fold_touches, front_spans, join_keys};

    /// Random submissions of lists (refreshes and shaders' writes of a few
    /// copies, new parts now and then): each list folded on its own and the
    /// folds joined in order give what the whole submission's touches give,
    /// span for span, in the same order (renderer port #6's planning).
    #[test]
    fn lists_folded_apart_and_joined_give_the_submissions_spans() {
        let mut seed = 0x9e37_79b9_u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..3000 {
            let lists = 1 + next(8);
            let copies = 1 + next(6);
            let mut parts = Vec::new();
            let mut whole: Vec<Touch> = Vec::new();
            let mut folds = Vec::new();
            for n in 0..lists {
                if n > 0 && next(4) == 0 {
                    parts.push(n);
                    whole.push(Touch::Part);
                }
                let mut mine: Vec<Touch> = Vec::new();
                for _ in 0..next(12) {
                    let key = 0x1000 * (1 + next(copies));
                    if next(5) == 0 {
                        mine.push(Touch::Write(key));
                        whole.push(Touch::Write(key));
                    } else {
                        let from = next(100);
                        let to = from + 1 + next(50);
                        mine.push(Touch::Refresh(key, from, to));
                        whole.push(Touch::Refresh(key, from, to));
                    }
                }
                folds.push(fold_touches(mine.into_iter()));
            }
            let want = front_spans(whole.into_iter());
            let got = join_keys(folds.iter().map(|f| f.as_slice()), &parts);
            assert_eq!(got, want, "parts {parts:?}");
        }
    }
}
