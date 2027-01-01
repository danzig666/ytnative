//! Where access units come from: per-track lanes (bounded queues of framed units) filled by
//! fetcher threads, either from direct-URL ranged downloads (sidx/Cues driven) or from SABR.
//!
//! Seeks are generations: the engine bumps [`SourceCtl::gen`] with a target; fetchers notice,
//! reposition (segment containing the target / `SabrStream::seek`), and push units tagged with the
//! new generation. For video they drop everything before the last keyframe at or before the
//! target, so the first unit of a generation is the keyframe the pipeline's `Seek` anchors on.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use yt_core::demux::framing::Framer;
use yt_core::demux::ranged::RangedTrack;
use yt_core::demux::{AccessUnit, Container, Demuxer, Kind, TrackInfo};

/// This TV's read-ahead: how far (content time), and the byte caps per lane.
fn limits() -> crate::feed_rules::ReadAhead {
    crate::feed_rules::ReadAhead::of(crate::device::webos3())
}

/// On a seek, audio starts this much before the target, so it covers the video keyframe at or
/// before the target (YouTube GOPs are at most ~5 s); the engine drops audio before that keyframe.
const AUDIO_SEEK_LEAD_NS: i64 = 5_000_000_000;

/// One framed access unit, ready for `Feed`.
pub struct Unit {
    pub pts_ns: i64,
    pub dur_ns: i64,
    pub key: bool,
    pub data: Vec<u8>,
}

#[derive(Default)]
struct LaneState {
    q: VecDeque<Unit>,
    gen: u64,
    bytes: usize,
    finished: bool,
    error: Option<String>,
    track: Option<TrackInfo>,
    /// Highest pushed pts + duration in this generation.
    end_ns: i64,
}

impl LaneState {
    /// Under `max_bytes`, and empty or less than [`limits`]' time ahead of the playhead.
    fn has_room(&self, ctl: &SourceCtl, max_bytes: usize) -> bool {
        let ahead = self.end_ns - ctl.playhead_ns.load(Relaxed);
        self.bytes < max_bytes && (self.q.is_empty() || ahead < limits().ns)
    }
}

/// A lane's fill level, for the SABR fetcher that feeds two lanes from one stream.
#[derive(Clone, Copy)]
struct Fill {
    room: bool,
    empty: bool,
    under_ceiling: bool,
}

/// Whether the SABR fetcher may ask for more: both lanes have room, or one ran empty while the
/// other is full (uneven delivery; waiting would stall playback for good, as the full lane only
/// drains while both play), as long as the full one is under its hard ceiling.
fn sabr_may_poll(v: Fill, a: Option<Fill>) -> bool {
    let Some(a) = a else { return v.room };
    (v.room && a.room) || (v.empty && a.under_ceiling) || (a.empty && v.under_ceiling)
}

#[derive(Default)]
pub struct Lane {
    st: Mutex<LaneState>,
    cv: Condvar,
}

impl Lane {
    pub fn new() -> Arc<Lane> {
        Arc::new(Lane::default())
    }

    /// The lane state. A fetcher that panicked while holding the lock must not take the engine
    /// down with it, so a poisoned lock is used as it is.
    fn state(&self) -> std::sync::MutexGuard<'_, LaneState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Fetcher side: false when `gen` is stale (unit dropped).
    fn push(&self, gen: u64, u: Unit) -> bool {
        let mut s = self.state();
        if s.gen != gen {
            return false;
        }
        s.bytes += u.data.len();
        s.end_ns = s.end_ns.max(u.pts_ns + u.dur_ns);
        s.q.push_back(u);
        self.cv.notify_all();
        true
    }

    pub fn pop(&self) -> Option<Unit> {
        let mut s = self.state();
        let u = s.q.pop_front()?;
        s.bytes -= u.data.len();
        self.cv.notify_all();
        Some(u)
    }

    pub fn peek_pts(&self) -> Option<i64> {
        self.state().q.front().map(|u| u.pts_ns)
    }

    /// Engine side, on a seek: drop everything and expect generation `gen`. Must be called
    /// before the generation is published in [`SourceCtl::gen`].
    pub fn reset(&self, gen: u64) {
        let mut s = self.state();
        s.q.clear();
        s.bytes = 0;
        s.gen = gen;
        s.finished = false;
        s.end_ns = 0;
        self.cv.notify_all();
    }

    fn set_track(&self, t: TrackInfo) {
        self.state().track = Some(t);
        self.cv.notify_all();
    }

    pub fn track(&self) -> Option<TrackInfo> {
        self.state().track.clone()
    }

    fn finish(&self, gen: u64) {
        let mut s = self.state();
        if s.gen == gen {
            s.finished = true;
        }
        self.cv.notify_all();
    }

    pub fn fail(&self, e: String) {
        let mut s = self.state();
        s.error.get_or_insert(e);
        self.cv.notify_all();
    }

    pub fn error(&self) -> Option<String> {
        self.state().error.clone()
    }

    /// All units of the current generation were delivered and consumed.
    pub fn drained(&self) -> bool {
        let s = self.state();
        s.finished && s.q.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.state().q.is_empty()
    }

    /// For the log: bytes held, and how far (content time) the pushed units reach.
    pub fn stats(&self) -> (usize, i64) {
        let s = self.state();
        (s.bytes, s.end_ns)
    }

    /// Fetcher side: true when there is room; otherwise blocks (≤ 200 ms) and returns false.
    fn wait_room(&self, ctl: &SourceCtl, max_bytes: usize) -> bool {
        let s = self.state();
        if s.has_room(ctl, max_bytes) {
            return true;
        }
        // A poisoned lock is used as it is (see `state`).
        let _ = self.cv.wait_timeout(s, Duration::from_millis(200));
        false
    }

    /// Fetcher side, without blocking: how full the lane is.
    fn fill(&self, ctl: &SourceCtl, max_bytes: usize, hard_max_bytes: usize) -> Fill {
        let s = self.state();
        Fill { room: s.has_room(ctl, max_bytes), empty: s.q.is_empty(), under_ceiling: s.bytes < hard_max_bytes }
    }

    pub fn wake(&self) {
        self.cv.notify_all();
    }
}

/// Shared between the engine and the fetchers.
#[derive(Default)]
pub struct SourceCtl {
    pub stop: AtomicBool,
    pub gen: AtomicU64,
    /// Content-time target of the current generation (ns).
    pub target_ns: AtomicI64,
    /// Content-time playhead (ns), for read-ahead and SABR pacing.
    pub playhead_ns: AtomicI64,
    /// The video download speed (bits per second, 0: not measured yet), for "Video details".
    pub speed_bps: AtomicU64,
    /// A live video segment ran into its request's time limit halfway.
    pub body_timed_out: AtomicBool,
}

/// The newest published moment of a live stream (ns on its timeline), and when that was learnt:
/// only segment answers tell it, and none come while a paused stream's lane is full.
#[derive(Default)]
pub struct LiveEdge(Mutex<(i64, Option<Instant>, u64)>);

impl LiveEdge {
    /// Known longer than this: the stream has gone on since.
    const FRESH: Duration = Duration::from_secs(10);

    /// The head segment is `seq`, at `ns`.
    pub fn bump(&self, seq: u64, ns: i64) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if ns >= g.0 {
            *g = (ns, Some(Instant::now()), seq);
        }
    }

    /// The head segment as last told: its number and stream time.
    pub fn head(&self) -> (u64, i64) {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        (g.2, g.0)
    }

    /// Where it is now: as last told, or that much further when it was told a while ago.
    pub fn now(&self) -> i64 {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let since = g.1.map_or(Duration::ZERO, |t| t.elapsed());
        g.0 + if since > Self::FRESH { since.as_nanos() as i64 } else { 0 }
    }
}

impl SourceCtl {
    fn current(&self) -> (u64, i64) {
        (self.gen.load(Acquire), self.target_ns.load(Acquire))
    }

    /// A video segment of `bytes` took `ms` to download.
    fn note_speed(&self, bytes: u64, ms: u64) {
        let prev = Some(self.speed_bps.load(Relaxed)).filter(|s| *s > 0);
        if let Some(s) = crate::video_details::blend_speed(prev, bytes, ms) {
            self.speed_bps.store(s, Relaxed);
        }
    }

    /// The measured video download speed (bits per second), if any.
    pub fn speed(&self) -> Option<u64> {
        Some(self.speed_bps.load(Relaxed)).filter(|s| *s > 0)
    }
}

/// Trims the first batch of a generation: video starts at the last keyframe ≤ target.
struct Trim {
    target: Option<i64>,
}

impl Trim {
    fn apply(&mut self, kind: Kind, units: Vec<Unit>) -> Vec<Unit> {
        let Some(t) = self.target else { return units };
        if kind != Kind::Video {
            self.target = None;
            return units;
        }
        // Keep looking until a keyframe appears.
        let Some(first_key) = units.iter().position(|u| u.key) else { return Vec::new() };
        let start = units.iter().enumerate().filter(|(_, u)| u.key && u.pts_ns <= t).map(|(i, _)| i).last().unwrap_or(first_key);
        self.target = None;
        units.into_iter().skip(start).collect()
    }
}

fn frame_all(framer: &Framer, aus: Vec<AccessUnit>) -> Vec<Unit> {
    aus.into_iter()
        .map(|a| Unit { pts_ns: a.pts_ns, dur_ns: a.duration_ns, key: a.keyframe, data: framer.frame(&a) })
        .collect()
}

/// Resolves the playing video again (fresh stream URLs) when the old ones are refused.
pub type Refresh = Arc<dyn Fn() -> Option<yt_core::streams::Resolved> + Send + Sync>;

/// Wraps `f` so the video and audio fetchers share one re-resolve: a result younger than a minute
/// is handed out again instead of resolving twice.
pub fn refresher(f: impl Fn() -> Option<yt_core::streams::Resolved> + Send + Sync + 'static) -> Refresh {
    let last: Mutex<Option<(std::time::Instant, yt_core::streams::Resolved)>> = Mutex::new(None);
    Arc::new(move || {
        let mut g = last.lock().unwrap();
        if let Some((t, r)) = &*g {
            if t.elapsed() < Duration::from_secs(60) {
                return Some(r.clone());
            }
        }
        let r = f()?;
        *g = Some((std::time::Instant::now(), r.clone()));
        Some(r)
    })
}

/// The URL was refused or has expired (googlevideo answers 403; 410 for a gone URL).
fn url_refused(e: &str) -> bool {
    e.contains("HTTP 403") || e.contains("HTTP 410")
}

/// Points `track` at a freshly resolved URL for the same itag (in the same audio track: dubbed
/// tracks repeat the original's itags). False when that is not possible.
fn renew_url(track: &mut RangedTrack, audio_track: Option<&str>, refresh: &Option<Refresh>) -> bool {
    let Some(refresh) = refresh else { return false };
    let Some(r) = refresh() else { return false };
    let Some(f) = yt_core::sabr::formats::by_itag_of_track(&r.adaptive, track.itag, audio_track) else {
        crate::log(&format!("feed: itag {} is gone after re-resolving", track.itag));
        return false;
    };
    let Some(url) = f["url"].as_str() else { return false };
    track.url = yt_core::gvhosts::avoiding_failed(url);
    track.user_agent = r.client.user_agent().to_string();
    crate::log(&format!("feed: itag {}: continuing with a fresh URL", track.itag));
    true
}

/// A track whose server didn't answer moves to the second host its URL names, and the server's
/// network is skipped for a while (SmartTube 2026-12-20). Twice at most.
fn move_host(track: &mut yt_core::demux::ranged::RangedTrack, e: &anyhow::Error, moves: &mut u32) -> bool {
    if !yt_core::gvhosts::is_unanswered(e) {
        return false;
    }
    yt_core::gvhosts::mark_failed(&track.url);
    let Some(f) = yt_core::gvhosts::fallback_url(&track.url).filter(|f| *moves < 2 && !yt_core::gvhosts::is_failed(f)) else { return false };
    *moves += 1;
    track.url = f;
    crate::log(&format!("feed: itag {}: no answer from the media server, moving to its second host", track.itag));
    true
}

/// The fetchers' HTTP client. A server that hasn't connected in 5 s is taken for one that
/// doesn't answer (others connect in a fraction of a second), and the fetch moves to another host.
fn ranged_client() -> reqwest::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder().connect_timeout(Duration::from_secs(5)).timeout(Duration::from_secs(20)).build()
}

/// Failed fetches in a row after which a ranged fetcher gives up.
const MAX_FAILURES: u64 = 5;

/// Counts a failed fetch: true when the fetcher is to give up. While the lane still holds media
/// the last tries are not used up, so a short network outage plays through on what is buffered
/// (the fetcher ended for good after some 10 s, and the video with it, 30 s of it at hand).
fn gives_up(lane: &Lane, failures: &mut u64) -> bool {
    *failures += 1;
    if !lane.is_empty() {
        *failures = (*failures).min(MAX_FAILURES - 1);
    }
    *failures >= MAX_FAILURES
}

/// The wait before the next try, longer each time; a stop or a seek ends it.
fn retry_wait(failures: u64, abort: &dyn Fn() -> bool) {
    let until = Instant::now() + Duration::from_millis(500 * failures);
    while Instant::now() < until && !abort() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Ranged fetcher for one direct-URL format.
pub fn run_ranged(fmt: serde_json::Value, ua: String, lane: Arc<Lane>, ctl: Arc<SourceCtl>, kind: Kind, refresh: Option<Refresh>) {
    let http = match ranged_client() {
        Ok(h) => h,
        Err(e) => return lane.fail(format!("http: {e}")),
    };
    let audio_track = fmt["audioTrack"]["id"].as_str();
    let opened = RangedTrack::open(http.clone(), &fmt, &ua).or_else(|e| {
        // Refused before the first byte: the fresh URLs a refused segment would get, once.
        if !url_refused(&format!("{e:#}")) {
            return Err(e);
        }
        crate::log(&format!("feed: open itag {}: {e:#}; resolving again", fmt["itag"]));
        let Some(r) = refresh.as_ref().and_then(|f| f()) else { return Err(e) };
        match yt_core::sabr::formats::by_itag_of_track(&r.adaptive, fmt["itag"].as_i64().unwrap_or(0) as i32, audio_track) {
            Some(f) => RangedTrack::open(http, f, r.client.user_agent()),
            None => Err(e),
        }
    });
    let mut track = match opened {
        Ok(t) => t,
        Err(e) => return lane.fail(format!("open itag {}: {e:#}", fmt["itag"])),
    };
    let info = track.track().clone();
    let framer = match Framer::new(&info) {
        Ok(f) => f,
        Err(e) => return lane.fail(format!("{e:#}")),
    };
    lane.set_track(info);
    // Fresh connections every few MB: YouTube paces a connection to about the video's average
    // bitrate after its first tens of MB, too slow for the busy parts of a 4K60 HDR video
    // (measured: 20-30 Mbit/s on a kept connection, 280 Mbit/s on a new one; a 30 MB segment
    // on one new connection still slowed down halfway).
    track.set_fresh_connections(ranged_client);
    let max_bytes = if kind == Kind::Video { limits().video_bytes } else { limits().audio_bytes };
    let lead = if kind == Kind::Audio { AUDIO_SEEK_LEAD_NS } else { 0 };
    let (mut gen, target) = ctl.current();
    let mut seg = track.segment_at(target - lead);
    let mut trim = Trim { target: Some(target) };
    let mut failures = 0;
    let mut renewals = 0;
    let mut moves = 0;
    // Units of `seg` already in the lane: a retry after a broken download skips them.
    let mut skip = 0usize;
    let tag = if kind == Kind::Video { "video" } else { "audio" };
    while !ctl.stop.load(Relaxed) {
        let (g, t) = ctl.current();
        if g != gen {
            gen = g;
            seg = track.segment_at(t - lead);
            trim = Trim { target: Some(t) };
            skip = 0;
        }
        if seg >= track.segments.len() {
            lane.finish(gen);
            let _ = lane.wait_room(&ctl, 0);
            continue;
        }
        if !lane.wait_room(&ctl, max_bytes) {
            continue;
        }
        let fetch_start = Instant::now();
        // Give up between two ranges when the session stops or a seek starts a new generation.
        let abort = || ctl.stop.load(Relaxed) || ctl.gen.load(Acquire) != gen;
        if trim.target.is_none() {
            // Units go to the lane as they arrive: playback can use the start of a big segment
            // while the rest still downloads, instead of waiting for all of it.
            let mut seen = 0usize;
            let r = track.fetch_segment_streaming(seg, &abort, &mut |au| {
                seen += 1;
                if seen <= skip {
                    return Ok(());
                }
                let u = Unit { pts_ns: au.pts_ns, dur_ns: au.duration_ns, key: au.keyframe, data: framer.frame(&au) };
                if !lane.push(gen, u) {
                    return Err(yt_core::demux::ranged::Aborted.into());
                }
                Ok(())
            });
            match r {
                Ok(()) => {
                    // Only a slow segment is logged (the log has no size cap): one taking more
                    // than half its playing time to arrive.
                    let ms = fetch_start.elapsed().as_millis().max(1);
                    let s = track.segments[seg];
                    if kind == Kind::Video && skip == 0 {
                        ctl.note_speed(s.size, ms as u64);
                    }
                    if ms as i64 * 2_000_000 > s.duration_ns {
                        let (held, reach) = lane.stats();
                        crate::log(&format!(
                            "feed: slow {tag} segment {seg}: {:.1} MB for {} ms of video in {ms} ms ({:.0} Mbit/s); lane {:.1} MB up to {} ms, playhead {} ms",
                            s.size as f64 / 1048576.0,
                            s.duration_ns / 1_000_000,
                            s.size as f64 * 8.0 / 1000.0 / ms as f64,
                            held as f64 / 1048576.0,
                            reach / 1_000_000,
                            ctl.playhead_ns.load(Relaxed) / 1_000_000
                        ));
                    }
                    failures = 0;
                    renewals = 0;
                    skip = 0;
                    seg += 1;
                }
                Err(e) if e.is::<yt_core::demux::ranged::Aborted>() => {}
                Err(e) => {
                    skip = skip.max(seen);
                    crate::log(&format!("feed: itag {} segment {seg}: {e:#}", track.itag));
                    if move_host(&mut track, &e, &mut moves) {
                        continue;
                    }
                    if url_refused(&format!("{e:#}")) && renewals < 3 {
                        renewals += 1;
                        if renew_url(&mut track, audio_track, &refresh) {
                            continue;
                        }
                    }
                    if gives_up(&lane, &mut failures) {
                        return lane.fail(format!("itag {}: {e:#}", track.itag));
                    }
                    retry_wait(failures, &abort);
                }
            }
            continue;
        }
        match track.fetch_segment_abortable(seg, &abort) {
            Err(e) if e.is::<yt_core::demux::ranged::Aborted>() => continue,
            Ok(aus) => {
                failures = 0;
                renewals = 0;
                if ctl.gen.load(Acquire) != gen {
                    continue;
                }
                if kind == Kind::Video {
                    ctl.note_speed(track.segments[seg].size, fetch_start.elapsed().as_millis() as u64);
                }
                for u in trim.apply(kind, frame_all(&framer, aus)) {
                    if !lane.push(gen, u) {
                        break;
                    }
                }
                seg += 1;
            }
            Err(e) => {
                crate::log(&format!("feed: itag {} segment {seg}: {e:#}", track.itag));
                if move_host(&mut track, &e, &mut moves) {
                    continue;
                }
                if url_refused(&format!("{e:#}")) && renewals < 3 {
                    renewals += 1;
                    if renew_url(&mut track, audio_track, &refresh) {
                        continue;
                    }
                }
                if gives_up(&lane, &mut failures) {
                    return lane.fail(format!("itag {}: {e:#}", track.itag));
                }
                retry_wait(failures, &abort);
            }
        }
    }
}

/// The SABR stream's URL is renewed this long before it expires, while the buffer plays on.
const SABR_RENEW_BEFORE: Duration = Duration::from_secs(5 * 60);
/// A server that wants another player response this soon after the last one isn't helped by them.
const SABR_SESSION_MIN: Duration = Duration::from_secs(60);
/// How long after a renewal the next one ahead of an expiry is tried.
const SABR_RENEW_AGAIN: Duration = Duration::from_secs(10 * 60);

/// Whether the SABR stream's URL is to be renewed ahead of its expiry (`now`, `expires`: seconds
/// since 1970; `since`: the last renewal, or the start).
fn sabr_renewal_due(now: u64, expires: Option<u64>, since: Duration) -> bool {
    expires.is_some_and(|e| now + SABR_RENEW_BEFORE.as_secs() >= e) && since >= SABR_RENEW_AGAIN
}

/// Waits `ms`, in short steps: a stop or a seek ends it.
fn wait_unless(ms: u64, abort: &dyn Fn() -> bool) {
    let until = Instant::now() + Duration::from_millis(ms);
    while !abort() {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

/// A new player response for the SABR stream, of the client it plays with: asked of that client
/// again, with the server's token; the TV client's (its URL has a challenge to solve, and it may
/// need the account) through `refresh`.
fn sabr_session(
    http: &reqwest::blocking::Client,
    tv: &yt_core::bootstrap::TvConfig,
    of: &yt_core::streams::Resolved,
    token: Option<&str>,
    refresh: &Option<Refresh>,
) -> anyhow::Result<serde_json::Value> {
    if yt_core::streams::from_tv_client(of) {
        let r = refresh.as_ref().and_then(|f| f()).ok_or_else(|| anyhow::anyhow!("could not resolve again"))?;
        anyhow::ensure!(yt_core::streams::from_tv_client(&r), "resolved again with another client");
        return Ok(r.raw);
    }
    yt_core::innertube::Api { http, cfg: tv }.player_again(of.client, &of.video_id, token)
}

/// SABR fetcher feeding both lanes.
#[allow(clippy::too_many_arguments)]
pub fn run_sabr(
    resolved: yt_core::streams::Resolved,
    tv: yt_core::bootstrap::TvConfig,
    itags: (i32, Option<i32>),
    audio_track: Option<String>,
    video: Arc<Lane>,
    audio: Arc<Lane>,
    ctl: Arc<SourceCtl>,
    refresh: Option<Refresh>,
) {
    use yt_core::sabr::{SabrFailure, SabrStream, Track};
    let fail = |e: String| {
        video.fail(e.clone());
        audio.fail(e);
    };
    let http = match reqwest::blocking::Client::builder().connect_timeout(Duration::from_secs(5)).timeout(Duration::from_secs(30)).build() {
        Ok(h) => h,
        Err(e) => return fail(format!("http: {e}")),
    };
    let mut s = match SabrStream::from_resolved(http.clone(), &resolved, &tv, Some(itags.0), itags.1, audio_track.as_deref()) {
        Ok(s) => s,
        Err(e) => return fail(format!("SABR: {e:#}")),
    };
    s.set_ahead_limits(limits().video_bytes / 2, limits().ns / 1_000_000);
    let (mut gen, target) = ctl.current();
    if target > 0 {
        s.seek(target / 1_000_000);
    }
    let mut trims = [Trim { target: Some(target) }, Trim { target: Some(target) }];
    let mut demux: [Option<(Box<dyn Demuxer>, Framer)>; 2] = [None, None];
    let mut failures = 0;
    // When the session was last renewed for the server's asking, and for its expiry.
    let mut swapped: Option<Instant> = None;
    let mut with_token = false;
    let mut renewed = Instant::now();
    let mut ended: Option<String> = None;
    while !ctl.stop.load(Relaxed) {
        let (g, t) = ctl.current();
        if g != gen {
            gen = g;
            failures = 0;
            ended = None;
            s.seek(t / 1_000_000);
            trims = [Trim { target: Some(t) }, Trim { target: Some(t) }];
        }
        if s.is_finished() {
            video.finish(gen);
            audio.finish(gen);
            let _ = video.wait_room(&ctl, 0);
            continue;
        }
        let abort = || ctl.stop.load(Relaxed) || ctl.gen.load(Acquire) != gen;
        if let Some(e) = &ended {
            // No more to come: what is buffered plays out first (a seek back tries again).
            if video.is_empty() || (itags.1.is_some() && audio.is_empty()) {
                return fail(e.clone());
            }
            wait_unless(200, &abort);
            continue;
        }
        let vf = video.fill(&ctl, limits().video_bytes, limits().video_hard());
        let af = itags.1.is_some().then(|| audio.fill(&ctl, limits().audio_bytes, limits().audio_hard()));
        if !sabr_may_poll(vf, af) {
            let _ = if !vf.room { video.wait_room(&ctl, limits().video_bytes) } else { audio.wait_room(&ctl, limits().audio_bytes) };
            continue;
        }
        // The server's pause between answers, here rather than in the poll: a seek ends it.
        let pause = s.take_backoff_ms();
        if pause > 0 {
            wait_unless(pause, &abort);
            continue;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        if sabr_renewal_due(now, s.expires_at(), renewed.elapsed()) {
            renewed = Instant::now();
            match sabr_session(&http, &tv, &resolved, None, &refresh).and_then(|pr| s.swap_session(&pr)) {
                Ok(()) => crate::log("feed: SABR: renewed before its expiry"),
                Err(e) => crate::log(&format!("feed: SABR: not renewed before its expiry: {e:#}")),
            }
            continue;
        }
        if s.take_renewal_wish() {
            // The media crawls on every host of this session: another one may name others.
            match sabr_session(&http, &tv, &resolved, None, &refresh).and_then(|pr| s.swap_session(&pr)) {
                Ok(()) => {
                    crate::log("feed: SABR: slow media servers, going on with a new session");
                    renewed = Instant::now();
                }
                Err(e) => crate::log(&format!("feed: SABR: slow media servers and no new session: {e:#}")),
            }
            continue;
        }
        s.set_player_time(Some(ctl.playhead_ns.load(Relaxed).max(0) / 1_000_000));
        let segs = match s.poll_segments() {
            Ok(v) => {
                failures = 0;
                v
            }
            Err(e) => {
                crate::log(&format!("feed: SABR poll: {e:#}"));
                let known = e.downcast_ref::<SabrFailure>();
                if known.is_some_and(|k| k.is_final() || matches!(k, SabrFailure::NoProgress)) {
                    ended = Some(format!("{e:#}"));
                    continue;
                }
                if let Some(k) = known.filter(|k| k.wants_session()) {
                    // The server asked for a new player response, or refused what the last one
                    // gave: the stream goes on with a new one, the buffer playing meanwhile. Asked
                    // for without the server's token first: SmartTube's sessions fetched with it
                    // were refused at their first request each time (031e66a0).
                    let soon = swapped.is_some_and(|t| t.elapsed() < SABR_SESSION_MIN);
                    let token = k.reload_token().filter(|_| soon && !with_token);
                    with_token = token.is_some();
                    // Before any media came, no session gives this client the video.
                    let never = matches!(k, SabrFailure::ReloadPlayerResponse { .. }) && !s.has_media();
                    if never || (soon && token.is_none()) {
                        ended = Some(format!("{e:#}"));
                        continue;
                    }
                    match sabr_session(&http, &tv, &resolved, token, &refresh).and_then(|pr| s.swap_session(&pr)) {
                        Ok(()) => {
                            crate::log("feed: SABR: going on with a new player response");
                            swapped = Some(Instant::now());
                            renewed = Instant::now();
                            continue;
                        }
                        Err(e) => crate::log(&format!("feed: SABR: no new player response: {e:#}")),
                    }
                }
                if gives_up(&video, &mut failures) {
                    return fail(format!("{e:#}"));
                }
                retry_wait(failures, &abort);
                continue;
            }
        };
        if ctl.gen.load(Acquire) != gen {
            continue;
        }
        for seg in segs {
            let (i, lane, kind) = match seg.track {
                Track::Video => (0, &video, Kind::Video),
                Track::Audio => (1, &audio, Kind::Audio),
            };
            if seg.is_init {
                let Some(c) = Container::sniff(&seg.data) else { continue };
                let mut d = c.demuxer();
                if let Err(e) = d.push(&seg.data) {
                    return fail(format!("SABR init: {e:#}"));
                }
                let Some(info) = d.tracks().first().cloned() else { return fail("SABR init without tracks".into()) };
                match Framer::new(&info) {
                    Ok(f) => demux[i] = Some((d, f)),
                    Err(e) => return fail(format!("{e:#}")),
                }
                lane.set_track(info);
                continue;
            }
            let Some((d, f)) = demux[i].as_mut() else { continue };
            if let Err(e) = d.push(&seg.data) {
                crate::log(&format!("feed: SABR segment {}: {e:#}", seg.sequence));
                continue;
            }
            let aus: Vec<AccessUnit> = std::iter::from_fn(|| d.pop()).collect();
            for u in trims[i].apply(kind, frame_all(f, aus)) {
                if !lane.push(gen, u) {
                    break;
                }
            }
        }
    }
}

/// How far behind the newest segment live playback starts (YouTube's own players sit ~2-3
/// segments back; less risks stalling on a segment that is not published yet).
pub const LIVE_DELAY_NS: i64 = 12_000_000_000;

pub use yt_core::streams::live_head;

/// Live fetcher for one direct-URL format: every `&sq=N` segment is a complete file (fMP4
/// `ftyp moov emsg moof mdat`, or WebM for VP9/Opus) on one continuous stream timeline, so each
/// gets its own demuxer.
/// A generation's target maps to a sequence number through the head (`x-head-seqnum` /
/// `x-head-time-millis`); the whole DVR window back to sequence 0 is addressable. `edge` gets the
/// head's stream time for the HUD. `recording`: the stream has ended (an unprocessed recording),
/// so the segment after the head is the end, not one still to come.
pub fn run_live(fmt: serde_json::Value, ua: String, lane: Arc<Lane>, ctl: Arc<SourceCtl>, kind: Kind, edge: Arc<LiveEdge>, recording: bool) {
    let container = Container::from_mime(fmt["mimeType"].as_str().unwrap_or(""));
    let http = match reqwest::blocking::Client::builder().timeout(Duration::from_secs(20)).build() {
        Ok(h) => h,
        Err(e) => return lane.fail(format!("http: {e}")),
    };
    let Some(url) = fmt["url"].as_str().map(str::to_string) else { return lane.fail("live format without url".into()) };
    let itag = fmt["itag"].as_i64().unwrap_or(0);
    let seg_ns = yt_core::streams::live_segment_ms(&fmt) as i64 * 1_000_000;
    let (mut head, mut head_ns) = match live_head(&http, &url, &ua) {
        Ok(h) => h,
        Err(e) => return lane.fail(format!("itag {itag}: {e:#}")),
    };
    edge.bump(head, head_ns);
    let mut head_at = Instant::now();
    // Sequence whose span covers stream time `t` (the head segment ends at `head_ns`).
    let seq_for = |t: i64, head: u64, head_ns: i64| -> u64 {
        let back = ((head_ns - t).max(0) + seg_ns - 1) / seg_ns;
        head.saturating_sub(back as u64)
    };
    let lead = if kind == Kind::Audio { AUDIO_SEEK_LEAD_NS } else { 0 };
    let (mut gen, target) = ctl.current();
    let mut seq = seq_for(target - lead, head, head_ns);
    let mut trim = Trim { target: Some(target) };
    let mut framer: Option<(Framer, Vec<u8>)> = None;
    let mut failures = 0u32;
    // Consecutive answers with an HTTP error status other than "not published yet".
    let mut http_failures = 0u32;
    let mut idle_since: Option<std::time::Instant> = None;
    // The stream was treated as ended for this generation: no more requests until a seek.
    let mut ended = false;
    while !ctl.stop.load(Relaxed) {
        let (g, t) = ctl.current();
        if g != gen {
            gen = g;
            // After a long pause the head known here is that old: a seek towards live would land
            // that far behind it.
            if !recording && head_at.elapsed() > LiveEdge::FRESH {
                match live_head(&http, &url, &ua) {
                    Ok((h, ns)) => {
                        (head, head_ns) = (head.max(h), head_ns.max(ns));
                        edge.bump(head, head_ns);
                        head_at = Instant::now();
                    }
                    Err(e) => crate::log(&format!("feed: live itag {itag}: head: {e:#}")),
                }
            }
            seq = seq_for(t - lead, head, head_ns);
            trim = Trim { target: Some(t) };
            ended = false;
        }
        if ended {
            let _ = lane.wait_room(&ctl, 0);
            continue;
        }
        if !lane.wait_room(&ctl, if kind == Kind::Video { limits().video_bytes } else { limits().audio_bytes }) {
            continue;
        }
        let r = http.get(format!("{url}&sq={seq}")).header("user-agent", &ua).send();
        let resp = match r {
            Ok(r) => r,
            Err(e) => {
                failures += 1;
                crate::log(&format!("feed: live itag {itag} sq {seq}: {e}"));
                if failures >= 8 && lane.is_empty() {
                    return lane.fail(format!("live itag {itag}: {e}"));
                }
                std::thread::sleep(Duration::from_millis(500 * failures.min(8) as u64));
                continue;
            }
        };
        let hv = |k: &str| resp.headers().get(k).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<i64>().ok());
        if let (Some(s), Some(ms)) = (hv("x-head-seqnum"), hv("x-head-time-millis")) {
            if s as u64 > head {
                idle_since = None;
            }
            head = head.max(s as u64);
            head_ns = head_ns.max(ms * 1_000_000);
            edge.bump(head, head_ns);
            head_at = Instant::now();
        }
        let status = resp.status();
        let code = status.as_u16();
        if !status.is_success() && !matches!(code, 404 | 204) {
            // A refused or expired URL (403/410) or a server error: these do not heal by waiting
            // for the head, so they count as failures (generously, as the server may recover).
            http_failures += 1;
            let limit = if matches!(code, 403 | 410) { 10 } else { 60 };
            if http_failures >= limit {
                return lane.fail(format!("live itag {itag} sq {seq}: HTTP {status}"));
            }
        } else if status.is_success() && code != 204 {
            http_failures = 0;
        }
        if !status.is_success() || code == 204 {
            // Not published yet (ahead of the head), or the stream ended.
            let since = *idle_since.get_or_insert_with(std::time::Instant::now);
            if seq > head && (recording || since.elapsed() > Duration::from_secs(60)) {
                crate::log(&format!("feed: live itag {itag}: no new segment for 60 s, treating as ended"));
                lane.finish(gen);
                ended = true;
                continue;
            }
            if seq + 3 < head && status.as_u16() == 404 {
                // Fell out of the DVR window: jump forward.
                seq += 1;
                continue;
            }
            std::thread::sleep(Duration::from_millis(1000));
            continue;
        }
        let body = match resp.bytes() {
            Ok(b) => b,
            Err(e) => {
                failures += 1;
                crate::log(&format!("feed: live itag {itag} sq {seq} body: {e}"));
                if e.is_timeout() && kind == Kind::Video {
                    ctl.body_timed_out.store(true, Relaxed);
                }
                if failures >= 8 && lane.is_empty() {
                    return lane.fail(format!("live itag {itag}: {e}"));
                }
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        failures = 0;
        if body.is_empty() {
            // Past the end of a stream that has ended, YouTube answers "200 OK" with nothing
            // (2026-12-17): the same as "not published yet", not a segment to step over.
            let since = *idle_since.get_or_insert_with(std::time::Instant::now);
            if seq > head && (recording || since.elapsed() > Duration::from_secs(60)) {
                crate::log(&format!("feed: live itag {itag}: only empty answers for 60 s, treating as ended"));
                lane.finish(gen);
                ended = true;
                continue;
            }
            std::thread::sleep(Duration::from_millis(1000));
            continue;
        }
        // Each segment is a whole file: fMP4 for H.264/AV1/AAC, WebM for VP9/Opus (the TV
        // client offers those for live too).
        let mut d = Container::sniff(&body).unwrap_or(container).demuxer();
        if let Err(e) = d.push(&body) {
            crate::log(&format!("feed: live itag {itag} sq {seq}: {e:#}"));
            seq += 1;
            continue;
        }
        // The decoder's settings may change midway (a broadcaster starting over): each segment
        // brings its own.
        let changed = |f: &(Framer, Vec<u8>)| d.tracks().first().is_some_and(|t| t.config != f.1);
        if framer.as_ref().is_none_or(changed) {
            let Some(info) = d.tracks().first().cloned() else {
                crate::log(&format!("feed: live itag {itag} sq {seq}: no track in the segment ({} bytes)", body.len()));
                seq += 1;
                continue;
            };
            match Framer::new(&info) {
                Ok(f) => {
                    let first = framer.is_none();
                    framer = Some((f, info.config.clone()));
                    if !first {
                        crate::log(&format!("feed: live itag {itag} sq {seq}: new decoder settings"));
                    }
                }
                Err(e) => return lane.fail(format!("{e:#}")),
            }
            lane.set_track(info);
        }
        let mut aus = Vec::new();
        while let Some(a) = d.pop() {
            aus.push(a);
        }
        if ctl.gen.load(Acquire) != gen {
            continue;
        }
        for u in trim.apply(kind, frame_all(&framer.as_ref().unwrap().0, aus)) {
            if !lane.push(gen, u) {
                break;
            }
        }
        seq += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: Fill = Fill { room: false, empty: false, under_ceiling: true };
    const EMPTY: Fill = Fill { room: true, empty: true, under_ceiling: true };
    const SOME: Fill = Fill { room: true, empty: false, under_ceiling: true };

    #[test]
    fn a_fetcher_gives_up_only_with_nothing_left_to_play() {
        let lane = Lane::default();
        lane.reset(1);
        assert!(lane.push(1, Unit { pts_ns: 0, dur_ns: 1, key: true, data: vec![0; 4].into() }));
        let mut n = 0;
        for _ in 0..20 {
            assert!(!gives_up(&lane, &mut n), "media at hand: it keeps trying");
        }
        lane.pop();
        assert!(gives_up(&lane, &mut n), "played out");
        let mut n = 0;
        assert_eq!((0..5).filter(|_| gives_up(&lane, &mut n)).count(), 1, "empty from the start: the fifth failure");
    }

    #[test]
    fn sabr_is_renewed_ahead_of_its_expiry_and_not_over_and_over() {
        let long = Duration::from_secs(3600);
        assert!(!sabr_renewal_due(1000, None, long));
        assert!(!sabr_renewal_due(1000, Some(1301), long));
        assert!(sabr_renewal_due(1000, Some(1300), long));
        assert!(sabr_renewal_due(1000, Some(900), long));
        assert!(!sabr_renewal_due(1000, Some(1300), Duration::from_secs(599)), "just renewed, and as short-lived");
    }

    #[test]
    fn a_wait_ends_with_a_seek() {
        let t = Instant::now();
        wait_unless(60_000, &|| t.elapsed() > Duration::from_millis(60));
        assert!(t.elapsed() < Duration::from_secs(5));
        let t = Instant::now();
        wait_unless(120, &|| false);
        assert!(t.elapsed() >= Duration::from_millis(120));
    }

    /// Plays a video through SABR into the lanes against real YouTube, the playhead moving at ten
    /// times the speed, with two seeks: `cargo test -p ytnative-app live_sabr -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_sabr_lanes() {
        use yt_core::innertube::{Api, Client};
        let http = reqwest::blocking::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
        let tv = yt_core::bootstrap::fetch(&http).unwrap();
        let api = Api { http: &http, cfg: &tv };
        let id = "aqz-KE-bpKQ";
        let mut r = yt_core::streams::resolve(&api, id, None).unwrap();
        r.client = Client::VisionOs;
        r.raw = api.player(Client::VisionOs, id, None).unwrap();
        let (video, audio, ctl) = (Lane::new(), Lane::new(), Arc::new(SourceCtl::default()));
        let (v, a, c) = (video.clone(), audio.clone(), ctl.clone());
        let th = std::thread::spawn(move || run_sabr(r, tv, (298, Some(140)), None, v, a, c, None));
        for (gen, from_s, to_s) in [(1u64, 0i64, 30i64), (2, 40, 50), (3, 5, 90)] {
            let t0 = Instant::now();
            ctl.target_ns.store(from_s * 1_000_000_000, Release);
            ctl.playhead_ns.store(from_s * 1_000_000_000, Relaxed);
            video.reset(gen);
            audio.reset(gen);
            ctl.gen.store(gen, Release);
            let (mut first, mut last, mut units) = (None, 0, 0);
            while last < to_s * 1_000_000_000 && t0.elapsed() < Duration::from_secs(40) {
                let edge = ctl.playhead_ns.load(Relaxed) + 1_000_000_000;
                for l in [&audio, &video] {
                    while l.peek_pts().is_some_and(|p| p <= edge) {
                        let u = l.pop().unwrap();
                        first.get_or_insert((u.pts_ns / 1_000_000, t0.elapsed()));
                        last = last.max(u.pts_ns);
                        units += 1;
                    }
                }
                if let Some(e) = video.error() {
                    println!("seek {from_s} s: played to {} s, then: {e}", last / 1_000_000_000);
                    break;
                }
                if !video.is_empty() && !audio.is_empty() {
                    ctl.playhead_ns.fetch_add(200_000_000, Relaxed);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            println!("seek {from_s} s: first unit (ms, after) {first:?}, {units} units to {} s in {:?}", last / 1_000_000_000, t0.elapsed());
            assert!(units > 0);
        }
        ctl.stop.store(true, Relaxed);
        th.join().unwrap();
    }

    #[test]
    fn sabr_polls_for_a_starved_lane_under_the_ceiling() {
        assert!(sabr_may_poll(SOME, Some(SOME)));
        assert!(sabr_may_poll(SOME, None));
        assert!(!sabr_may_poll(FULL, None));
        // One lane full, the other empty: keep polling.
        assert!(sabr_may_poll(FULL, Some(EMPTY)));
        assert!(sabr_may_poll(EMPTY, Some(FULL)));
        // ...but not past the full lane's hard ceiling.
        let at_ceiling = Fill { under_ceiling: false, ..FULL };
        assert!(!sabr_may_poll(at_ceiling, Some(EMPTY)));
        assert!(!sabr_may_poll(EMPTY, Some(at_ceiling)));
        // Full and not empty: wait.
        assert!(!sabr_may_poll(FULL, Some(SOME)));
        assert!(!sabr_may_poll(SOME, Some(FULL)));
    }
}
