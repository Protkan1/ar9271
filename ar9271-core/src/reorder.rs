//! Puts the frames of a block acknowledgement session back in order.
//!
//! The access point sends many frames at once and repeats only the missing
//! ones, so they arrive out of order. The chip acknowledges them by itself.
//!
//! Requests about sessions are not authenticated with WPA2. So they only
//! count once a frame agrees with them, or anybody could make us take the
//! next thousands of frames for old ones.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const SEQUENCES: u16 = 4096;
pub const MAX_WINDOW: u16 = 64;
/// When to give up on a missing frame, as long as Linux waits.
const PATIENCE: Duration = Duration::from_millis(100);

struct Held {
    since: Instant,
    frame: Vec<u8>,
}

pub struct Reorder {
    /// Sequence number of the next frame to hand on.
    next: u16,
    /// Frames from `next` on; as long as the window.
    held: VecDeque<Option<Held>>,
    /// No frame came yet, so `next` is only what was announced.
    fresh: bool,
    /// Frames before this one will not be repeated, it was said.
    given_up: Option<u16>,
}

fn distance(from: u16, to: u16) -> u16 {
    to.wrapping_sub(from) % SEQUENCES
}

impl Reorder {
    /// `window` is what the access point asked for; 0 leaves it to us.
    pub fn new(next: u16, window: u16) -> Self {
        let window = match window {
            0 => MAX_WINDOW,
            w => w.min(MAX_WINDOW),
        };
        Reorder {
            next: next % SEQUENCES,
            held: (0..window).map(|_| None).collect(),
            fresh: true,
            given_up: None,
        }
    }

    pub fn window(&self) -> u16 {
        self.held.len() as u16
    }

    /// Moves on by one frame and returns it, if it is there.
    fn step(&mut self) -> Option<Vec<u8>> {
        self.next = (self.next + 1) % SEQUENCES;
        self.held.push_back(None);
        self.held.pop_front().flatten().map(|h| h.frame)
    }

    /// Moves on to `next` and hands out what was held before it.
    fn skip_to(&mut self, next: u16, out: &mut Vec<Vec<u8>>) {
        // Nothing is held beyond the window.
        for _ in 0..distance(self.next, next).min(self.window()) {
            out.extend(self.step());
        }
        self.next = next;
    }

    /// Hands out frames up to the next gap.
    fn advance(&mut self, out: &mut Vec<Vec<u8>>) {
        while self.held[0].is_some() {
            out.extend(self.step());
        }
    }

    /// Takes a frame; returns those whose turn has come.
    pub fn push(&mut self, sequence: u16, frame: Vec<u8>, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let sequence = sequence % SEQUENCES;
        if std::mem::take(&mut self.fresh) && distance(self.next, sequence) >= self.window() {
            self.next = sequence;
        }
        if let Some(next) = self.given_up {
            let skipped = distance(self.next, next);
            if skipped >= self.window() {
                self.given_up = None;
            } else if skipped <= distance(self.next, sequence) {
                self.given_up = None;
                self.skip_to(next, &mut out);
            }
        }
        let ahead = distance(self.next, sequence);
        if ahead >= SEQUENCES / 2 {
            // Already handed on, or given up.
            return out;
        }
        if ahead >= self.window() {
            let next = (sequence + SEQUENCES + 1 - self.window()) % SEQUENCES;
            self.skip_to(next, &mut out);
        }
        let slot = &mut self.held[usize::from(distance(self.next, sequence))];
        if slot.is_none() {
            *slot = Some(Held { since: now, frame });
        }
        self.advance(&mut out);
        out
    }

    /// The access point will not repeat anything before `next`.
    pub fn move_to(&mut self, next: u16) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let next = next % SEQUENCES;
        let skipped = distance(self.next, next);
        if skipped == 0 || skipped > self.window() {
            return out;
        }
        // As far as there are frames; the rest when the next one comes.
        let held = self.held.iter().rposition(Option::is_some);
        let held = held.map_or(0, |at| at as u16 + 1);
        self.skip_to((self.next + skipped.min(held)) % SEQUENCES, &mut out);
        self.advance(&mut out);
        self.given_up = Some(next);
        out
    }

    /// Hands out frames that have waited too long for a missing one.
    pub fn expire(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while self
            .held
            .iter()
            .flatten()
            .any(|h| now.saturating_duration_since(h.since) >= PATIENCE)
        {
            while self.held[0].is_none() {
                self.step();
            }
            self.advance(&mut out);
        }
        out
    }

    /// Everything still held, in order.
    pub fn finish(mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let end = (self.next + self.window()) % SEQUENCES;
        self.skip_to(end, &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: u16) -> Vec<u8> {
        n.to_le_bytes().to_vec()
    }

    fn numbers(frames: Vec<Vec<u8>>) -> Vec<u16> {
        frames
            .iter()
            .map(|f| u16::from_le_bytes([f[0], f[1]]))
            .collect()
    }

    #[test]
    fn orders_and_drops_repeats() {
        let now = Instant::now();
        let mut r = Reorder::new(4094, 0);
        assert_eq!(r.window(), 64);
        let mut push = |n| numbers(r.push(n, frame(n), now));
        assert_eq!(push(4094), [4094]);
        assert!(push(0).is_empty());
        assert!(push(1).is_empty());
        assert!(push(0).is_empty());
        assert_eq!(push(4095), [4095, 0, 1]);
        assert!(push(4095).is_empty());
        assert_eq!(push(2), [2]);
    }

    #[test]
    fn gives_up_on_missing_frames() {
        let now = Instant::now();
        let mut r = Reorder::new(10, 8);
        assert!(r.push(11, frame(11), now).is_empty());
        assert!(r.push(13, frame(13), now + PATIENCE / 2).is_empty());
        assert!(r.expire(now + PATIENCE / 2).is_empty());
        assert_eq!(numbers(r.expire(now + PATIENCE)), [11]);
        assert_eq!(numbers(r.expire(now + PATIENCE * 2)), [13]);
        // Late after all.
        assert!(r.push(12, frame(12), now).is_empty());
        assert_eq!(numbers(r.push(14, frame(14), now)), [14]);
        // Beyond the window, which spans 8 frames.
        assert!(r.push(17, frame(17), now).is_empty());
        assert_eq!(numbers(r.push(24, frame(24), now)), [17]);
        assert_eq!(numbers(r.move_to(20)), []);
        assert!(r.push(22, frame(22), now).is_empty());
        assert_eq!(numbers(r.move_to(22)), [22]);
        assert!(r.move_to(5).is_empty());
        assert_eq!(numbers(r.finish()), [24]);
    }

    /// Random losses, repeats and disorder against a simple model.
    #[test]
    fn never_out_of_order() {
        let now = Instant::now();
        let mut state = 1u32;
        let mut random = |n: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (state >> 16) % n
        };
        for window in [1, 2, 7, 8, 63, 64] {
            let mut r = Reorder::new(4000, window);
            let mut last: Option<u16> = None;
            let mut base = 4000u16;
            for step in 0..20_000u64 {
                let at = now + Duration::from_millis(step);
                let n = (base + random(u32::from(window) + 2) as u16) % SEQUENCES;
                if random(3) == 0 {
                    base = (base + 1) % SEQUENCES;
                }
                let mut out = r.push(n, frame(n), at);
                match random(50) {
                    0 => out.extend(r.move_to(base + random(70) as u16)),
                    _ => out.extend(r.expire(at)),
                }
                for n in numbers(out) {
                    if let Some(last) = last {
                        let d = distance(last, n);
                        assert!(d > 0 && d < SEQUENCES / 2, "{last} then {n}");
                    }
                    last = Some(n);
                }
            }
        }
    }
}
