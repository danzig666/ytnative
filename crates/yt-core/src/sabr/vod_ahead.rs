//! The next answers of a video, asked for while one is loading, as long as fewer at a time come
//! too slowly for it (SmartTube's `SabrVodPrefetcher`, reviewed through 031e66a0, 2027-01-01).
//!
//! A media server sends what it hasn't cached (a rarely watched video) at 10 to 28 Mbit/s however
//! fast the connection is, less than a demanding 4K60 scene needs. Answers at the same time add
//! up. When the connection itself is the limit they don't, and only take from each other: so one
//! more at a time is tried, and kept if they came faster than without it ([`Speed`]).
//!
//! An answer is read while it comes. What is not read yet counts toward one limit: a download
//! past it waits.
//!
//! Not ported: making the servers cache the segments beforehand (`SabrCacheWarmer`,
//! `SabrDirectSegment`). That needs the formats' direct URLs, and where there are any this app
//! plays them.

use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// At a time at most, the stream's own among them.
pub const MAX_ANSWERS: usize = 4;
/// An answer holds whole segments of each track until they last this long (measured 2027-01-01
/// on 7 videos: one segment of 7.0 s or more, else two).
pub const ANSWER_MS: i64 = 7_000;
/// So many answers at a time are plenty when they come this many times faster than it plays.
const PLENTY: u64 = 2;
/// The pause after [`MAX_MISSES`] answers in a row that failed or weren't needed, or after one
/// more at a time came no faster twice in a row.
const PAUSE: Duration = Duration::from_secs(300);
/// After the first time it didn't: a start's device is busy.
const FIRST_PAUSE: Duration = Duration::from_secs(30);
const MAX_MISSES: u32 = 2;
/// A speed is known after this long, and is about the last 5 to 10 s. That one more at a time is
/// no faster is only told by `JUDGED` of it, without its first `SETTLE`.
const MIN_MEASURED: Duration = Duration::from_secs(2);
const JUDGED: Duration = Duration::from_secs(5);
const SETTLE: Duration = Duration::from_secs(2);
/// An answer that takes this long to begin is likely of something uncached.
const SLOW_ANSWER: Duration = Duration::from_millis(500);
/// A download waits this long for the stream to read it at most: the server drops it then.
const MAX_HOLD: Duration = Duration::from_secs(20);
/// The stream waits for an answer's next bytes this long at most.
const WAIT: Duration = Duration::from_secs(5);
/// With no byte for this long, an answer of a server that was left is dropped.
const STUCK: Duration = Duration::from_secs(2);

/// How fast so many answers at a time came.
#[derive(Default, Clone, Copy)]
struct Rate {
    started: Option<Instant>,
    bytes: u64,
    time: Duration,
}

impl Rate {
    fn add(&mut self, bytes: u64, from: Instant, now: Instant, settle: Duration) {
        let Some(start) = self.started.map(|s| s + settle).filter(|s| now > *s) else { return };
        self.bytes += bytes;
        self.time += now.saturating_duration_since(from.max(start));
        if self.time > 2 * JUDGED {
            // What's older counts less and less.
            self.bytes /= 2;
            self.time /= 2;
        }
    }

    /// In bits per second, 0 for not known.
    fn bitrate(&self, min: Duration) -> u64 {
        if self.time < min { 0 } else { (self.bytes as f64 * 8.0 / self.time.as_secs_f64()) as u64 }
    }
}

/// What is known of the connection, for the next videos too: no more than `count` at a time
/// before `until`, as one more took from the others.
#[derive(Default)]
struct Line {
    until: Option<Instant>,
    count: usize,
    failures: u32,
}

static LINE: Mutex<Line> = Mutex::new(Line { until: None, count: 0, failures: 0 });

/// How fast the answers come in total, by how many load at a time.
struct Speed {
    rates: [Rate; MAX_ANSWERS],
    loading: usize,
    updated: Instant,
    paused_until: Option<Instant>,
    misses: u32,
    slow_answer: bool,
    line: &'static Mutex<Line>,
}

impl Speed {
    fn new(line: &'static Mutex<Line>) -> Speed {
        Speed { rates: Default::default(), loading: 0, updated: Instant::now(), paused_until: None, misses: 0, slow_answer: false, line }
    }

    fn rate(&mut self) -> Option<(&mut Rate, Duration)> {
        let i = self.loading.min(MAX_ANSWERS).checked_sub(1)?;
        Some((&mut self.rates[i], if i > 0 { SETTLE } else { Duration::ZERO }))
    }

    fn read(&mut self, bytes: u64, now: Instant) {
        let from = self.updated;
        if let Some((r, settle)) = self.rate() {
            r.add(bytes, from, now, settle);
        }
        self.updated = now;
    }

    fn start(&mut self, now: Instant) {
        self.read(0, now);
        self.loading += 1;
        if let Some((r, _)) = self.rate() {
            r.started.get_or_insert(now);
        }
    }

    fn end(&mut self, now: Instant) {
        self.read(0, now);
        self.loading -= 1;
    }

    fn miss(&mut self, now: Instant) {
        self.misses += 1;
        if self.misses >= MAX_MISSES {
            self.misses = 0;
            self.paused_until = Some(now + PAUSE);
        }
    }

    /// How many answers to load at a time, the stream's own among them: the fewest that are
    /// plenty, one more than is known not to be till it's known too.
    fn count(&mut self, video: u64, buffered_ms: i64, now: Instant) -> usize {
        let mut line = self.line.lock().unwrap();
        let max = if self.paused_until.is_some_and(|t| now < t) {
            1
        } else if line.until.is_some_and(|t| now < t) {
            line.count
        } else {
            MAX_ANSWERS
        };
        for count in 1..max {
            // Known sooner of one that took long to begin: both say its segments aren't cached.
            let min = if count == 1 && self.slow_answer { MIN_MEASURED / 2 } else { MIN_MEASURED };
            let (rate, more) = (self.rates[count - 1].bitrate(min), self.rates[count].bitrate(MIN_MEASURED));
            let n = count as u64;
            // Or what so many have of one more is plenty: their own speed is an older one.
            if rate == 0 || rate >= video * PLENTY || more * n / (n + 1) >= video * PLENTY {
                return count;
            }
            // Two came 1.25 to 2.6 times faster than one when each was paced, 0.8 to 1.14 times
            // when the connection was the limit.
            let faster = more as f64 >= rate as f64 * (1.0 + 0.4 / (n + 1) as f64);
            let judged = self.rates[count].time >= JUDGED;
            if more == 0 || (!faster && !judged) {
                // Tried if the stream's own comes in time even when they only take from each
                // other, or when so many are slower than it plays (it will stall anyway), or
                // barely faster when the last one more came with half of its share.
                let shared = count > 1 && rate as f64 >= self.rates[count - 2].bitrate(MIN_MEASURED) as f64 * (1.0 + 0.5 / (n - 1) as f64);
                let in_time = buffered_ms.max(0) as u64 >= (n + 1) * ANSWER_MS as u64 * video / rate;
                return if rate < video || (shared && rate < video * 3 / 2) || in_time { count + 1 } else { count };
            }
            if !faster {
                self.rates[count] = Rate::default(); // tried again after the pause
                line.count = count;
                line.until = Some(now + if line.failures == 0 { FIRST_PAUSE } else { PAUSE });
                line.failures += 1;
                return count;
            }
            if judged {
                line.failures = 0;
            }
        }
        max
    }
}

/// Measures what is read through it.
pub struct Metered<R> {
    from: R,
    speed: Arc<Mutex<Speed>>,
    loading: bool,
}

impl<R> Metered<R> {
    fn new(from: R, speed: Arc<Mutex<Speed>>) -> Self {
        let mut m = Metered { from, speed, loading: false };
        m.set_loading(true);
        m
    }

    fn set_loading(&mut self, on: bool) {
        if self.loading != on {
            self.loading = on;
            let mut s = self.speed.lock().unwrap();
            if on { s.start(Instant::now()) } else { s.end(Instant::now()) }
        }
    }
}

impl<R: Read> Read for Metered<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.from.read(buf)?;
        if n == 0 {
            self.set_loading(false);
        } else if self.loading {
            self.speed.lock().unwrap().read(n as u64, Instant::now());
        }
        Ok(n)
    }
}

impl<R> Drop for Metered<R> {
    fn drop(&mut self) {
        self.set_loading(false);
    }
}

struct Coming {
    blocks: VecDeque<Vec<u8>>,
    /// Loaded to its end, or why it was not.
    done: Option<std::result::Result<(), String>>,
    last_byte: Instant,
}

struct Slot {
    st: Mutex<Coming>,
    changed: Condvar,
    dropped: AtomicBool,
    /// The stream reads it now: it waits for no room.
    turn: AtomicBool,
    /// Bytes not read yet, of all the answers.
    kept: Arc<AtomicUsize>,
}

impl Slot {
    /// Appends what came. False when nobody wants more.
    fn push(&self, data: &[u8]) -> bool {
        let mut st = self.st.lock().unwrap();
        if self.dropped.load(Relaxed) {
            return false;
        }
        st.blocks.push_back(data.to_vec());
        st.last_byte = Instant::now();
        self.kept.fetch_add(data.len(), Relaxed);
        self.changed.notify_all();
        true
    }

    fn has_room(&self, max: usize) -> bool {
        self.turn.load(Relaxed) || self.dropped.load(Relaxed) || self.kept.load(Relaxed) < max
    }

    fn drop_answer(&self) {
        let mut st = self.st.lock().unwrap();
        self.dropped.store(true, Relaxed);
        let left: usize = st.blocks.drain(..).map(|b| b.len()).sum();
        self.kept.fetch_sub(left, Relaxed);
        self.changed.notify_all();
    }

    fn load(&self, req: reqwest::blocking::RequestBuilder, speed: &Arc<Mutex<Speed>>, max: usize) -> std::result::Result<(), String> {
        let resp = req.send().map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let mut from = Metered::new(resp, speed.clone());
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = from.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 || !self.push(&chunk[..n]) {
                return Ok(());
            }
            if !self.has_room(max) {
                from.set_loading(false); // it isn't loading while it waits
                let since = Instant::now();
                let mut st = self.st.lock().unwrap();
                while !self.has_room(max) {
                    if since.elapsed() >= MAX_HOLD {
                        return Err("held too long".into());
                    }
                    // Looked at again: the room is also what the other answers leave.
                    st = self.changed.wait_timeout(st, Duration::from_millis(250)).unwrap().0;
                }
                drop(st);
                from.set_loading(true);
            }
        }
    }
}

/// An answer asked for ahead, read while it comes.
pub struct Answer {
    slot: Arc<Slot>,
    block: Vec<u8>,
    at: usize,
}

impl Read for Answer {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.at == self.block.len() {
            let st = self.slot.st.lock().unwrap();
            let (mut st, _) = self.slot.changed.wait_timeout_while(st, WAIT, |s| s.blocks.is_empty() && s.done.is_none()).unwrap();
            match (st.blocks.pop_front(), &st.done) {
                (Some(b), _) => {
                    self.slot.kept.fetch_sub(b.len(), Relaxed);
                    (self.block, self.at) = (b, 0);
                }
                (None, Some(Ok(()))) => return Ok(0),
                (None, Some(Err(e))) => return Err(std::io::Error::other(e.clone())),
                (None, None) => return Err(std::io::ErrorKind::TimedOut.into()),
            }
        }
        let n = buf.len().min(self.block.len() - self.at);
        buf[..n].copy_from_slice(&self.block[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.slot.drop_answer();
    }
}

struct Fetch {
    /// The next segment of each track it goes on with.
    next: Vec<i64>,
    /// What it should come to.
    bytes: u64,
    /// `None` once it is the stream's turn to read it.
    answer: Option<Answer>,
}

impl Fetch {
    fn is_done(&self) -> bool {
        self.answer.as_ref().is_none_or(|a| a.slot.st.lock().unwrap().done.is_some())
    }

    fn is_stuck(&self) -> bool {
        self.answer.as_ref().is_some_and(|a| {
            let st = a.slot.st.lock().unwrap();
            st.done.is_none() && st.last_byte.elapsed() >= STUCK
        })
    }
}

/// The answers asked for ahead, in their order. Dropping one ends its download.
pub struct VodAhead {
    speed: Arc<Mutex<Speed>>,
    fetches: VecDeque<Fetch>,
    kept: Arc<AtomicUsize>,
    /// What they may keep unread in all.
    pub max_bytes: usize,
    /// Only answers that begin less than this after the playhead are asked for.
    pub max_ahead_ms: i64,
    /// Tests: so many at a time, whatever the speed.
    #[cfg(test)]
    pub forced: usize,
}

impl Default for VodAhead {
    fn default() -> Self {
        VodAhead {
            speed: Arc::new(Mutex::new(Speed::new(&LINE))),
            fetches: VecDeque::new(),
            kept: Default::default(),
            max_bytes: 32 << 20,
            max_ahead_ms: 30_000,
            #[cfg(test)]
            forced: 0,
        }
    }
}

impl VodAhead {
    /// What was asked for no longer follows (a seek, a new session).
    pub fn clear(&mut self) {
        self.fetches.clear();
    }

    /// The stream left its server: what still comes from it is the video's, only what stands
    /// still there won't come.
    pub fn server_left(&mut self) {
        self.fetches.retain(|f| !f.is_stuck());
    }

    /// The stream's own answer, measured. `waited`: from its request to its headers.
    pub fn own<R: Read>(&self, answer: R, waited: Duration) -> Metered<R> {
        self.speed.lock().unwrap().slow_answer = waited >= SLOW_ANSWER;
        Metered::new(answer, self.speed.clone())
    }

    /// How many answers come now.
    pub fn loading(&self) -> usize {
        self.speed.lock().unwrap().loading
    }

    /// The first segments of the last answer asked for.
    pub fn last(&self) -> Option<&[i64]> {
        self.fetches.back().map(|f| &f.next[..])
    }

    /// Whether to ask for one more. `video`: what the next segments need, in bits per second;
    /// `bytes`: what it should come to; `own`: the stream reads an answer of its own.
    pub fn wants_more(&self, video: u64, buffered_ms: i64, bytes: u64, own: bool) -> bool {
        let count = self.speed.lock().unwrap().count(video, buffered_ms, Instant::now());
        #[cfg(test)]
        let count = count.max(self.forced);
        let loading = own as usize + self.fetches.iter().filter(|f| !f.is_done()).count();
        // The first one waits for the stream when it doesn't fit.
        let expected = bytes + self.fetches.iter().map(|f| f.bytes).sum::<u64>();
        let room = self.kept.load(Relaxed) < self.max_bytes && (self.fetches.is_empty() || expected <= self.max_bytes as u64);
        loading < count && room
    }

    pub fn fetch(&mut self, next: Vec<i64>, req: reqwest::blocking::RequestBuilder, bytes: u64) {
        let slot = Arc::new(Slot {
            st: Mutex::new(Coming { blocks: VecDeque::new(), done: None, last_byte: Instant::now() }),
            changed: Condvar::new(),
            dropped: AtomicBool::new(false),
            turn: AtomicBool::new(false),
            kept: self.kept.clone(),
        });
        let (to, speed, max) = (slot.clone(), self.speed.clone(), self.max_bytes);
        let spawned = std::thread::Builder::new().name("sabr-ahead".into()).stack_size(512 << 10).spawn(move || {
            let r = to.load(req, &speed, max);
            if let (Err(e), false) = (&r, to.dropped.load(Relaxed)) {
                eprintln!("[sabr] an answer asked for ahead failed: {e}");
                speed.lock().unwrap().miss(Instant::now());
            }
            to.st.lock().unwrap().done = Some(r);
            to.changed.notify_all();
        });
        if spawned.is_ok() {
            self.fetches.push_back(Fetch { next, bytes, answer: Some(Answer { slot, block: Vec::new(), at: 0 }) });
        }
    }

    /// The answer that goes on from `next`, if it was asked for. The ones the stream is past are
    /// dropped: the answers before held other segments than expected.
    pub fn take(&mut self, next: &[i64]) -> Option<Answer> {
        while let Some(f) = self.fetches.front() {
            if f.next == next {
                let a = self.fetches.pop_front()?.answer?;
                a.slot.turn.store(true, Relaxed);
                a.slot.changed.notify_all();
                self.speed.lock().unwrap().misses = 0;
                return Some(a);
            }
            if f.next.iter().zip(next).all(|(a, b)| a >= b) {
                break; // still to come: the stream asks for what is before it
            }
            self.fetches.pop_front();
            self.speed.lock().unwrap().miss(Instant::now());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MBIT: u64 = 1_000_000;

    fn speed() -> Speed {
        Speed::new(Box::leak(Box::default()))
    }

    /// `n` answers at a time for `secs`, `mbit` in total.
    fn run(s: &mut Speed, now: &mut Instant, n: usize, secs: u64, mbit: u64) {
        (0..n).for_each(|_| s.start(*now));
        for _ in 0..secs * 10 {
            *now += Duration::from_millis(100);
            s.read(mbit * MBIT / 80, *now);
        }
        (0..n).for_each(|_| s.end(*now));
    }

    #[test]
    fn as_many_at_a_time_as_make_it_plenty() {
        let (mut s, mut t) = (speed(), Instant::now());
        assert_eq!(s.count(20 * MBIT, 30_000, t), 1, "no speed known yet");
        run(&mut s, &mut t, 1, 1, 15);
        assert_eq!(s.count(20 * MBIT, 0, t), 1);
        s.slow_answer = true;
        assert_eq!(s.count(20 * MBIT, 0, t), 2, "known sooner of one that began late");
        run(&mut s, &mut t, 1, 3, 15);
        assert_eq!((s.count(7 * MBIT, 0, t), s.count(20 * MBIT, 0, t)), (1, 2));
        // Enough at one at a time, not plenty: another is tried only with enough buffered.
        assert_eq!((s.count(10 * MBIT, 5_000, t), s.count(10 * MBIT, 10_000, t)), (1, 2));
        run(&mut s, &mut t, 2, 9, 30);
        assert_eq!((s.count(15 * MBIT, 0, t), s.count(25 * MBIT, 0, t)), (2, 3));
        // Twice what it needs, had it its share of three: two do.
        run(&mut s, &mut t, 3, 9, 70);
        assert_eq!(s.count(20 * MBIT, 0, t), 2);
    }

    #[test]
    fn no_more_when_the_connection_is_the_limit() {
        let (mut s, mut t) = (speed(), Instant::now());
        run(&mut s, &mut t, 1, 6, 15);
        run(&mut s, &mut t, 2, 9, 16);
        assert_eq!(s.count(20 * MBIT, 0, t), 1);
        assert_eq!(s.count(20 * MBIT, 0, t + Duration::from_secs(29)), 1);
        t += Duration::from_secs(31);
        assert_eq!(s.count(20 * MBIT, 0, t), 2, "tried again");
        run(&mut s, &mut t, 2, 9, 16);
        assert_eq!(s.count(20 * MBIT, 0, t), 1);
        assert_eq!(s.count(20 * MBIT, 0, t + Duration::from_secs(299)), 1, "longer the second time");
        let mut s = speed();
        run(&mut s, &mut t, 1, 6, 15);
        s.miss(t);
        assert_eq!(s.count(20 * MBIT, 0, t), 2, "one miss is none");
        s.miss(t);
        assert_eq!(s.count(20 * MBIT, 0, t), 1);
    }

    fn add(v: &mut VodAhead, next: [i64; 2]) -> Arc<Slot> {
        let slot = Arc::new(Slot {
            st: Mutex::new(Coming { blocks: VecDeque::new(), done: None, last_byte: Instant::now() }),
            changed: Condvar::new(),
            dropped: AtomicBool::new(false),
            turn: AtomicBool::new(false),
            kept: v.kept.clone(),
        });
        v.fetches.push_back(Fetch { next: next.to_vec(), bytes: 10, answer: Some(Answer { slot: slot.clone(), block: Vec::new(), at: 0 }) });
        slot
    }

    #[test]
    fn an_answer_is_read_while_it_comes_and_frees_its_room() {
        let mut v = VodAhead { max_bytes: 100, forced: 4, ..Default::default() };
        let s = add(&mut v, [3, 2]);
        assert!(s.push(&[1; 60]) && s.has_room(100));
        assert!(s.push(&[2; 60]) && !s.has_room(100) && !v.wants_more(1, 0, 10, true));
        assert!(v.take(&[2, 2]).is_none() && v.last() == Some(&[3, 2]), "kept: the stream isn't there yet");
        let mut a = v.take(&[3, 2]).unwrap();
        assert!(s.has_room(100), "its turn");
        let to = s.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            to.push(&[3; 5]);
            to.st.lock().unwrap().done = Some(Ok(()));
            to.changed.notify_all();
        });
        let mut got = Vec::new();
        a.read_to_end(&mut got).unwrap();
        t.join().unwrap();
        assert_eq!((got.len(), got[0], got[119], got[124]), (125, 1, 2, 3));
        assert_eq!(v.kept.load(Relaxed), 0);
    }

    #[test]
    fn answers_the_stream_is_past_are_dropped() {
        let mut v = VodAhead { forced: 3, ..Default::default() };
        let (old, good) = (add(&mut v, [3, 2]), add(&mut v, [5, 3]));
        old.push(&[0; 50]);
        assert!(!v.wants_more(1, 0, 10, true) && v.wants_more(1, 0, 10, false));
        assert!(v.take(&[5, 3]).is_some());
        assert!(old.dropped.load(Relaxed) && !old.push(&[0; 9]) && v.kept.load(Relaxed) == 0);
        assert!(good.dropped.load(Relaxed), "read, or given up");
        let stuck = add(&mut v, [7, 4]);
        add(&mut v, [9, 5]);
        stuck.st.lock().unwrap().last_byte -= STUCK;
        v.server_left();
        assert_eq!(v.fetches.len(), 1);
    }
}
