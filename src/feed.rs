//! The live audio of one channel: a fixed ring of interleaved s16 stereo
//! 48 kHz samples. The decoder thread pushes; the game thread pulls from inside
//! the station's deck update. One ring per channel, shared by every emitter
//! (player car, NPC cars, venues) so all of them hear the same moment.
//!
//! Policy:
//! - Nothing is handed out until `preroll` is queued (a cold start or a stall
//!   plays silence until then).
//! - While nobody pulls (radio off, game paused) the ring is kept trimmed to
//!   exactly `preroll`: a listener who tunes in starts at once, `preroll`
//!   behind live, with the whole rest of the ring as headroom.
//! - If the ring ever fills while someone listens, it jumps back to `preroll`
//!   once instead of shaving samples on every push.
//! - The game side never blocks and never invents silence because of a busy
//!   lock: it reports "nothing this time" and the caller tries on its next tick.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, TryLockError};

pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// No pull for this long means nobody is listening.
const IDLE_MS: u64 = 1000;

struct Ring {
    buf: Box<[i16]>,
    head: usize,
    len: usize,
}

impl Ring {
    fn new(cap: usize) -> Self {
        Ring { buf: vec![0i16; cap].into_boxed_slice(), head: 0, len: 0 }
    }

    fn cap(&self) -> usize {
        self.buf.len()
    }

    fn drop_front(&mut self, n: usize) {
        let n = n.min(self.len);
        self.head = (self.head + n) % self.cap();
        self.len -= n;
    }

    /// Appends `src`, discarding the oldest samples if it does not fit.
    fn push(&mut self, mut src: &[i16]) {
        let cap = self.cap();
        if src.len() >= cap {
            src = &src[src.len() - cap..];
            self.head = 0;
            self.len = 0;
        } else if self.len + src.len() > cap {
            self.drop_front(self.len + src.len() - cap);
        }
        let tail = (self.head + self.len) % cap;
        let first = src.len().min(cap - tail);
        self.buf[tail..tail + first].copy_from_slice(&src[..first]);
        self.buf[..src.len() - first].copy_from_slice(&src[first..]);
        self.len += src.len();
    }

    /// Moves up to `out.len()` of the oldest samples into `out`; returns how many.
    fn pop_into(&mut self, out: &mut [i16]) -> usize {
        let n = out.len().min(self.len);
        let cap = self.cap();
        let first = n.min(cap - self.head);
        out[..first].copy_from_slice(&self.buf[self.head..self.head + first]);
        out[first..n].copy_from_slice(&self.buf[..n - first]);
        self.head = (self.head + n) % cap;
        self.len -= n;
        n
    }
}

pub struct Feed {
    ring: Mutex<Ring>,
    /// Samples (not frames) to hold before playback starts.
    preroll: usize,
    primed: AtomicBool,
    last_pull_ms: AtomicU64,
    pub underruns: AtomicU64,
    pub connected: AtomicBool,
}

fn now_ms() -> u64 {
    unsafe { crate::win::GetTickCount64() }
}

impl Feed {
    pub fn new(buffer_seconds: f32) -> Self {
        let preroll_frames = (buffer_seconds.clamp(0.5, 8.0) * RATE as f32) as usize;
        let cap_frames = preroll_frames * 2 + RATE as usize;
        Self {
            ring: Mutex::new(Ring::new(cap_frames * CHANNELS)),
            preroll: preroll_frames * CHANNELS,
            primed: AtomicBool::new(false),
            last_pull_ms: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            connected: AtomicBool::new(false),
        }
    }

    /// Decoder side: append interleaved stereo samples.
    pub fn push(&self, samples: &[i16]) {
        self.push_at(samples, now_ms());
    }

    fn push_at(&self, samples: &[i16], now: u64) {
        let samples = &samples[..samples.len() & !1];
        if samples.is_empty() {
            return;
        }
        let mut ring = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        let overflow = ring.len + samples.len() > ring.cap();
        ring.push(samples);
        let idle = now.saturating_sub(self.last_pull_ms.load(Ordering::Relaxed)) > IDLE_MS;
        if (idle || overflow) && ring.len > self.preroll {
            let extra = ring.len - self.preroll;
            ring.drop_front(extra);
        }
    }

    /// Decoder side: the stream broke; start over with a fresh preroll.
    pub fn reset(&self) {
        let mut ring = self.ring.lock().unwrap_or_else(|p| p.into_inner());
        ring.head = 0;
        ring.len = 0;
        self.primed.store(false, Ordering::Relaxed);
    }

    /// Game side: fill `out` (interleaved stereo) with audio, or with silence
    /// while buffering. Returns false, leaving `out` untouched, when the decoder
    /// holds the lock this instant; the caller simply tries again next tick.
    pub fn pull(&self, out: &mut [i16]) -> bool {
        self.pull_at(out, now_ms())
    }

    fn pull_at(&self, out: &mut [i16], now: u64) -> bool {
        self.last_pull_ms.store(now, Ordering::Relaxed);
        let mut ring = match self.ring.try_lock() {
            Ok(ring) => ring,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if !self.primed.load(Ordering::Relaxed) {
            if ring.len < self.preroll {
                out.fill(0);
                return true;
            }
            self.primed.store(true, Ordering::Relaxed);
        }
        let n = ring.pop_into(out);
        if n < out.len() {
            // Underrun: play what is there, pad with silence, buffer up again.
            out[n..].fill(0);
            self.primed.store(false, Ordering::Relaxed);
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    pub fn queued_seconds(&self) -> f32 {
        self.ring.try_lock().map(|r| (r.len / CHANNELS) as f32 / RATE as f32).unwrap_or(-1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: usize = RATE as usize * CHANNELS;

    fn ramp(from: i16, n: usize) -> Vec<i16> {
        (0..n).map(|i| from.wrapping_add((i / 2) as i16)).collect()
    }

    #[test]
    fn ring_keeps_order_across_the_wrap() {
        let mut r = Ring::new(8);
        r.push(&[1, 2, 3, 4, 5, 6]);
        let mut out = [0i16; 4];
        assert_eq!(r.pop_into(&mut out), 4);
        assert_eq!(out, [1, 2, 3, 4]);
        r.push(&[7, 8, 9, 10]); // wraps
        let mut out = [0i16; 6];
        assert_eq!(r.pop_into(&mut out), 6);
        assert_eq!(out, [5, 6, 7, 8, 9, 10]);
        assert_eq!(r.len, 0);
    }

    #[test]
    fn ring_overflow_discards_the_oldest() {
        let mut r = Ring::new(4);
        r.push(&[1, 2, 3, 4]);
        r.push(&[5, 6]);
        let mut out = [0i16; 4];
        assert_eq!(r.pop_into(&mut out), 4);
        assert_eq!(out, [3, 4, 5, 6]);
        r.push(&[1, 2, 3, 4, 5, 6, 7, 8]); // larger than the ring
        assert_eq!(r.pop_into(&mut out), 4);
        assert_eq!(out, [5, 6, 7, 8]);
    }

    #[test]
    fn a_listener_hears_silence_until_preroll_then_audio() {
        let feed = Feed::new(1.0);
        let mut out = vec![1i16; 8];
        assert!(feed.pull_at(&mut out, 10_000));
        assert!(out.iter().all(|s| *s == 0));
        feed.push_at(&vec![7i16; SEC / 2], 10_010);
        assert!(feed.pull_at(&mut out, 10_020));
        assert!(out.iter().all(|s| *s == 0), "half a second is below the preroll");
        feed.push_at(&vec![7i16; SEC / 2], 10_030);
        assert!(feed.pull_at(&mut out, 10_040));
        assert!(out.iter().all(|s| *s == 7));
    }

    #[test]
    fn while_nobody_listens_the_ring_stays_at_preroll_and_holds_the_newest_audio() {
        let feed = Feed::new(1.0);
        // Ten seconds of stream, nobody pulling (last pull = 0, clock far ahead).
        for second in 0..10 {
            feed.push_at(&vec![second as i16; SEC], 100_000 + second * 1000);
        }
        assert!((feed.queued_seconds() - 1.0).abs() < 0.001);
        // Tuning in plays at once, and it is the latest second.
        let mut out = vec![0i16; 64];
        assert!(feed.pull_at(&mut out, 110_000));
        assert!(out.iter().all(|s| *s == 9));
    }

    #[test]
    fn a_listener_keeps_headroom_above_preroll() {
        let feed = Feed::new(1.0);
        let mut out = vec![0i16; 2];
        feed.pull_at(&mut out, 50_000); // someone is listening
        feed.push_at(&vec![1i16; SEC * 2], 50_100);
        // Not idle and not full: nothing is trimmed (cap is 3 s here).
        assert!((feed.queued_seconds() - 2.0).abs() < 0.001);
    }

    #[test]
    fn overflow_with_a_listener_jumps_back_to_preroll_once() {
        let feed = Feed::new(1.0);
        let mut out = vec![0i16; 2];
        feed.pull_at(&mut out, 50_000);
        feed.push_at(&vec![1i16; SEC * 2], 50_100);
        feed.pull_at(&mut out, 50_200);
        feed.push_at(&vec![2i16; SEC * 2], 50_300); // 4 s into a 3 s ring
        assert!((feed.queued_seconds() - 1.0).abs() < 0.001);
        feed.pull_at(&mut out, 50_400);
        assert_eq!(out, vec![2, 2]);
    }

    #[test]
    fn underrun_pads_with_silence_and_buffers_up_again() {
        let feed = Feed::new(0.5);
        let mut small = vec![0i16; 4];
        feed.pull_at(&mut small, 1_000);
        feed.push_at(&ramp(100, SEC / 2), 1_010);
        feed.pull_at(&mut small, 1_020);
        assert_eq!(small, vec![100, 100, 101, 101]);
        let mut big = vec![9i16; SEC];
        assert!(feed.pull_at(&mut big, 1_030));
        assert_eq!(big[0], 102);
        assert_eq!(*big.last().unwrap(), 0);
        assert_eq!(feed.underruns.load(Ordering::Relaxed), 1);
        // Below preroll again: silence until it has refilled.
        feed.push_at(&vec![5i16; 64], 1_040);
        feed.pull_at(&mut small, 1_050);
        assert_eq!(small, vec![0, 0, 0, 0]);
    }

    #[test]
    fn a_busy_lock_reports_nothing_instead_of_silence() {
        let feed = Feed::new(0.5);
        let guard = feed.ring.lock().unwrap();
        let mut out = vec![3i16; 4];
        assert!(!feed.pull_at(&mut out, 1_000));
        assert_eq!(out, vec![3, 3, 3, 3], "untouched");
        drop(guard);
    }

    #[test]
    fn an_odd_sample_count_never_swaps_the_channels() {
        let feed = Feed::new(0.5);
        let mut out = vec![0i16; 2];
        feed.pull_at(&mut out, 1_000);
        let mut data = vec![1i16, 2].repeat(SEC / 4);
        data.push(1); // stray half frame
        feed.push_at(&data, 1_010);
        feed.pull_at(&mut out, 1_020);
        assert_eq!(out, vec![1, 2]);
    }
}
