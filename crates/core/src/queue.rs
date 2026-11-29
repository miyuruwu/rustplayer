//! Play queue with shuffle and repeat. Pure logic, deterministic given a seed.

use crate::{RepeatMode, TrackId};

/// Tiny xorshift RNG so core stays dependency-free and tests are deterministic.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[derive(Debug, Clone)]
pub struct Queue {
    ids: Vec<TrackId>,
    /// Play order as indices into `ids`.
    order: Vec<usize>,
    /// Position inside `order`.
    pos: usize,
    shuffle: bool,
    repeat: RepeatMode,
    rng: Rng,
}

impl Queue {
    pub fn new(seed: u64) -> Self {
        Queue {
            ids: Vec::new(),
            order: Vec::new(),
            pos: 0,
            shuffle: false,
            repeat: RepeatMode::Off,
            rng: Rng::new(seed),
        }
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub fn set_repeat(&mut self, mode: RepeatMode) {
        self.repeat = mode;
    }

    /// Replace the queue and start at `start` (an index into `ids`).
    pub fn set(&mut self, ids: Vec<TrackId>, start: usize) {
        self.ids = ids;
        let start = start.min(self.ids.len().saturating_sub(1));
        self.rebuild_order(Some(start));
    }

    /// Remove a deleted track without rebuilding the playback order.
    pub fn remove(&mut self, id: TrackId) {
        if !self.ids.contains(&id) {
            return;
        }
        let mut kept = 0;
        let remap: Vec<_> = self.ids.iter().map(|&queued| {
            (queued != id).then(|| {
                let index = kept;
                kept += 1;
                index
            })
        }).collect();
        self.ids.retain(|&queued| queued != id);
        let mut index = 0;
        let mut before_current = 0;
        self.order.retain_mut(|entry| {
            let position = index;
            index += 1;
            let Some(new_index) = remap[*entry] else { return false };
            *entry = new_index;
            before_current += usize::from(position < self.pos);
            true
        });
        self.pos = before_current.min(self.order.len().saturating_sub(1));
    }

    /// Toggle shuffle, keeping the current track playing.
    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle == on {
            return;
        }
        self.shuffle = on;
        let current = self.current_index();
        self.rebuild_order(current);
    }

    pub fn current(&self) -> Option<TrackId> {
        self.current_index().map(|i| self.ids[i])
    }

    fn current_index(&self) -> Option<usize> {
        self.order.get(self.pos).copied()
    }

    /// Jump to a specific track id already in the queue.
    pub fn jump_to(&mut self, id: TrackId) -> bool {
        if let Some(idx) = self.ids.iter().position(|&t| t == id) {
            if let Some(p) = self.order.iter().position(|&o| o == idx) {
                self.pos = p;
                return true;
            }
        }
        false
    }

    /// Advance. `auto` is true when the previous track ended on its own;
    /// repeat-one only applies then (a manual "next" always moves on).
    /// Returns `None` when playback should stop.
    pub fn next(&mut self, auto: bool) -> Option<TrackId> {
        if self.ids.is_empty() {
            return None;
        }
        if auto && self.repeat == RepeatMode::One {
            return self.current();
        }
        if self.pos + 1 < self.order.len() {
            self.pos += 1;
        } else if self.repeat == RepeatMode::All || (!auto && self.repeat == RepeatMode::One) {
            // Wrap around; avoid replaying the same track first when reshuffling.
            let last = self.current_index();
            self.rebuild_order(None);
            if self.shuffle && self.order.len() > 1 && self.order[0] == last.unwrap_or(usize::MAX) {
                self.order.swap(0, 1);
            }
            self.pos = 0;
        } else {
            return None;
        }
        self.current()
    }

    pub fn prev(&mut self) -> Option<TrackId> {
        if self.ids.is_empty() {
            return None;
        }
        if self.pos > 0 {
            self.pos -= 1;
        } else if self.repeat == RepeatMode::All {
            self.pos = self.order.len() - 1;
        }
        self.current()
    }

    /// Rebuild `order`. If `keep` is given, that index is placed first in
    /// shuffled mode (or at its natural position in sequential mode).
    fn rebuild_order(&mut self, keep: Option<usize>) {
        let n = self.ids.len();
        self.order = (0..n).collect();
        if n == 0 {
            self.pos = 0;
            return;
        }
        if self.shuffle {
            // Fisher-Yates
            for i in (1..n).rev() {
                let j = self.rng.below(i + 1);
                self.order.swap(i, j);
            }
            if let Some(k) = keep {
                let p = self.order.iter().position(|&o| o == k).unwrap();
                self.order.swap(0, p);
            }
            self.pos = 0;
        } else {
            self.pos = keep.unwrap_or(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(n: i64) -> Queue {
        let mut q = Queue::new(42);
        q.set((1..=n).collect(), 0);
        q
    }

    #[test]
    fn sequential_stops_at_end_when_repeat_off() {
        let mut q = q(3);
        assert_eq!(q.current(), Some(1));
        assert_eq!(q.next(true), Some(2));
        assert_eq!(q.next(true), Some(3));
        assert_eq!(q.next(true), None);
    }

    #[test]
    fn repeat_all_wraps() {
        let mut q = q(2);
        q.set_repeat(RepeatMode::All);
        assert_eq!(q.next(true), Some(2));
        assert_eq!(q.next(true), Some(1));
    }

    #[test]
    fn repeat_one_only_on_auto_advance() {
        let mut q = q(3);
        q.set_repeat(RepeatMode::One);
        assert_eq!(q.next(true), Some(1));
        assert_eq!(q.next(true), Some(1));
        assert_eq!(q.next(false), Some(2));
    }

    #[test]
    fn shuffle_visits_every_track_once_per_cycle() {
        let mut q = q(20);
        q.set_shuffle(true);
        let mut seen = vec![q.current().unwrap()];
        while let Some(t) = q.next(true) {
            seen.push(t);
        }
        seen.sort();
        assert_eq!(seen, (1..=20).collect::<Vec<_>>());
    }

    #[test]
    fn shuffle_keeps_current_track() {
        let mut q = q(10);
        q.next(true);
        q.next(true);
        let cur = q.current();
        q.set_shuffle(true);
        assert_eq!(q.current(), cur);
        q.set_shuffle(false);
        assert_eq!(q.current(), cur);
    }

    #[test]
    fn prev_goes_back_and_wraps_with_repeat_all() {
        let mut q = q(3);
        assert_eq!(q.prev(), Some(1));
        q.set_repeat(RepeatMode::All);
        assert_eq!(q.prev(), Some(3));
    }

    #[test]
    fn set_with_start_index() {
        let mut q = Queue::new(1);
        q.set(vec![10, 20, 30], 1);
        assert_eq!(q.current(), Some(20));
        assert!(q.jump_to(30));
        assert_eq!(q.current(), Some(30));
    }

    #[test]
    fn empty_queue_is_safe() {
        let mut q = Queue::new(1);
        assert_eq!(q.current(), None);
        assert_eq!(q.next(true), None);
        assert_eq!(q.prev(), None);
    }

    #[test]
    fn removing_tracks_preserves_current_song_and_remaining_shuffle_order() {
        let mut q = q(5);
        q.set_shuffle(true);
        let expected: Vec<_> = q.order.iter().map(|&i| q.ids[i]).collect();
        assert_eq!(q.next(true), Some(expected[1]));
        q.remove(expected[0]);
        q.remove(expected[2]);
        assert_eq!(q.current(), Some(expected[1]));
        assert_eq!(q.next(true), Some(expected[3]));
        assert_eq!(q.next(true), Some(expected[4]));
        assert_eq!(q.next(true), None);
    }
}
