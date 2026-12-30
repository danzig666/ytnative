//! The next answers of a live SABR stream with short segments, asked for while one is loading
//! (SmartTube's `SabrLivePrefetcher`, reviewed through d3f44efd, 2026-12-30).
//!
//! The server takes about a second per answer however small the segment is: asked one after
//! another, 1 s segments come slower than they play. Requests at the same time take a second each.
//! Only segments the server said exist are asked for (a later one is held until it does).

use anyhow::{bail, Context, Result};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Answers asked for past the one being loaded.
pub const COUNT: i64 = 3;
/// Longer segments load faster than they play.
pub const MAX_SEGMENT_MS: i64 = 2_000;
/// Segments an answer is taken to hold at most.
pub const MAX_PER_ANSWER: i64 = 4;
/// Of an answer with one segment, in segments of the formats' bitrate: more is the server's burst
/// towards its readahead.
const ANSWER_SEGMENTS: f64 = 2.5;
const MIN_BYTES: u64 = 1 << 20;
const MAX_BYTES: u64 = 12 << 20;
/// Nothing is asked for ahead for this long after a burst: each request would get the same one.
const BURST_PAUSE: Duration = Duration::from_secs(10);
/// How long an answer on its way is waited for before the stream asks itself.
const WAIT: Duration = Duration::from_secs(10);

/// The most an answer asked for ahead may hold.
pub fn max_answer_bytes(bitrate: u64, segment_ms: i64, segments: i64) -> u64 {
    let segment = bitrate as f64 / 8.0 * segment_ms.max(0) as f64 / 1000.0;
    ((segment * (segments as f64 - 1.0 + ANSWER_SEGMENTS)) as u64).clamp(MIN_BYTES, MAX_BYTES)
}

enum Answer {
    Coming,
    Here(Vec<u8>),
    Burst,
    Failed,
}

struct Slot {
    answer: Mutex<Answer>,
    changed: Condvar,
    dropped: AtomicBool,
}

struct Fetch {
    /// The next segment of each track this answer goes on with.
    next: Vec<i64>,
    slot: Arc<Slot>,
}

impl Drop for Fetch {
    /// Nobody reads it any more: its thread stops at its next read.
    fn drop(&mut self) {
        self.slot.dropped.store(true, Relaxed);
    }
}

/// The answers asked for ahead. Dropping it (or one of them) ends their downloads.
#[derive(Default)]
pub struct Prefetcher {
    fetches: Vec<Fetch>,
    paused_until: Option<Instant>,
}

impl Prefetcher {
    /// What was asked for no longer follows (a seek, a new session, another host).
    pub fn clear(&mut self) {
        self.fetches.clear();
    }

    /// Whether an answer from `next` on is still to be asked for.
    pub fn wants(&mut self, next: &[i64]) -> bool {
        if self.fetches.iter().any(|f| matches!(*f.slot.answer.lock().unwrap(), Answer::Burst)) {
            self.fetches.retain(|f| !matches!(*f.slot.answer.lock().unwrap(), Answer::Burst));
            self.paused_until = Some(Instant::now() + BURST_PAUSE);
        }
        self.paused_until.is_none_or(|t| Instant::now() >= t) && self.fetches.iter().all(|f| f.next != next)
    }

    pub fn fetch(&mut self, next: Vec<i64>, req: reqwest::blocking::RequestBuilder, max: u64) {
        let slot = Arc::new(Slot { answer: Mutex::new(Answer::Coming), changed: Condvar::new(), dropped: AtomicBool::new(false) });
        let to = slot.clone();
        let spawned = std::thread::Builder::new().name("sabr-ahead".into()).stack_size(512 << 10).spawn(move || {
            let a = match load(req, max, &to.dropped) {
                Ok(Some(b)) => Answer::Here(b),
                Ok(None) => Answer::Burst,
                Err(_) => Answer::Failed,
            };
            *to.answer.lock().unwrap() = a;
            to.changed.notify_all();
        });
        if spawned.is_ok() {
            self.fetches.push(Fetch { next, slot });
        }
    }

    /// The answer that goes on from `next`, if it was asked for and came (waiting for it a little).
    /// The ones for segments the stream is past are dropped, and their downloads ended.
    pub fn take(&mut self, next: &[i64]) -> Option<Vec<u8>> {
        self.fetches.retain(|f| f.next == next || f.next.iter().zip(next).all(|(a, b)| a > b));
        let i = self.fetches.iter().position(|f| f.next == next)?;
        let f = self.fetches.remove(i);
        let g = f.slot.answer.lock().unwrap();
        let (mut g, _) = f.slot.changed.wait_timeout_while(g, WAIT, |a| matches!(a, Answer::Coming)).unwrap();
        match std::mem::replace(&mut *g, Answer::Failed) {
            Answer::Here(b) => Some(b),
            Answer::Burst => {
                self.paused_until = Some(Instant::now() + BURST_PAUSE);
                None
            }
            _ => None,
        }
    }
}

/// The whole answer; `None` for a burst of more than `max` bytes.
fn load(req: reqwest::blocking::RequestBuilder, max: u64, dropped: &AtomicBool) -> Result<Option<Vec<u8>>> {
    let resp = req.send()?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    let len = resp.content_length();
    read_answer(resp, len, max, dropped)
}

fn read_answer(mut from: impl Read, len: Option<u64>, max: u64, dropped: &AtomicBool) -> Result<Option<Vec<u8>>> {
    if len.is_some_and(|n| n > max) {
        return Ok(None);
    }
    // A known length: read straight into a buffer of that size.
    let mut out = Vec::with_capacity(len.unwrap_or(0) as usize);
    let mut chunk = vec![0u8; 32 * 1024];
    loop {
        if dropped.load(Relaxed) {
            bail!("no longer wanted");
        }
        let n = from.read(&mut chunk).context("read")?;
        if n == 0 {
            break;
        }
        if (out.len() + n) as u64 > max {
            return Ok(None);
        }
        out.extend_from_slice(&chunk[..n]);
    }
    if len.is_some_and(|n| n != out.len() as u64) {
        bail!("incomplete");
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_whole_too_big_or_cut_short() {
        let (go, stop) = (AtomicBool::new(false), AtomicBool::new(true));
        let data = vec![7u8; 100_000];
        for len in [None, Some(100_000)] {
            assert_eq!(read_answer(&data[..], len, 100_000, &go).unwrap().unwrap(), data);
            assert!(read_answer(&data[..], len, 99_999, &go).unwrap().is_none());
        }
        assert!(read_answer(&data[..], Some(100_001), 200_000, &go).is_err());
        assert!(read_answer(&data[..], None, 200_000, &stop).is_err());
        assert_eq!(max_answer_bytes(100, 1000, 1), MIN_BYTES);
        assert_eq!(max_answer_bytes(8_000_000, 1000, 1), 2_500_000);
        assert_eq!(max_answer_bytes(8_000_000, 1000, 4), 5_500_000);
        assert_eq!(max_answer_bytes(80_000_000, 2000, 4), MAX_BYTES);
    }

    #[test]
    fn skipped_answers_are_dropped_and_a_burst_pauses() {
        let mut p = Prefetcher::default();
        let mut add = |p: &mut Prefetcher, next: [i64; 2], a: Answer| {
            let slot = Arc::new(Slot { answer: Mutex::new(a), changed: Condvar::new(), dropped: AtomicBool::new(false) });
            p.fetches.push(Fetch { next: next.to_vec(), slot: slot.clone() });
            slot
        };
        let old = add(&mut p, [5, 5], Answer::Coming);
        add(&mut p, [6, 6], Answer::Here(vec![1]));
        let later = add(&mut p, [7, 7], Answer::Coming);
        assert!(!p.wants(&[7, 7]) && p.wants(&[8, 8]));
        assert_eq!(p.take(&[6, 6]), Some(vec![1]));
        assert!(old.dropped.load(Relaxed) && !later.dropped.load(Relaxed));
        assert_eq!(p.take(&[9, 9]), None);
        assert!(later.dropped.load(Relaxed) && p.fetches.is_empty());
        add(&mut p, [9, 9], Answer::Burst);
        assert!(!p.wants(&[10, 10]) && p.fetches.is_empty());
    }
}
