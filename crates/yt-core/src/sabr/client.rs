//! Blocking SABR session: POSTs `VideoPlaybackAbrRequest`s to a `serverAbrStreamingUrl`, parses the
//! UMP response and hands back finished init/media segments for one video + one audio format.
//!
//! Protocol behaviour implemented here (all measured against real YouTube, see `sabr/mod.rs`):
//! - every request carries the `videoPlaybackUstreamerConfig` from the player response, the client
//!   info the player response was fetched with, the last playback cookie and any SABR contexts;
//! - `rn` (request number) is incremented per request;
//! - formats become "selected" once their FormatInitializationMetadata arrived; what we already hold
//!   is reported as BufferedRanges (with segment indices — time-only ranges are ignored);
//! - a response without media is pacing, not EOF: wait `backoff_time_ms` (or an own backoff) and ask
//!   again; end of stream = every track received its `end_segment_number`;
//! - SabrRedirect switches host, SabrContextUpdate/SendingPolicy are honoured, ReloadPlayerResponse
//!   and attestation demands surface as typed errors ([`SabrFailure`]);
//! - a new player response can be swapped into the running stream ([`SabrStream::swap_session`]):
//!   what is buffered stays, the next request goes on with the new URL and config;
//! - answers without media while little is buffered are not pacing: the stream ended short of its
//!   stated length, the server withholds it for an attestation, or it makes no progress.
//!
//! - a live stream's segments carry no length and it has no end: its answers name the newest segment
//!   ([`SabrStream::live_head`]), one without media at the head is waited out, and the next answers
//!   of short segments are asked for ahead ([`super::prefetch`]);
//! - an answer that comes slower than it plays is left for the URL's other host; when there is none,
//!   the caller is asked for a new session ([`SabrStream::take_renewal_wish`]);
//! - a host that doesn't answer, lacks the video or keeps breaking off is left for the other one,
//!   and that one for the first again a few times;
//! - the next answers of a video are asked for ahead while they come too slowly for it
//!   ([`super::vod_ahead`]).
//!
//! The server holds some streams: the first answer has no media and asks for a wait, counted from
//! then. A stream made and polled once ahead of its start only waits what is left of it
//! ([`SabrStream::take_backoff_ms`]).
//!
//! All but the first four follow SmartTube's SABR module (reviewed 2027-01-01 through 031e66a0).

use super::formats::{self, SabrFormat, Track};
use super::prefetch::{self, Prefetcher};
use super::proto::*;
use super::ump::{part, UmpParser};
use super::vod_ahead::{VodAhead, ANSWER_MS};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::time::{Duration, Instant};

/// A finished segment (`is_init` = the format's initialization segment: `ftyp+moov` / EBML header).
#[derive(Debug, Clone)]
pub struct Segment {
    pub track: Track,
    pub itag: i32,
    /// Media sequence number (1-based); 0 for init segments.
    pub sequence: i64,
    pub start_ms: i64,
    pub duration_ms: i64,
    pub data: Vec<u8>,
    pub is_init: bool,
}

/// Failures a caller may want to react to specifically (downcast from `anyhow::Error`).
#[derive(Debug, Clone)]
pub enum SabrFailure {
    /// The server wants a fresh `/player` response (pass `token` as `reloadPlaybackContext`).
    ReloadPlayerResponse { token: Option<String> },
    /// StreamProtectionStatus ATTESTATION_REQUIRED: a PO token is needed for this client/position.
    AttestationRequired,
    /// HTTP error status from the media server (403 = wrong client / missing PO token / expired URL).
    Http(u16),
    /// Attestation pending, and the server stopped sending media until it comes.
    AttestationPending,
    /// The answer is not a UMP stream (a web page, garbage).
    NotUmp(String),
    /// SabrError part.
    Server(String),
    /// Too many responses in a row without any media.
    NoProgress,
}

impl SabrFailure {
    /// A fresh `/player` response may help: the server asked for one, refused the URL (expired) or
    /// the config that came with it.
    pub fn wants_session(&self) -> bool {
        matches!(self, SabrFailure::ReloadPlayerResponse { .. } | SabrFailure::Http(401 | 403 | 410) | SabrFailure::Server(_))
    }

    /// The token to send with that `/player` request, if the server gave one.
    pub fn reload_token(&self) -> Option<&str> {
        match self {
            SabrFailure::ReloadPlayerResponse { token } => token.as_deref().filter(|t| !t.is_empty()),
            _ => None,
        }
    }

    /// Asking again gets the same answer: there is no PO token to give.
    pub fn is_final(&self) -> bool {
        matches!(self, SabrFailure::AttestationRequired | SabrFailure::AttestationPending)
    }
}

impl std::fmt::Display for SabrFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SabrFailure::ReloadPlayerResponse { .. } => write!(f, "SABR: server requested a player-response reload"),
            SabrFailure::AttestationRequired => write!(f, "SABR: attestation required (PO token)"),
            SabrFailure::AttestationPending => write!(f, "SABR: media withheld until attestation (PO token)"),
            SabrFailure::NotUmp(s) => write!(f, "SABR: not a media answer ({s})"),
            SabrFailure::Http(s) => write!(f, "SABR: HTTP {s}"),
            SabrFailure::Server(s) => write!(f, "SABR: server error {s}"),
            SabrFailure::NoProgress => write!(f, "SABR: no media progress"),
        }
    }
}
impl std::error::Error for SabrFailure {}

/// Everything needed to talk to one SABR endpoint.
#[derive(Debug, Clone)]
pub struct SabrConfig {
    pub url: String,
    pub ustreamer_config: Vec<u8>,
    pub client: ClientInfo,
    pub user_agent: String,
    pub po_token: Option<Vec<u8>>,
    /// Extra HTTP headers for the media POSTs (e.g. Origin/Referer).
    pub extra_headers: Vec<(String, String)>,
    pub video_id: String,
    pub duration_ms: u64,
    /// The segment length of a stream that is live now, `None` for a video.
    pub live_segment_ms: Option<u64>,
}

impl SabrConfig {
    /// Reads URL, ustreamer config, video id and duration from a `/player` response.
    pub fn from_player_response(pr: &Value, client: ClientInfo, user_agent: &str) -> Result<SabrConfig> {
        let url = pr["streamingData"]["serverAbrStreamingUrl"].as_str().context("no serverAbrStreamingUrl")?;
        let cfg = pr["playerConfig"]["mediaCommonConfig"]["mediaUstreamerRequestConfig"]["videoPlaybackUstreamerConfig"]
            .as_str()
            .context("no videoPlaybackUstreamerConfig")?;
        let ustreamer_config = base64_decode(cfg).context("bad videoPlaybackUstreamerConfig")?;
        let adaptive = pr["streamingData"]["adaptiveFormats"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        // Live now; an ended stream plays as a video.
        let live = pr["videoDetails"]["isLive"].as_bool() == Some(true);
        let live_segment_ms = live.then(|| crate::streams::live_segment_ms(adaptive.first().unwrap_or(&Value::Null)));
        let duration_ms = adaptive
            .iter()
            .filter_map(|f| f["approxDurationMs"].as_str()?.parse::<u64>().ok())
            .max()
            .or_else(|| pr["videoDetails"]["lengthSeconds"].as_str()?.parse::<u64>().ok().map(|s| s * 1000))
            .unwrap_or(0);
        Ok(SabrConfig {
            url: url.to_string(),
            ustreamer_config,
            client,
            user_agent: user_agent.to_string(),
            po_token: None,
            extra_headers: Vec::new(),
            video_id: pr["videoDetails"]["videoId"].as_str().unwrap_or("").to_string(),
            duration_ms: if live { 0 } else { duration_ms },
            live_segment_ms,
        })
    }
}

/// URL-safe or standard base64, padding optional.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b'\n' | b'\r' | b' ' => continue,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// A contiguous run of segments we hold for one format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    first_seq: i64,
    last_seq: i64,
    start_ms: i64,
    end_ms: i64,
}

#[derive(Debug, Clone)]
struct TrackState {
    fmt: SabrFormat,
    initialized: bool,
    end_segment: Option<i64>,
    end_time_ms: Option<i64>,
    init_data: Option<Vec<u8>>,
    runs: Vec<Run>,
    /// Each segment's end (ms) and size, the first one's first: its init segment says.
    index: Vec<(i64, u64)>,
}

impl TrackState {
    fn new(fmt: SabrFormat) -> Self {
        TrackState { fmt, initialized: false, end_segment: None, end_time_ms: None, init_data: None, runs: Vec::new(), index: Vec::new() }
    }

    fn has(&self, seq: i64) -> bool {
        self.runs.iter().any(|r| seq >= r.first_seq && seq <= r.last_seq)
    }

    fn add(&mut self, seq: i64, start_ms: i64, dur_ms: i64) {
        let end = start_ms + dur_ms;
        if let Some(r) = self.runs.iter_mut().find(|r| r.last_seq + 1 == seq) {
            r.last_seq = seq;
            r.end_ms = r.end_ms.max(end);
        } else if let Some(r) = self.runs.iter_mut().find(|r| r.first_seq == seq + 1) {
            r.first_seq = seq;
            r.start_ms = start_ms;
        } else {
            self.runs.push(Run { first_seq: seq, last_seq: seq, start_ms, end_ms: end });
        }
        // Merge runs that now touch.
        self.runs.sort_by_key(|r| r.first_seq);
        let mut merged: Vec<Run> = Vec::with_capacity(self.runs.len());
        for r in self.runs.drain(..) {
            match merged.last_mut() {
                Some(m) if m.last_seq + 1 >= r.first_seq => {
                    m.last_seq = m.last_seq.max(r.last_seq);
                    m.end_ms = m.end_ms.max(r.end_ms);
                }
                _ => merged.push(r),
            }
        }
        self.runs = merged;
    }

    /// End (ms) of the run containing `pos`, or `pos` if nothing is buffered there.
    fn buffered_end(&self, pos: i64) -> i64 {
        self.runs.iter().filter(|r| r.start_ms <= pos.saturating_add(50) && r.end_ms > pos).map(|r| r.end_ms).max().unwrap_or(pos)
    }

    fn done(&self) -> bool {
        match (self.end_segment, self.runs.last()) {
            (Some(end), Some(r)) if end > 0 => r.last_seq >= end,
            (None, Some(r)) => self.end_time_ms.is_some_and(|e| e > 0 && r.end_ms >= e - 50),
            _ => false,
        }
    }

    /// The playhead was put at or past the track's end: nothing of it is to come.
    fn is_past_end(&self, base_ms: i64) -> bool {
        self.runs.is_empty() && self.end_time_ms.is_some_and(|e| e > 0 && base_ms >= e)
    }

    /// The index, when its numbers are the server's.
    fn index(&self) -> Option<&[(i64, u64)]> {
        let fits = self.runs.last().is_none_or(|r| usize::try_from(r.last_seq - 1).ok().and_then(|n| self.index.get(n)).is_some_and(|i| (i.0 - r.end_ms).abs() <= INDEX_TOLERANCE_MS));
        (fits && !self.index.is_empty()).then_some(&self.index[..])
    }
}

/// The segment index of an init segment: each one's end (ms, rounded up) and size.
fn index_of(init: &[u8]) -> Vec<(i64, u64)> {
    let Some(mut d) = crate::demux::Container::sniff(init).map(|c| c.demuxer()) else { return Vec::new() };
    if d.push(init).is_err() {
        return Vec::new();
    }
    let segments = d.index().unwrap_or(&[]);
    // The last one's size can be unknown.
    let usual = segments.iter().map(|s| s.size).sum::<u64>() / segments.len().max(1) as u64;
    segments.iter().map(|s| ((s.start_ns + s.duration_ns + 999_999) / 1_000_000, if s.size > 0 { s.size } else { usual })).collect()
}

/// Of a track's index, the segment after an answer that begins with segment `next` (both from 1).
fn after_answer(index: &[(i64, u64)], next: i64) -> i64 {
    let start = index_start(index, next);
    let mut n = next;
    while n <= index.len() as i64 {
        n += 1;
        if index_start(index, n) - start >= ANSWER_MS {
            break;
        }
    }
    n
}

/// Where segment `n` starts (the end of the one before it).
fn index_start(index: &[(i64, u64)], n: i64) -> i64 {
    if n < 2 { 0 } else { index.get(n as usize - 2).map_or(i64::MAX / 4, |i| i.0) }
}

/// How far a segment's end in the index may be from its header's.
const INDEX_TOLERANCE_MS: i64 = 50;
/// Why a host is left.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HostFailure {
    /// It can't be connected to at all, or doesn't have the video: asked again, it says so again.
    Unreachable,
    /// No answer, or no connection in time.
    Unanswered,
    /// It answers, slowly or brokenly.
    Slow,
}
/// From the last host back to the first: at most so often.
const START_OVER_GAP: Duration = Duration::from_secs(5);
const MAX_START_OVERS: usize = 3;
const START_OVER_WINDOW: Duration = Duration::from_secs(60);
/// An unreachable host isn't gone back to for this long.
const UNREACHABLE_KEEP: Duration = Duration::from_secs(5 * 60);
/// A first answer without init segments that took this long is the server failing to get the
/// video, not its hold of a stream (told at once).
const LATE_INIT: Duration = Duration::from_secs(3);
/// Less than this buffered ahead of the playhead: an answer without media is not pacing (the
/// server paces at some 27 s).
const STARVED_MS: i64 = 8_000;
/// Media-less answers in a row, starved, after which an attestation still pending is what holds
/// the media back.
const PENDING_ANSWERS: u32 = 3;
/// Media-less answers in a row, starved, that end a stream whose buffer ends within
/// [`END_SHORT_MS`] of the stated length: a picture track is often shorter than the sound.
const END_ANSWERS: u32 = 3;
const END_SHORT_MS: i64 = 6_000;
/// Media-less answers in a row, starved, after which the stream makes no progress.
const STARVED_ANSWERS: u32 = 8;
/// A seek to the very end goes this far before it: there is nothing to ask for past it.
const SEEK_END_MS: i64 = 500;
/// The length taken for a segment whose header gives none and whose track tells no better.
const SEGMENT_MS: i64 = 5_000;
/// A live segment is taken to be this much shorter than the stream says: they vary a little.
const LIVE_TOLERANCE_MS: i64 = 100;
/// The wait for a live stream's next segment.
const LIVE_WAIT_MS: std::ops::RangeInclusive<u64> = 250..=10_000;
/// The position that stands for a live stream's newest segment until its time is known.
const LIVE_EDGE_MS: i64 = i64::MAX; // another time far past it is an error to the server
/// A live answer is only expected at full speed this many segments behind the newest: nearer, the
/// server may hold it until its segments exist.
const LIVE_BEHIND: i64 = 4;
/// Media slower than it plays for this long: the host crawls.
const CRAWL_WINDOW: Duration = Duration::from_secs(3);
/// A new session for crawling hosts is asked for at most this often.
const RENEWAL_AGAIN: Duration = Duration::from_secs(120);

/// Counters for diagnostics.
#[derive(Debug, Clone, Default)]
pub struct SabrStats {
    pub requests: u32,
    pub bytes: u64,
    pub empty_responses: u32,
    pub redirects: u32,
    /// Answers used that were asked for ahead.
    pub prefetched: u32,
    /// Hosts left because their media crawled.
    pub crawls: u32,
    /// Player responses swapped in ([`SabrStream::swap_session`]).
    pub sessions: u32,
    pub backoff_ms_total: u64,
    /// Last StreamProtectionStatus (1 OK, 2 pending, 3 required).
    pub protection_status: i32,
}

/// A SABR session for one video and up to one video + one audio format.
pub struct SabrStream {
    http: reqwest::blocking::Client,
    pub cfg: SabrConfig,
    video: Option<TrackState>,
    audio: Option<TrackState>,
    rn: u32,
    cookie: Option<Vec<u8>>,
    contexts: HashMap<i32, SabrContextUpdate>,
    send_contexts: BTreeSet<i32>,
    backoff_ms: u64,
    /// When that wait was asked for.
    backoff_at: Instant,
    player_time_override: Option<i64>,
    base_ms: i64,
    started: Instant,
    last_seek: Instant,
    reemit_init: bool,
    empty_streak: u32,
    /// Of `empty_streak`, the answers since the buffer ran low ([`STARVED_MS`]).
    starved_streak: u32,
    /// Where the last redirect came from: gone back to when its target doesn't answer.
    redirected_from: Option<String>,
    /// The player response's URL: its host and the other one it names can be gone back to.
    home: String,
    start_overs: Vec<Instant>,
    /// URLs of hosts that could not be reached, and when.
    unreachable: Vec<(String, Instant)>,
    /// Media came, in this session or one before.
    has_media: bool,
    /// Answers in a row that broke off before one whole segment.
    broken: u32,
    finished: bool,
    /// What a live stream's last answer said of it.
    live: LiveMetadata,
    ahead: Prefetcher,
    /// Of a video.
    pub(super) vod_ahead: VodAhead,
    /// The next segment of each track when the answer being read was asked for.
    answer_from: Option<Vec<i64>>,
    /// Segments the last answer brought, and the ones to come next when it was asked for.
    per_answer: i64,
    asked_from: Option<Vec<i64>>,
    /// Where the server moved the playhead of a live stream.
    server_seek: Option<i64>,
    renewal_wish: bool,
    renewal_asked: Option<Instant>,
    pub stats: SabrStats,
    /// Give up after this many consecutive responses without media.
    pub max_empty_responses: u32,
}

impl SabrStream {
    /// `video`/`audio`: the formats to stream (at least one).
    pub fn new(http: reqwest::blocking::Client, mut cfg: SabrConfig, video: Option<SabrFormat>, audio: Option<SabrFormat>) -> Result<SabrStream> {
        if video.is_none() && audio.is_none() {
            bail!("SABR: no format selected");
        }
        let home = cfg.url.clone();
        cfg.url = crate::gvhosts::sabr_start(&home);
        Ok(SabrStream {
            http,
            cfg,
            video: video.map(TrackState::new),
            audio: audio.map(TrackState::new),
            rn: 0,
            cookie: None,
            contexts: HashMap::new(),
            send_contexts: BTreeSet::new(),
            backoff_ms: 0,
            backoff_at: Instant::now(),
            player_time_override: None,
            base_ms: 0,
            started: Instant::now(),
            last_seek: Instant::now(),
            reemit_init: false,
            empty_streak: 0,
            starved_streak: 0,
            redirected_from: None,
            home,
            start_overs: Vec::new(),
            unreachable: Vec::new(),
            has_media: false,
            broken: 0,
            finished: false,
            live: LiveMetadata::default(),
            ahead: Prefetcher::default(),
            vod_ahead: VodAhead::default(),
            answer_from: None,
            per_answer: 1,
            asked_from: None,
            server_seek: None,
            renewal_wish: false,
            renewal_asked: None,
            stats: SabrStats::default(),
            max_empty_responses: 30,
        })
    }

    /// Builds a session from a raw `/player` response. `client` is the InnerTube `context.client`
    /// the response was fetched with (see [`ClientInfo::from_innertube`]).
    pub fn from_player_response(
        http: reqwest::blocking::Client,
        pr: &Value,
        client: ClientInfo,
        user_agent: &str,
        video_itag: Option<i32>,
        audio_itag: Option<i32>,
    ) -> Result<SabrStream> {
        Self::from_player_response_track(http, pr, client, user_agent, video_itag, audio_itag, None)
    }

    /// [`from_player_response`](Self::from_player_response) with the audio format taken from
    /// audio track `audio_track` (dubbed tracks repeat the original's itags).
    pub fn from_player_response_track(
        http: reqwest::blocking::Client,
        pr: &Value,
        client: ClientInfo,
        user_agent: &str,
        video_itag: Option<i32>,
        audio_itag: Option<i32>,
        audio_track: Option<&str>,
    ) -> Result<SabrStream> {
        let cfg = SabrConfig::from_player_response(pr, client, user_agent)?;
        let adaptive = pr["streamingData"]["adaptiveFormats"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let pick = |itag: Option<i32>| -> Result<Option<SabrFormat>> {
            match itag {
                None => Ok(None),
                Some(i) => {
                    let f = formats::by_itag_of_track(adaptive, i, audio_track).with_context(|| format!("itag {i} not in adaptiveFormats"))?;
                    Ok(Some(SabrFormat::from_json(f).with_context(|| format!("itag {i} unusable"))?))
                }
            }
        };
        SabrStream::new(http, cfg, pick(video_itag)?, pick(audio_itag)?)
    }

    /// Convenience over [`crate::streams::Resolved`]: uses the client the response came from.
    pub fn from_resolved(
        http: reqwest::blocking::Client,
        r: &crate::streams::Resolved,
        tv: &crate::bootstrap::TvConfig,
        video_itag: Option<i32>,
        audio_itag: Option<i32>,
        audio_track: Option<&str>,
    ) -> Result<SabrStream> {
        let client = ClientInfo::from_innertube(&r.client.context(tv).0).context("unknown client name")?;
        SabrStream::from_player_response_track(http, &r.raw, client, r.client.user_agent(), video_itag, audio_itag, audio_track)
    }

    /// Sets the PO token (raw bytes, i.e. base64-decoded) sent in StreamerContext.
    pub fn set_po_token(&mut self, token: Option<Vec<u8>>) {
        self.cfg.po_token = token;
    }

    /// Player mode: report the real playhead so the server paces delivery to its readahead target.
    /// `None` (default) = download mode: the playhead is assumed to sit at the end of what we hold,
    /// so the server keeps sending.
    pub fn set_player_time(&mut self, ms: Option<i64>) {
        self.player_time_override = ms.map(|ms| self.within(ms));
    }

    /// `ms` within the video: not before it, and not at or past its end.
    fn within(&self, ms: i64) -> i64 {
        let ms = ms.max(0);
        match self.cfg.duration_ms as i64 {
            d if d > 0 && ms >= d => (d - SEEK_END_MS).max(0),
            _ => ms,
        }
    }

    /// Goes on with a new `/player` response of the same client and video (the server asked for
    /// one, or the old one's URL expires): the next request has its URL and config, and what is
    /// buffered, the cookie and the formats' state stay. An error leaves the stream as it was.
    pub fn swap_session(&mut self, pr: &Value) -> Result<()> {
        let mut cfg = SabrConfig::from_player_response(pr, self.cfg.client.clone(), &self.cfg.user_agent)?;
        if cfg.video_id != self.cfg.video_id {
            bail!("SABR: new session of another video ({})", cfg.video_id);
        }
        if self.is_live() != cfg.live_segment_ms.is_some() || (self.is_live() && query(&cfg.url, "id") != query(&self.cfg.url, "id")) {
            bail!("SABR: new session of another broadcast");
        }
        let adaptive = pr["streamingData"]["adaptiveFormats"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        for t in self.tracks() {
            // The same encode: its segments are the ones the buffered ones go on with.
            if !adaptive.iter().filter_map(SabrFormat::from_json).any(|f| f.id == t.fmt.id) {
                bail!("SABR: new session without the format {}", t.fmt.itag());
            }
        }
        self.home = cfg.url.clone();
        cfg.url = crate::gvhosts::sabr_start(&cfg.url);
        if crate::gvhosts::is_avoided(&cfg.url) {
            cfg.url = crate::gvhosts::usable_fallback(&cfg.url).unwrap_or(cfg.url);
        }
        cfg.po_token = self.cfg.po_token.take();
        cfg.extra_headers = std::mem::take(&mut self.cfg.extra_headers);
        cfg.duration_ms = self.cfg.duration_ms;
        self.cfg = cfg;
        self.redirected_from = None;
        self.backoff_ms = 0;
        self.empty_streak = 0;
        self.starved_streak = 0;
        self.broken = 0;
        self.start_overs.clear();
        self.ahead.clear();
        self.vod_ahead.clear();
        self.renewal_wish = false;
        self.stats.sessions += 1;
        Ok(())
    }

    /// How much the answers of a video asked for ahead may keep in memory, and how far past the
    /// playhead they may begin.
    pub fn set_ahead_limits(&mut self, bytes: usize, ms: i64) {
        self.vod_ahead.max_bytes = bytes;
        self.vod_ahead.max_ahead_ms = ms;
    }

    /// Whether its server ever gave media: one that asks for a new player response before that
    /// gives this video to the client in no session.
    pub fn has_media(&self) -> bool {
        self.has_media
    }

    /// When the stream's URL expires (its `expire`, seconds since 1970).
    pub fn expires_at(&self) -> Option<u64> {
        query(&self.cfg.url, "expire")?.parse().ok()
    }

    pub fn is_live(&self) -> bool {
        self.cfg.live_segment_ms.is_some()
    }

    /// Of a live stream: its newest segment and the times that can be played, once an answer said.
    pub fn live_head(&self) -> Option<LiveMetadata> {
        self.is_live().then_some(self.live).filter(|m| m.head_sequence.is_some())
    }

    /// Goes to a live stream's newest segment.
    pub fn seek_live(&mut self) {
        self.seek(LIVE_EDGE_MS);
    }

    /// Where the server moved a live stream's playhead (the time asked for was outside what it
    /// has): the player goes there too.
    pub fn take_server_seek(&mut self) -> Option<i64> {
        self.server_seek.take()
    }

    /// Every host crawls: a new `/player` response (see [`Self::swap_session`]) may name others.
    /// This session goes on meanwhile.
    pub fn take_renewal_wish(&mut self) -> bool {
        std::mem::take(&mut self.renewal_wish)
    }

    /// The next segment of each track; `None` before one of them has any.
    fn next_sequences(&self) -> Option<Vec<i64>> {
        self.tracks().map(|t| t.runs.last().map(|r| r.last_seq + 1)).collect()
    }

    /// How many segments the slowest track is behind a live stream's newest, when both are known.
    pub(crate) fn behind_head(&self) -> Option<i64> {
        let next = self.next_sequences()?.into_iter().min()?;
        Some(self.live.head_sequence? + 1 - next)
    }

    /// Moves the playhead where the server has media.
    fn server_moves_to(&mut self, ms: i64) {
        self.base_ms = ms.max(0);
        if self.player_time_override.is_some() {
            self.player_time_override = Some(self.base_ms);
        }
        if self.is_live() {
            self.server_seek = Some(self.base_ms);
        }
    }

    /// Client-side seek: forgets buffered ranges and continues from `ms`. Cached init segments are
    /// re-emitted with the next batch so a flushed decoder pipeline can restart.
    pub fn seek(&mut self, ms: i64) {
        self.base_ms = self.within(ms);
        for t in self.tracks_mut() {
            t.runs.clear();
        }
        if self.player_time_override.is_some() {
            self.player_time_override = Some(self.base_ms);
        }
        self.reemit_init = true;
        self.empty_streak = 0;
        self.starved_streak = 0;
        self.backoff_ms = 0; // a seek does not wait out the old pacing delay
        self.finished = false;
        self.ahead.clear();
        self.vod_ahead.clear();
        self.per_answer = 1;
        self.asked_from = None;
        self.server_seek = None;
        self.last_seek = Instant::now();
    }

    /// True once every track delivered its last segment.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn video_format(&self) -> Option<&SabrFormat> {
        self.video.as_ref().map(|t| &t.fmt)
    }

    pub fn audio_format(&self) -> Option<&SabrFormat> {
        self.audio.as_ref().map(|t| &t.fmt)
    }

    /// Cached initialization segment of a track, once received.
    pub fn init_segment(&self, track: Track) -> Option<&[u8]> {
        self.track(track)?.init_data.as_deref()
    }

    /// End (ms) of contiguous buffered media from the current position, per track.
    pub fn buffered_until(&self, track: Track) -> Option<i64> {
        Some(self.track(track)?.buffered_end(self.position()))
    }

    fn track(&self, t: Track) -> Option<&TrackState> {
        match t {
            Track::Video => self.video.as_ref(),
            Track::Audio => self.audio.as_ref(),
        }
    }

    fn tracks_mut(&mut self) -> impl Iterator<Item = &mut TrackState> {
        self.video.iter_mut().chain(self.audio.iter_mut())
    }

    fn tracks(&self) -> impl Iterator<Item = &TrackState> {
        self.video.iter().chain(self.audio.iter())
    }

    fn position(&self) -> i64 {
        self.player_time_override.unwrap_or(self.base_ms)
    }

    /// Player time sent to the server.
    fn player_time(&self) -> i64 {
        if let Some(t) = self.player_time_override {
            return t;
        }
        if self.is_live() {
            // The tracks' segments don't start together: the newest one's end counts, wherever
            // the playhead was put.
            return self.tracks().map(|t| t.runs.last().map_or(self.base_ms, |r| r.end_ms)).min().unwrap_or(self.base_ms);
        }
        // Download mode: the slowest unfinished track's buffered end.
        self.tracks().filter(|t| !self.is_over(t)).map(|t| t.buffered_end(self.base_ms)).min().unwrap_or(self.base_ms)
    }

    /// The protobuf body of the next request.
    pub fn build_request(&self) -> Vec<u8> {
        let held = self.tracks().map(|t| t.runs.clone()).collect::<Vec<_>>();
        self.request_body(&held, self.player_time())
    }

    /// The body of a request that holds these segments (per track) and plays at `player_time_ms`.
    fn request_body(&self, held: &[Vec<Run>], player_time_ms: i64) -> Vec<u8> {
        let v = self.video.as_ref();
        let height = v.map(|t| t.fmt.height as i32).filter(|&h| h > 0);
        let now = Instant::now();
        let abr = ClientAbrState {
            last_manual_selected_resolution: height,
            client_viewport_width: v.map(|t| t.fmt.width.max(1) as i32),
            client_viewport_height: height,
            sticky_resolution: height,
            client_viewport_is_flexible: v.map(|_| false),
            bandwidth_estimate: Some(10_000_000),
            player_time_ms,
            time_since_last_seek: Some(now.duration_since(self.last_seek).as_millis() as i64),
            visibility: Some(0),
            playback_rate: 1.0,
            elapsed_wall_time_ms: Some(now.duration_since(self.started).as_millis() as i64),
            time_since_last_action_ms: None,
            enabled_track_types_bitfield: if v.is_some() { 0 } else { 1 },
            drc_enabled: self.audio.as_ref().is_some_and(|a| a.fmt.is_drc),
            audio_track_id: self.audio.as_ref().and_then(|a| a.fmt.audio_track_id.clone()),
        };
        let mut req = VideoPlaybackAbrRequest {
            client_abr_state: abr,
            video_playback_ustreamer_config: self.cfg.ustreamer_config.clone(),
            ..Default::default()
        };
        for (t, runs) in self.tracks().zip(held) {
            if t.initialized {
                req.selected_format_ids.push(t.fmt.id.clone());
            }
            for r in runs {
                req.buffered_ranges.push(BufferedRange {
                    format_id: t.fmt.id.clone(),
                    start_time_ms: r.start_ms,
                    duration_ms: r.end_ms - r.start_ms,
                    start_segment_index: r.first_seq as i32,
                    end_segment_index: r.last_seq as i32,
                    time_range: Some(TimeRange { start_ticks: r.start_ms, duration_ticks: r.end_ms - r.start_ms, timescale: 1000 }),
                });
            }
        }
        if let Some(t) = &self.video {
            req.preferred_video_format_ids.push(t.fmt.id.clone());
        }
        if let Some(t) = &self.audio {
            req.preferred_audio_format_ids.push(t.fmt.id.clone());
        }
        let mut sc = StreamerContext {
            client_info: self.cfg.client.clone(),
            po_token: self.cfg.po_token.clone(),
            playback_cookie: self.cookie.clone(),
            ..Default::default()
        };
        for ty in &self.send_contexts {
            match self.contexts.get(ty) {
                Some(c) => sc.sabr_contexts.push(SabrContext { ctx_type: *ty, value: c.value.clone() }),
                None => sc.unsent_sabr_contexts.push(*ty),
            }
        }
        req.streamer_context = sc;
        req.encode()
    }

    fn post(&self, url: &str, body: Vec<u8>) -> reqwest::blocking::RequestBuilder {
        let mut req = self
            .http
            .post(url)
            .header("User-Agent", &self.cfg.user_agent)
            .header("Content-Type", "application/x-protobuf")
            .header("Accept", "application/vnd.yt-ump")
            .header("Accept-Encoding", "identity");
        for (k, v) in &self.cfg.extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        req.body(body)
    }

    /// Of a live stream with short segments: asks for the answers after the one that goes on from
    /// `last` (each track's newest segment), none past the newest there is. `first` = 0 asks for
    /// that one too.
    fn prefetch_after(&mut self, last: &[Run], first: i64) {
        let (Some(seg), Some(head)) = (self.cfg.live_segment_ms.map(|m| m as i64), self.live.head_sequence) else { return };
        if seg > prefetch::MAX_SEGMENT_MS || last.is_empty() {
            return;
        }
        let bitrate = self.tracks().map(|t| t.fmt.bitrate).sum();
        let max = prefetch::max_answer_bytes(bitrate, seg, self.per_answer);
        for k in first..first + prefetch::COUNT {
            // An answer can hold several segments: the ones asked for are as far apart.
            let ahead = k * self.per_answer;
            let next: Vec<i64> = last.iter().map(|r| r.last_seq + 1 + ahead).collect();
            if next.iter().any(|n| *n > head) {
                break;
            }
            if !self.ahead.wants(&next) {
                continue;
            }
            // As if the segment before it were the newest one held.
            let held: Vec<Vec<Run>> = last
                .iter()
                .map(|r| {
                    let end_ms = r.end_ms + ahead * seg;
                    vec![Run { first_seq: r.last_seq + ahead, last_seq: r.last_seq + ahead, start_ms: end_ms - (r.end_ms - r.start_ms), end_ms }]
                })
                .collect();
            let at = held.iter().map(|r| r[0].end_ms).min().unwrap_or(0);
            let req = self.post(&self.request_url(), self.request_body(&held, at));
            self.rn += 1;
            self.stats.requests += 1;
            self.ahead.fetch(next, req, max);
        }
    }

    /// Each track's newest segment as a run of its own.
    fn newest(&self) -> Option<Vec<Run>> {
        self.tracks()
            .map(|t| {
                let r = t.runs.last()?;
                let len = (r.end_ms - r.start_ms) / (r.last_seq - r.first_seq + 1).max(1);
                Some(Run { first_seq: r.last_seq, last_seq: r.last_seq, start_ms: r.end_ms - len, end_ms: r.end_ms })
            })
            .collect()
    }

    /// The media comes slower than it plays. Goes to the URL's other host, if one is left that
    /// didn't; else a new session is wished for. Returns whether to leave this answer.
    fn crawling(&mut self) -> bool {
        crate::gvhosts::mark_avoided(&self.cfg.url);
        let usable = |u: &String| !crate::gvhosts::is_failed(u) && !crate::gvhosts::is_avoided(u);
        let next = crate::gvhosts::usable_fallback(&self.cfg.url).or_else(|| self.redirected_from.take().filter(usable));
        if let Some(next) = next {
            eprintln!("[sabr] the media server crawls, moving to another host");
            self.cfg.url = next;
            self.ahead.clear();
            self.vod_ahead.server_left();
            self.stats.crawls += 1;
            return true;
        }
        if !self.is_live() && self.renewal_asked.is_none_or(|t| t.elapsed() >= RENEWAL_AGAIN) {
            eprintln!("[sabr] every media server crawls, a new session is needed");
            self.renewal_asked = Some(Instant::now());
            self.renewal_wish = true;
        }
        false
    }

    fn request_url(&self) -> String {
        let (base, query) = self.cfg.url.split_once('?').unwrap_or((&self.cfg.url, ""));
        let mut q: Vec<&str> = query.split('&').filter(|kv| !kv.is_empty() && !kv.starts_with("rn=")).collect();
        let rn = format!("rn={}", self.rn);
        q.push(&rn);
        format!("{base}?{}", q.join("&"))
    }

    /// Blocks until at least one new media segment arrived (sleeping as the server asks), and
    /// returns everything received in arrival order (init segments included). Returns an empty
    /// vector only when the stream has ended. In player mode prefer [`Self::poll_segments`], which
    /// does not block through pacing.
    pub fn next_segments(&mut self) -> Result<Vec<Segment>> {
        let mut out = Vec::new();
        let mut rounds = 0;
        loop {
            let got = self.poll_segments()?;
            let media = got.iter().any(|s| !s.is_init);
            out.extend(got);
            if media || self.finished {
                return Ok(out);
            }
            rounds += 1;
            if self.empty_streak > self.max_empty_responses || rounds > self.max_empty_responses + 3 {
                return Err(SabrFailure::NoProgress.into());
            }
        }
    }

    /// Milliseconds the server asked us to wait before the next request (slept at the start of
    /// the next poll).
    pub fn pending_backoff_ms(&self) -> u64 {
        self.backoff_ms
    }

    fn set_backoff(&mut self, ms: u64) {
        (self.backoff_ms, self.backoff_at) = (ms, Instant::now());
    }

    /// Takes the wait over (what is left of it): the caller waits it out itself (and can end it for a seek or a stop,
    /// where the next poll would sleep through them).
    pub fn take_backoff_ms(&mut self) -> u64 {
        let ms = std::mem::take(&mut self.backoff_ms).saturating_sub(self.backoff_at.elapsed().as_millis() as u64);
        self.stats.backoff_ms_total += ms;
        ms
    }

    /// How far the slowest unfinished track is buffered ahead of the playhead.
    fn ahead_ms(&self) -> i64 {
        let pos = self.player_time();
        self.tracks().filter(|t| !self.is_over(t)).map(|t| t.buffered_end(pos) - pos).min().unwrap_or(i64::MAX)
    }

    /// Nothing more of the track is to come.
    fn is_over(&self, t: &TrackState) -> bool {
        t.done() || (!self.is_live() && t.is_past_end(self.base_ms))
    }

    /// Every unfinished track has media up to within [`END_SHORT_MS`] of the stated length.
    fn ends_short(&self) -> bool {
        let d = self.cfg.duration_ms as i64;
        d > 0 && self.tracks().all(|t| self.is_over(t) || t.runs.last().is_some_and(|r| r.end_ms >= d - END_SHORT_MS))
    }

    /// An answer without media came while little is buffered: what it means, after a few.
    fn starved(&mut self) -> Result<()> {
        self.starved_streak += 1;
        if self.starved_streak >= END_ANSWERS && self.ends_short() {
            eprintln!("[sabr] no more media near the end: taken as the end");
            self.finished = true;
        } else if self.starved_streak >= PENDING_ANSWERS && self.stats.protection_status == StreamProtectionStatus::ATTESTATION_PENDING {
            return Err(SabrFailure::AttestationPending.into());
        } else if self.starved_streak >= STARVED_ANSWERS {
            return Err(SabrFailure::NoProgress.into());
        }
        Ok(())
    }

    /// Moves to another host than the one that failed: the second one its URL names, else the one
    /// that redirected here, else back to the first ([`Self::start_over`]). False when there is
    /// none to go to.
    fn leave_host(&mut self, why: HostFailure) -> bool {
        use crate::gvhosts::{fallback_url, is_failed, mark_failed};
        let now = Instant::now();
        let failed = self.cfg.url.clone();
        mark_failed(&failed);
        if why == HostFailure::Unreachable {
            self.unreachable.push((failed.clone(), now));
        }
        self.unreachable.retain(|(_, at)| now.duration_since(*at) < UNREACHABLE_KEEP);
        let next = fallback_url(&failed)
            .filter(|u| !is_failed(u))
            .or_else(|| self.redirected_from.take().filter(|u| !is_failed(u)))
            .or_else(|| self.start_over(&failed, why, now));
        let Some(next) = next else { return false };
        self.cfg.url = next;
        self.broken = 0;
        self.ahead.clear();
        self.vod_ahead.server_left();
        true
    }

    /// Of the two hosts the player response named, the one that didn't fail now: it was left for
    /// less, often for being slow once. Not for a slow one, and only a few times a minute, unless
    /// the failed one can't be reached at all.
    fn start_over(&mut self, failed: &str, why: HostFailure, now: Instant) -> Option<String> {
        use crate::gvhosts::{fallback_url, same_network};
        let hosts = [Some(self.home.clone()), fallback_url(&self.home)];
        if !hosts.iter().flatten().any(|u| same_network(u, failed)) {
            return None; // where a redirect sent the stream: it would go round
        }
        let other = hosts.into_iter().flatten().find(|u| !same_network(u, failed))?;
        if self.unreachable.iter().any(|(u, _)| same_network(u, &other)) {
            return None;
        }
        self.start_overs.retain(|t| now.duration_since(*t) < START_OVER_WINDOW);
        let may = match why {
            HostFailure::Unreachable => true,
            HostFailure::Unanswered => self.start_overs.last().is_none_or(|t| self.start_overs.len() < MAX_START_OVERS && now.duration_since(*t) >= START_OVER_GAP),
            HostFailure::Slow => false,
        };
        if !may {
            return None;
        }
        self.start_overs.push(now);
        crate::gvhosts::clear_failure(&other);
        Some(other)
    }

    /// The next segment of each track a video's next request goes on with: the one after what is
    /// held, or the one at the playhead.
    fn next_of_index(&self) -> Option<Vec<i64>> {
        self.tracks()
            .map(|t| {
                let index = t.index()?;
                Some(match t.runs.last() {
                    Some(r) => r.last_seq + 1,
                    None => index.iter().position(|i| i.0 > self.base_ms).map_or(index.len() as i64 + 1, |i| i as i64 + 1),
                })
            })
            .collect()
    }

    /// Asks for the answers of a video after the one being read, as many as its speed calls for.
    /// `own`: that one was not asked for ahead.
    fn ask_ahead(&mut self, own: bool) {
        let Some(from) = self.answer_from.clone().filter(|_| !self.is_live()) else { return };
        let Some(index) = self.tracks().map(|t| t.index().map(<[_]>::to_vec)).collect::<Option<Vec<_>>>() else { return };
        let playhead = self.player_time();
        // Where the tracks that still have segments go on.
        let start = |next: &[i64]| index.iter().zip(next).filter(|(x, n)| **n <= x.len() as i64).map(|(x, n)| index_start(x, *n)).min();
        let sizes = |from: &[i64], to: &[i64]| -> u64 {
            index.iter().zip(from.iter().zip(to)).flat_map(|(x, (a, b))| &x[(*a as usize - 1).min(x.len())..(*b as usize - 1).min(x.len())]).map(|i| i.1).sum()
        };
        let Some(at) = start(&from) else { return };
        // What the next 30 s need.
        let until: Vec<i64> = index.iter().zip(&from).map(|(x, n)| (*n..=x.len() as i64).find(|n| index_start(x, *n) >= at + 30_000).unwrap_or(x.len() as i64 + 1)).collect();
        let ms = start(&until).map_or_else(|| index.iter().filter_map(|x| x.last()).map(|i| i.0).max().unwrap_or(0) - at, |e| e - at).max(1);
        let bitrate = sizes(&from, &until) * 8000 / ms as u64;
        let after = |next: &[i64]| -> Vec<i64> { index.iter().zip(next).map(|(x, n)| after_answer(x, *n)).collect() };
        let mut last = self.vod_ahead.last().map_or(from, <[_]>::to_vec);
        loop {
            let next = after(&last);
            let Some(begins) = start(&next).filter(|t| *t < playhead.saturating_add(self.vod_ahead.max_ahead_ms)) else { return };
            let bytes = sizes(&next, &after(&next));
            if !self.vod_ahead.wants_more(bitrate, at - playhead, bytes, own) {
                return;
            }
            // As if all before it were held.
            let held: Vec<Vec<Run>> = self
                .tracks()
                .zip(index.iter().zip(&next))
                .map(|(t, (x, n))| {
                    if *n < 2 {
                        return Vec::new();
                    }
                    let first = t.runs.last().map_or(*n - 1, |r| r.first_seq.min(*n - 1));
                    vec![Run { first_seq: first, last_seq: n - 1, start_ms: index_start(x, first), end_ms: index_start(x, *n) }]
                })
                .collect();
            let req = self.post(&self.request_url(), self.request_body(&held, begins));
            self.rn += 1;
            self.stats.requests += 1;
            self.vod_ahead.fetch(next.clone(), req, bytes);
            last = next;
        }
    }

    /// One request/response round (after sleeping any pending backoff; redirects are followed).
    /// An empty result with `!is_finished()` means the server is pacing: the client is far enough
    /// ahead of the reported playhead. Call again later (after moving the playhead).
    pub fn poll_segments(&mut self) -> Result<Vec<Segment>> {
        let mut out = Vec::new();
        // Taken back on a failed request: the caller drops `out`, init segments included.
        let reemit = std::mem::take(&mut self.reemit_init);
        if reemit {
            for t in self.tracks() {
                if let Some(d) = &t.init_data {
                    out.push(Segment { track: t.fmt.track, itag: t.fmt.itag(), sequence: 0, start_ms: 0, duration_ms: 0, data: d.clone(), is_init: true });
                }
            }
        }
        if self.finished {
            return Ok(out);
        }
        if self.backoff_ms > 0 {
            std::thread::sleep(Duration::from_millis(self.take_backoff_ms()));
        }
        let before = out.len();
        let mut redirects = 0;
        loop {
            match self.round_trip(&mut out) {
                Ok(true) => {
                    redirects += 1;
                    if redirects > 5 {
                        self.reemit_init |= reemit;
                        bail!("SABR: too many redirects");
                    }
                }
                Ok(false) => break,
                // Segments parsed before the failure are already recorded as buffered (the next
                // request tells the server we have them), so they must be delivered, not dropped.
                Err(e) if out.len() > before => {
                    eprintln!("[sabr] response failed after {} segments: {e:#}", out.len() - before);
                    break;
                }
                Err(e) => {
                    self.reemit_init |= reemit;
                    return Err(e);
                }
            }
        }
        if !self.is_live() && self.tracks().all(|t| self.is_over(t)) {
            self.finished = true;
        }
        if out.len() > before || self.finished {
            self.empty_streak = 0;
            self.starved_streak = 0;
        } else if self.is_live() && self.behind_head().is_none_or(|n| n <= 0) {
            // The next segment doesn't exist yet: neither an end nor an error.
            self.stats.empty_responses += 1;
            let own = self.cfg.live_segment_ms.unwrap_or(0) / 4;
            let wait = if self.backoff_ms > 0 { self.backoff_ms } else { own };
            self.set_backoff(wait.clamp(*LIVE_WAIT_MS.start(), *LIVE_WAIT_MS.end()));
        } else {
            if self.ahead_ms() < STARVED_MS {
                if let Err(e) = self.starved() {
                    self.reemit_init |= reemit;
                    return Err(e);
                }
                if self.finished {
                    return Ok(out);
                }
            }
            self.empty_streak += 1;
            self.stats.empty_responses += 1;
            if self.backoff_ms == 0 {
                // Pacing without an explicit backoff: 250 ms doubling, capped at 4 s.
                self.set_backoff((250u64 << (self.empty_streak - 1).min(4)).min(4000));
            }
        }
        Ok(out)
    }

    /// One POST + response. Returns true if the server redirected us (retry immediately).
    fn round_trip(&mut self, out: &mut Vec<Segment>) -> Result<bool> {
        if self.is_live() {
            let next = self.next_sequences();
            if let (Some(n), Some(was)) = (&next, &self.asked_from) {
                if n[0] > was[0] {
                    self.per_answer = (n[0] - was[0]).min(prefetch::MAX_PER_ANSWER);
                }
            }
            self.asked_from = next.clone();
            if let (Some(next), Some(newest)) = (next, self.newest()) {
                self.prefetch_after(&newest, 1);
                if let Some(body) = self.ahead.take(&next) {
                    // What it holds of use counts; else (an error, nothing new) the stream asks.
                    let before = out.len();
                    match self.read_answer(&body[..], None, true, out) {
                        Ok(redirected) if redirected || out.len() > before => {
                            self.stats.prefetched += 1;
                            return Ok(redirected);
                        }
                        Err(e) if out.len() > before => return Err(e),
                        _ => {}
                    }
                }
            }
        }
        self.answer_from = if self.is_live() { None } else { self.next_of_index() };
        if let Some(answer) = self.answer_from.clone().and_then(|n| self.vod_ahead.take(&n)) {
            let (before, broken) = (out.len(), self.broken);
            let watch = CrawlWatch::new(self.tracks().map(|t| t.fmt.bitrate).sum());
            match self.read_answer(answer, Some(watch), false, out) {
                Ok(redirected) if redirected || out.len() > before => {
                    self.stats.prefetched += 1;
                    return Ok(redirected);
                }
                Err(e) if out.len() > before => return Err(e),
                // Nothing of use: the stream asks itself.
                _ => self.broken = broken,
            }
        }
        let url = self.request_url();
        let req = self.post(&url, self.build_request());
        self.rn += 1;
        self.stats.requests += 1;
        let asked = Instant::now();
        let resp = match req.send().context("SABR request") {
            Ok(r) => r,
            // No answer (SmartTube 2026-12-20): the server's network is skipped for a while and
            // the request goes to the second host the URL names, as after a redirect.
            Err(e) if crate::gvhosts::is_unanswered(&e) => {
                let refused = e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_connect() && !r.is_timeout()));
                if !self.leave_host(if refused { HostFailure::Unreachable } else { HostFailure::Unanswered }) {
                    return Err(e);
                }
                eprintln!("[sabr] no answer from the media server, moving to another host: {e:#}");
                return Ok(true);
            }
            Err(e) => return Err(e),
        };
        let status = resp.status();
        // Another server may have the video; a live segment not made yet, or gone, is one everywhere.
        if status.as_u16() == 404 && !self.is_live() {
            crate::gvhosts::mark_avoided(&self.cfg.url);
            if self.leave_host(HostFailure::Unreachable) {
                eprintln!("[sabr] the media server doesn't have the video, moving to another host");
                return Ok(true);
            }
        }
        if !status.is_success() {
            return Err(SabrFailure::Http(status.as_u16()).into());
        }
        let mime = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if mime.starts_with("text/") {
            return Err(SabrFailure::NotUmp(mime).into());
        }
        let at_line_speed = !self.is_live() || self.behind_head().is_some_and(|n| n >= LIVE_BEHIND);
        let watch = at_line_speed.then(|| CrawlWatch::new(self.tracks().map(|t| t.fmt.bitrate).sum()));
        let resp = self.vod_ahead.own(resp, asked.elapsed());
        let before = out.len();
        let redirected = self.read_answer(resp, watch, true, out)?;
        let late = !self.is_live() && asked.elapsed() >= LATE_INIT && self.tracks().all(|t| t.init_data.is_none());
        if !redirected && late && out.len() == before && self.leave_host(HostFailure::Slow) {
            eprintln!("[sabr] the media server can't get the video, moving to another host");
            self.backoff_ms = 0;
            return Ok(true);
        }
        Ok(redirected)
    }

    /// An answer that can't be read on: twice in a row without one whole segment, the next request
    /// goes to another host, as the server may be what breaks them.
    fn note_broken(&mut self, got_segments: bool) {
        self.broken = if got_segments { 0 } else { self.broken + 1 };
        if self.broken >= 2 && self.leave_host(HostFailure::Slow) {
            eprintln!("[sabr] the media server keeps breaking off, moving to another host");
        }
    }

    /// Parses an answer as it comes. Returns true for another request at once. `own`: the stream
    /// asked for it now, not ahead.
    fn read_answer(&mut self, mut resp: impl Read, mut watch: Option<CrawlWatch>, own: bool, out: &mut Vec<Segment>) -> Result<bool> {
        let mut parser = UmpParser::new();
        let mut rx = ResponseState::default();
        let mut chunk = vec![0u8; 64 * 1024];
        let before = out.len();
        // After a seek the first segments' headers tell which ones to ask for next; answers with
        // 1 s segments hold the next ones already.
        let mut starting = self.cfg.live_segment_ms.is_some_and(|m| m >= 2_000) && self.next_sequences().is_none();
        let mut asked_ahead: Option<Instant> = None;
        loop {
            // While it comes too: how fast it does is only known then.
            if asked_ahead.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                asked_ahead = Some(Instant::now());
                self.ask_ahead(own);
            }
            let n = match resp.read(&mut chunk).context("SABR read") {
                Ok(n) => n,
                Err(e) => {
                    // The connection broke, or the media crawled until the time limit.
                    self.note_broken(out.len() > before);
                    return Err(e);
                }
            };
            if n == 0 {
                break;
            }
            self.stats.bytes += n as u64;
            parser.feed(&chunk[..n]);
            while let Some(p) = parser.next_part()? {
                self.process_part(p.ptype, &p.data, &mut rx, out)?;
            }
            if starting {
                let first: Option<Vec<Run>> = self.tracks().map(|t| rx.first.get(&t.fmt.itag()).copied()).collect();
                if let Some(first) = first {
                    starting = false;
                    self.prefetch_after(&first, 0);
                }
            }
            let loading = self.vod_ahead.loading();
            if watch.as_mut().is_some_and(|w| w.is_crawling(n as u64, loading, Instant::now())) {
                watch = None;
                if self.crawling() {
                    // What came whole is handed over first.
                    return Ok(out.len() == before);
                }
            }
        }
        if parser.pending() != 0 {
            self.note_broken(out.len() > before);
            bail!("SABR: truncated UMP response ({} bytes left)", parser.pending());
        }
        self.broken = 0;
        // Told only once the whole answer is read: media can come along with it.
        if rx.attestation_required && out.len() == before && !rx.redirected {
            return Err(SabrFailure::AttestationRequired.into());
        }
        Ok(rx.redirected)
    }

    /// Applies one UMP part. Public for offline tests.
    pub fn process_part(&mut self, ptype: u32, data: &[u8], rx: &mut ResponseState, out: &mut Vec<Segment>) -> Result<()> {
        match ptype {
            part::FORMAT_INITIALIZATION_METADATA => {
                let m = FormatInitializationMetadata::decode(data)?;
                if self.is_foreign(m.video_id.as_deref()) {
                    return Ok(());
                }
                let live = self.is_live();
                if let Some(t) = self.track_of(m.format_id.itag, m.format_id.xtags.as_deref()) {
                    t.initialized = true;
                    if live {
                        return Ok(()); // it has no end yet
                    }
                    if m.end_segment_number > 0 {
                        t.end_segment = Some(m.end_segment_number);
                    }
                    // The shorter of the two it says.
                    let length = if m.duration_timescale > 0 { (m.duration_units as i128 * 1000 / m.duration_timescale as i128) as i64 } else { 0 };
                    if let Some(end) = [m.end_time_ms, length].into_iter().filter(|e| *e > 0).min() {
                        t.end_time_ms = Some(end);
                    }
                }
            }
            part::MEDIA_HEADER => {
                let h = MediaHeader::decode(data)?;
                if h.compression != 0 {
                    bail!("SABR: compressed media segments are not supported");
                }
                // Another video's media (an ad): never into this one's decoder.
                if self.is_foreign(h.video_id.as_deref()) {
                    eprintln!("[sabr] media of another video skipped");
                    rx.headers.remove(&h.header_id);
                    return Ok(());
                }
                if let (Some(len), Some(seq), false) = (self.live_length_ms(), h.sequence_number, h.is_init_seg) {
                    let (start_ms, d) = h.timing_ms();
                    let end_ms = start_ms + if d > 0 { d } else { len };
                    rx.first.entry(h.itag()).or_insert(Run { first_seq: seq as i64, last_seq: seq as i64, start_ms, end_ms });
                }
                rx.headers.insert(h.header_id, (h, Vec::new()));
            }
            part::MEDIA => {
                let (id, n) = super::ump::read_varint(data).context("SABR: empty MEDIA part")?;
                if let Some((_, buf)) = rx.headers.get_mut(&(id as u32)) {
                    buf.extend_from_slice(&data[n..]);
                }
            }
            part::MEDIA_END => {
                let (id, _) = super::ump::read_varint(data).context("SABR: empty MEDIA_END part")?;
                if let Some((h, buf)) = rx.headers.remove(&(id as u32)) {
                    if let Some(len) = h.content_length {
                        if len < 0 || len as u64 != buf.len() as u64 {
                            bail!("SABR: segment itag {} length {} != {}", h.itag(), buf.len(), len);
                        }
                    }
                    self.finish_segment(h, buf, out);
                }
            }
            part::NEXT_REQUEST_POLICY => {
                let p = NextRequestPolicy::decode(data)?;
                self.set_backoff(p.backoff_time_ms.clamp(0, 60_000) as u64);
                if p.playback_cookie.is_some() {
                    self.cookie = p.playback_cookie;
                }
            }
            part::SABR_REDIRECT => {
                let url = decode_redirect(data)?;
                if !url.is_empty() {
                    let to = crate::gvhosts::redirect_target(&self.cfg.url, &url);
                    crate::gvhosts::mark_redirected(&self.cfg.url, &to);
                    self.redirected_from = Some(std::mem::replace(&mut self.cfg.url, to));
                    self.stats.redirects += 1;
                    rx.redirected = true;
                }
            }
            part::SABR_ERROR => {
                let e = SabrError::decode(data)?;
                if e.error_type.as_deref() == Some("sabr.no_available_formats") {
                    // Its other servers have them: a new session doesn't start here again.
                    crate::gvhosts::mark_avoided(&self.cfg.url);
                }
                return Err(SabrFailure::Server(format!(
                    "{} (action {}, code {:?})",
                    e.error_type.unwrap_or_default(),
                    e.action,
                    e.status_code
                ))
                .into());
            }
            part::RELOAD_PLAYER_RESPONSE => {
                let token = decode_reload_player_response(data)?;
                return Err(SabrFailure::ReloadPlayerResponse { token }.into());
            }
            part::STREAM_PROTECTION_STATUS => {
                let s = StreamProtectionStatus::decode(data)?;
                self.stats.protection_status = s.status;
                // PENDING rides along with normally served media, until the media stops (see
                // `starved`); REQUIRED ends the stream once an answer has none.
                rx.attestation_required = s.status == StreamProtectionStatus::ATTESTATION_REQUIRED;
            }
            part::SABR_CONTEXT_UPDATE => {
                let u = SabrContextUpdate::decode(data)?;
                if u.scope != SabrContextUpdate::SCOPE_REQUEST
                    && (u.write_policy != SabrContextUpdate::KEEP_EXISTING || !self.contexts.contains_key(&u.ctx_type))
                {
                    if u.send_by_default {
                        self.send_contexts.insert(u.ctx_type);
                    }
                    self.contexts.insert(u.ctx_type, u);
                }
            }
            part::SABR_CONTEXT_SENDING_POLICY => {
                let p = SabrContextSendingPolicy::decode(data)?;
                self.send_contexts.extend(p.start_policy);
                for t in p.stop_policy {
                    self.send_contexts.remove(&t);
                }
                for t in p.discard_policy {
                    self.contexts.remove(&t);
                    self.send_contexts.remove(&t);
                }
            }
            part::SABR_SEEK => {
                // The server moved the playhead (e.g. a resume token); continue from there.
                let ms = SabrSeek::decode(data)?.ms();
                self.server_moves_to(ms);
            }
            part::LIVE_METADATA if self.is_live() => {
                let m = LiveMetadata::decode(data)?;
                // An answer asked for earlier can come later: the newest segment only grows.
                if m.head_sequence >= self.live.head_sequence {
                    self.live = m;
                }
                // The server should send a SABR_SEEK for this, but does not always.
                if let Some(min) = self.live.min_seekable_ms.filter(|min| self.position() > 0 && self.player_time() < *min) {
                    self.server_moves_to(min);
                }
            }
            // UMP's own types are all small: this is another kind of answer, or a read out of step.
            t if t > 100 => {
                let head: Vec<String> = data.iter().take(16).map(|b| format!("{b:02x}")).collect();
                return Err(SabrFailure::NotUmp(format!("part {t} of {} bytes: {}", data.len(), head.join(" "))).into());
            }
            _ => {} // SELECTABLE_FORMATS, REQUEST_IDENTIFIER, END_OF_TRACK, hints...: nothing to do
        }
        Ok(())
    }

    /// The track of a format the server names. Dubbed audio repeats the original's itag: the
    /// xtags tell them apart where the server gives them.
    fn track_of(&mut self, itag: i32, xtags: Option<&str>) -> Option<&mut TrackState> {
        let xtags = xtags.filter(|x| !x.is_empty());
        self.tracks_mut().find(|t| t.fmt.itag() == itag && xtags.is_none_or(|x| x == t.fmt.id.xtags.as_deref().unwrap_or("")))
    }

    /// Whether the server names another video than this one.
    fn is_foreign(&self, video_id: Option<&str>) -> bool {
        video_id.is_some_and(|v| !v.is_empty() && !self.cfg.video_id.is_empty() && v != self.cfg.video_id)
    }

    /// The length taken for a live segment, whose header gives none.
    fn live_length_ms(&self) -> Option<i64> {
        self.cfg.live_segment_ms.map(|m| m as i64).map(|m| (m - LIVE_TOLERANCE_MS).max(m / 2))
    }

    fn finish_segment(&mut self, h: MediaHeader, data: Vec<u8>, out: &mut Vec<Segment>) {
        let itag = h.itag();
        let (start_ms, mut duration_ms) = h.timing_ms();
        let total_ms = self.cfg.duration_ms as i64;
        let live_length = self.live_length_ms();
        if live_length.is_some() && !h.is_init_seg && self.base_ms == LIVE_EDGE_MS {
            self.server_moves_to(start_ms);
        }
        let xtags = h.format_id.as_ref().and_then(|f| f.xtags.clone()).or_else(|| h.xtags.clone());
        let Some(t) = self.track_of(itag, xtags.as_deref()) else {
            return; // a companion format we did not ask for
        };
        if h.is_init_seg {
            t.initialized = true;
            if t.init_data.is_none() {
                t.index = index_of(&data);
                t.init_data = Some(data.clone());
                out.push(Segment { track: t.fmt.track, itag, sequence: 0, start_ms: 0, duration_ms: 0, data, is_init: true });
            }
            return;
        }
        let Some(seq) = h.sequence_number.map(|n| n as i64) else {
            // No sequence number: nothing to tell duplicates or buffered ranges by, so pass it on
            // as it is (counting it as number 0 would drop every later unnumbered segment).
            out.push(Segment { track: t.fmt.track, itag, sequence: 0, start_ms, duration_ms, data, is_init: false });
            return;
        };
        if t.has(seq) {
            return; // duplicate
        }
        if duration_ms <= 0 {
            // No length: a buffered range that doesn't grow has the server send the same segment
            // again for good.
            duration_ms = live_length.unwrap_or_else(|| t.end_segment.filter(|n| *n > 0 && total_ms > 0).map_or(SEGMENT_MS, |n| (total_ms / n).max(1)));
        }
        t.add(seq, start_ms, duration_ms);
        out.push(Segment { track: t.fmt.track, itag, sequence: seq, start_ms, duration_ms, data, is_init: false });
        self.has_media = true;
    }
}

/// Per-response parsing state (open segments by header id, redirect flag).
#[derive(Default)]
pub struct ResponseState {
    headers: HashMap<u32, (MediaHeader, Vec<u8>)>,
    redirected: bool,
    attestation_required: bool,
    /// Of a live stream, by itag: the first segment announced.
    first: HashMap<i32, Run>,
}

/// Watches whether an answer's media comes at least as fast as it plays.
struct CrawlWatch {
    bitrate: u64,
    since: Instant,
    bytes: u64,
}

impl CrawlWatch {
    fn new(bitrate: u64) -> Self {
        CrawlWatch { bitrate, since: Instant::now(), bytes: 0 }
    }

    /// `bytes` more came by `now`, of one of `loading` answers that share the connection.
    fn is_crawling(&mut self, bytes: u64, loading: usize, now: Instant) -> bool {
        self.bytes += bytes;
        let t = now.duration_since(self.since);
        if t < CRAWL_WINDOW {
            return false;
        }
        let crawls = ((self.bytes * 8 * loading.max(1) as u64) as f64) < self.bitrate as f64 * t.as_secs_f64();
        (self.since, self.bytes) = (now, 0);
        crawls
    }
}

fn query<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    let (_, q) = url.split_once('?')?;
    q.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key)).map(|(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sabr::ump::write_part;

    fn fmt(itag: i32, track: Track) -> SabrFormat {
        SabrFormat {
            id: FormatId { itag, lmt: 1, xtags: None },
            track,
            mime_type: if track == Track::Video { "video/mp4".into() } else { "audio/mp4".into() },
            width: 1920,
            height: if track == Track::Video { 1080 } else { 0 },
            fps: 30,
            bitrate: 1,
            approx_duration_ms: 10_000,
            audio_track_id: None,
            is_drc: false,
        }
    }

    fn stream() -> SabrStream {
        let cfg = SabrConfig {
            url: "https://x.googlevideo.com/videoplayback?a=1&rn=9".into(),
            ustreamer_config: vec![1, 2, 3],
            client: ClientInfo { client_name: 101, client_version: "1.02".into(), ..Default::default() },
            user_agent: "ua".into(),
            po_token: None,
            extra_headers: Vec::new(),
            video_id: "abc".into(),
            duration_ms: 10_000,
            live_segment_ms: None,
        };
        SabrStream::new(reqwest::blocking::Client::new(), cfg, Some(fmt(137, Track::Video)), Some(fmt(140, Track::Audio))).unwrap()
    }

    fn header(id: i64, itag: i32, init: bool, seq: i64, start: i64, dur: i64, len: usize) -> Vec<u8> {
        let mut w = Writer::new();
        w.int(1, id).string(2, "abc").int(3, itag as i64).bool(8, init);
        if !init {
            w.int(9, seq).int(11, start).int(12, dur);
        }
        w.int(14, len as i64);
        w.finish()
    }

    fn segment_parts(body: &mut Vec<u8>, id: u8, itag: i32, init: bool, seq: i64, start: i64, payload: &[u8]) {
        write_part(body, part::MEDIA_HEADER, &header(id as i64, itag, init, seq, start, 5000, payload.len()));
        let half = payload.len() / 2;
        for chunk in [&payload[..half], &payload[half..]] {
            let mut d = vec![id];
            d.extend_from_slice(chunk);
            write_part(body, part::MEDIA, &d);
        }
        write_part(body, part::MEDIA_END, &[id]);
    }

    fn run(s: &mut SabrStream, body: &[u8]) -> (Vec<Segment>, bool) {
        let mut out = Vec::new();
        let mut rx = ResponseState::default();
        for p in crate::sabr::ump::parse_all(body).unwrap() {
            s.process_part(p.ptype, &p.data, &mut rx, &mut out).unwrap();
        }
        (out, rx.redirected)
    }

    #[test]
    fn segments_ranges_end_and_seek() {
        let mut s = stream();
        assert!(s.request_url().ends_with("?a=1&rn=0"));
        let mut body = Vec::new();
        for itag in [137, 140] {
            let mut w = Writer::new();
            w.string(1, "abc").msg(2, |w| FormatId { itag, lmt: 1, xtags: None }.encode(w)).int(3, 10_000).int(4, 2);
            write_part(&mut body, part::FORMAT_INITIALIZATION_METADATA, &w.finish());
        }
        let mut w = Writer::new();
        w.int(4, 1500).bytes(7, b"cookie");
        write_part(&mut body, part::NEXT_REQUEST_POLICY, &w.finish());
        segment_parts(&mut body, 0, 137, true, 0, 0, b"VINIT");
        segment_parts(&mut body, 1, 140, true, 0, 0, b"AINIT");
        segment_parts(&mut body, 2, 137, false, 1, 0, b"video-seg-1");
        segment_parts(&mut body, 3, 140, false, 1, 0, b"audio-seg-1");
        segment_parts(&mut body, 4, 999, false, 1, 0, b"foreign"); // ignored
        let (out, _) = run(&mut s, &body);
        assert_eq!(out.len(), 4);
        assert!(out[0].is_init && out[0].data == b"VINIT");
        assert_eq!((out[2].track, out[2].sequence, out[2].data.as_slice()), (Track::Video, 1, &b"video-seg-1"[..]));
        assert_eq!(s.backoff_ms, 1500);
        assert_eq!(s.cookie.as_deref(), Some(&b"cookie"[..]));
        assert_eq!(s.player_time(), 5000);
        // Request now declares both formats selected and buffered with segment indices.
        let req = s.build_request();
        let fields: Vec<u32> = Reader::new(&req).map(|(n, _)| n).collect();
        assert_eq!(fields.iter().filter(|&&n| n == 2).count(), 2);
        assert_eq!(fields.iter().filter(|&&n| n == 3).count(), 2);

        // Duplicate seg 1 is dropped; seg 2 finishes both tracks.
        let mut body = Vec::new();
        segment_parts(&mut body, 0, 137, false, 1, 0, b"video-seg-1");
        segment_parts(&mut body, 1, 137, false, 2, 5000, b"video-seg-2");
        segment_parts(&mut body, 2, 140, false, 2, 5000, b"audio-seg-2");
        let (out, _) = run(&mut s, &body);
        assert_eq!(out.len(), 2);
        assert!(s.tracks().all(TrackState::done));
        assert_eq!(s.video.as_ref().unwrap().runs, vec![Run { first_seq: 1, last_seq: 2, start_ms: 0, end_ms: 10_000 }]);

        // Seek clears ranges and re-emits init segments.
        s.seek(5000);
        assert!(!s.is_finished());
        assert_eq!(s.player_time(), 5000);
        assert!(s.reemit_init);
        assert_eq!(s.init_segment(Track::Audio), Some(&b"AINIT"[..]));
    }

    #[test]
    fn redirect_and_errors() {
        let mut s = stream();
        let mut body = Vec::new();
        let mut w = Writer::new();
        w.string(1, "https://y.googlevideo.com/videoplayback?b=2");
        write_part(&mut body, part::SABR_REDIRECT, &w.finish());
        let (_, redirected) = run(&mut s, &body);
        assert!(redirected);
        s.rn = 3;
        assert_eq!(s.request_url(), "https://y.googlevideo.com/videoplayback?b=2&rn=3");

        let mut w = Writer::new();
        w.int(1, 3);
        let mut rx = ResponseState::default();
        s.process_part(part::STREAM_PROTECTION_STATUS, &w.finish(), &mut rx, &mut Vec::new()).unwrap();
        assert!(rx.attestation_required);
        let mut w = Writer::new();
        w.msg(1, |w| {
            w.string(1, "tok");
        });
        let e = s.process_part(part::RELOAD_PLAYER_RESPONSE, &w.finish(), &mut rx, &mut Vec::new()).unwrap_err();
        assert!(matches!(e.downcast_ref::<SabrFailure>(), Some(SabrFailure::ReloadPlayerResponse { token: Some(t) }) if t == "tok"));
    }

    #[test]
    fn failed_poll_keeps_the_init_segments_for_the_next() {
        let mut s = stream();
        let mut body = Vec::new();
        segment_parts(&mut body, 0, 137, true, 0, 0, b"VINIT");
        run(&mut s, &body);
        s.seek(5000);
        // An unusable URL fails the request before anything is sent.
        s.cfg.url = "not a url".into();
        assert!(s.poll_segments().is_err());
        assert!(s.reemit_init);
    }

    /// A media server on this PC: answers each request with the next of `answers` (content type,
    /// body), closing the connection after half of a body marked broken.
    fn server(answers: Vec<(&'static str, Vec<u8>, bool)>) -> String {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/videoplayback?a=1", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for (mime, body, broken) in answers {
                let (mut c, _) = l.accept().unwrap();
                let (mut got, mut b) = (Vec::new(), [0u8; 4096]);
                loop {
                    let n = c.read(&mut b).unwrap();
                    got.extend_from_slice(&b[..n]);
                    let text = String::from_utf8_lossy(&got).to_ascii_lowercase();
                    let Some(head) = text.find("\r\n\r\n") else { continue };
                    let len: usize = text.split("content-length: ").nth(1).unwrap().split("\r\n").next().unwrap().parse().unwrap();
                    if String::from_utf8_lossy(&got[..head]).len() == head && got.len() >= head + 4 + len {
                        break;
                    }
                }
                let _ = write!(c, "HTTP/1.1 200 OK\r\ncontent-type: {mime}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = c.write_all(if broken { &body[..body.len() / 2] } else { &body });
            }
        });
        url
    }

    const UMP: &str = "application/vnd.yt-ump";

    fn protection(status: i64) -> Vec<u8> {
        let (mut body, mut w) = (Vec::new(), Writer::new());
        w.int(1, status);
        write_part(&mut body, part::STREAM_PROTECTION_STATUS, &w.finish());
        body
    }

    fn both(seq: i64, start: i64) -> Vec<u8> {
        let mut body = Vec::new();
        segment_parts(&mut body, 0, 137, false, seq, start, b"video");
        segment_parts(&mut body, 1, 140, false, seq, start, b"audio");
        body
    }

    fn failure(e: &anyhow::Error) -> &SabrFailure {
        e.downcast_ref::<SabrFailure>().unwrap_or_else(|| panic!("{e:#}"))
    }

    /// Polls without the waits between the answers.
    fn poll(s: &mut SabrStream) -> Result<Vec<Segment>> {
        s.take_backoff_ms();
        s.poll_segments()
    }

    #[test]
    fn attestation_ends_the_stream_only_once_the_media_stops() {
        let mut s = stream();
        let mut with_media = protection(3);
        with_media.extend(both(1, 0));
        s.cfg.url = server(vec![(UMP, with_media, false), (UMP, protection(3), false)]);
        assert_eq!(poll(&mut s).unwrap().len(), 2, "the media that came along is kept");
        let e = poll(&mut s).unwrap_err();
        assert!(matches!(failure(&e), SabrFailure::AttestationRequired) && failure(&e).is_final());

        // Pending: normal while media comes and while the server paces, a wall once starved.
        let mut s = stream();
        s.cfg.duration_ms = 600_000;
        let mut a = vec![(UMP, [protection(2), both(1, 0), both(2, 5000)].concat(), false)];
        a.extend((0..8).map(|_| (UMP, protection(2), false)));
        s.cfg.url = server(a);
        s.set_player_time(Some(0));
        assert_eq!(poll(&mut s).unwrap().len(), 4);
        for _ in 0..5 {
            assert!(poll(&mut s).unwrap().is_empty(), "10 s ahead: pacing");
        }
        s.set_player_time(Some(6000));
        assert!(poll(&mut s).is_ok() && poll(&mut s).is_ok());
        assert!(matches!(failure(&poll(&mut s).unwrap_err()), SabrFailure::AttestationPending));
    }

    #[test]
    fn a_track_that_ends_short_is_the_end_and_a_stuck_one_an_error() {
        let mut s = stream(); // 10 s long
        s.cfg.url = server(std::iter::once((UMP, both(1, 0), false)).chain((0..3).map(|_| (UMP, Vec::new(), false))).collect());
        s.set_player_time(Some(4000));
        assert_eq!(poll(&mut s).unwrap().len(), 2);
        assert!(poll(&mut s).is_ok() && !s.is_finished());
        assert!(poll(&mut s).is_ok() && !s.is_finished());
        assert!(poll(&mut s).unwrap().is_empty() && s.is_finished());

        let mut s = stream();
        s.cfg.duration_ms = 600_000;
        s.cfg.url = server((0..8).map(|_| (UMP, Vec::new(), false)).collect());
        s.set_player_time(Some(0));
        for _ in 0..7 {
            assert!(poll(&mut s).unwrap().is_empty());
        }
        assert!(matches!(failure(&poll(&mut s).unwrap_err()), SabrFailure::NoProgress));
    }

    #[test]
    fn answers_that_are_not_media() {
        let mut s = stream();
        s.cfg.url = server(vec![("text/html; charset=utf-8", b"<!DOCTYPE html>".to_vec(), false), (UMP, { let mut b = Vec::new(); write_part(&mut b, 900, b"ab"); b }, false)]);
        assert!(matches!(failure(&poll(&mut s).unwrap_err()), SabrFailure::NotUmp(m) if m.starts_with("text/html")));
        assert!(matches!(failure(&poll(&mut s).unwrap_err()), SabrFailure::NotUmp(m) if m == "part 900 of 2 bytes: 61 62"));
    }

    #[test]
    fn a_broken_answer_keeps_its_whole_segments() {
        let mut s = stream();
        let mut body = both(1, 0);
        segment_parts(&mut body, 2, 137, false, 2, 5000, &vec![7; 4000]);
        s.cfg.url = server(vec![(UMP, body, true), (UMP, both(2, 5000), false)]);
        assert_eq!(poll(&mut s).unwrap().len(), 2);
        let next = poll(&mut s).unwrap();
        assert_eq!(next.iter().map(|x| x.sequence).collect::<Vec<_>>(), [2, 2]);
    }

    #[test]
    fn a_new_session_goes_on_with_what_is_buffered() {
        let mut s = stream();
        run(&mut s, &both(1, 0));
        s.cookie = Some(b"cookie".to_vec());
        s.backoff_ms = 9000;
        let pr = |video: &str, lmt: &str| {
            serde_json::json!({
                "videoDetails": { "videoId": video },
                "playerConfig": { "mediaCommonConfig": { "mediaUstreamerRequestConfig": { "videoPlaybackUstreamerConfig": "BAUG" } } },
                "streamingData": { "serverAbrStreamingUrl": "https://z.googlevideo.com/videoplayback?expire=1799999999&c=3", "adaptiveFormats": [
                    { "itag": 137, "lastModified": "1", "mimeType": "video/mp4" }, { "itag": 140, "lastModified": lmt, "mimeType": "audio/mp4" },
                ] },
            })
        };
        assert!(s.swap_session(&pr("other", "1")).is_err());
        assert!(s.swap_session(&pr("abc", "2")).is_err(), "encoded anew: other segments");
        assert!(s.cfg.url.contains("x.googlevideo"), "left as it was");
        s.swap_session(&pr("abc", "1")).unwrap();
        assert_eq!((s.expires_at(), s.cfg.ustreamer_config.as_slice()), (Some(1_799_999_999), &[4u8, 5, 6][..]));
        assert_eq!((s.backoff_ms, s.cookie.as_deref(), s.buffered_until(Track::Video)), (0, Some(&b"cookie"[..]), Some(5000)));

        let reload = SabrFailure::ReloadPlayerResponse { token: Some("t".into()) };
        assert!(reload.wants_session() && reload.reload_token() == Some("t"));
        assert!(SabrFailure::Http(403).wants_session() && !SabrFailure::Http(500).wants_session() && !SabrFailure::NoProgress.wants_session());
    }

    #[test]
    fn a_failed_host_is_left_for_the_other_or_the_one_that_redirected() {
        let _g = crate::gvhosts::hosts_lock();
        let on = |net: &str| format!("https://rr1---{net}.googlevideo.com/videoplayback?a=1");
        let redirect = |url: &str| {
            let (mut body, mut w) = (Vec::new(), Writer::new());
            w.string(1, url);
            write_part(&mut body, part::SABR_REDIRECT, &w.finish());
            body
        };
        let mut s = stream();
        s.cfg.url = on("sn-sabr-a");
        run(&mut s, &redirect(&on("sn-sabr-b")));
        assert_eq!(s.cfg.url, on("sn-sabr-b"));
        assert!(s.leave_host(HostFailure::Unanswered));
        assert_eq!(s.cfg.url, on("sn-sabr-a"), "its target failed: back where it came from");
        assert!(!s.leave_host(HostFailure::Unanswered), "nowhere left");
        // A redirect onto the failed network goes to its other host.
        let mut s = stream();
        run(&mut s, &redirect(&(on("sn-sabr-b") + "&mn=sn-sabr-b,sn-sabr-c&fvip=2")));
        assert!(s.cfg.url.starts_with("https://r2---sn-sabr-c."), "{}", s.cfg.url);
        // Unless that is the one redirecting.
        let mut s = stream();
        s.cfg.url = on("sn-sabr-c");
        run(&mut s, &redirect(&(on("sn-sabr-b") + "&mn=sn-sabr-b,sn-sabr-c&fvip=2")));
        assert!(s.cfg.url.starts_with("https://rr1---sn-sabr-b."), "{}", s.cfg.url);
    }

    #[test]
    fn foreign_media_and_missing_lengths() {
        let mut s = stream();
        s.video.as_mut().unwrap().end_segment = Some(4);
        s.audio.as_mut().unwrap().fmt.id.xtags = Some("lang=hu".into());
        let mut body = Vec::new();
        let mut seg = |id: i64, video: &str, itag: i64, xtags: &str, time: Option<TimeRange>| {
            let mut w = Writer::new();
            w.int(1, id).string(2, video).int(3, itag).int(9, 1).int(11, 2000);
            if !xtags.is_empty() {
                w.string(5, xtags);
            }
            if let Some(t) = time {
                w.msg(15, |w| t.encode(w));
            }
            write_part(&mut body, part::MEDIA_HEADER, &w.finish());
            write_part(&mut body, part::MEDIA, &[id as u8, 1, 2]);
            write_part(&mut body, part::MEDIA_END, &[id as u8]);
        };
        seg(0, "advert", 137, "", None);
        seg(1, "abc", 140, "lang=de", None);
        // A start in the time range, no length anywhere: 10 s over 4 segments.
        seg(2, "abc", 137, "", Some(TimeRange { start_ticks: 0, duration_ticks: 0, timescale: 1000 }));
        seg(3, "abc", 140, "lang=hu", Some(TimeRange { start_ticks: 9000, duration_ticks: 45_000, timescale: 9000 }));
        let (out, _) = run(&mut s, &body);
        let got: Vec<_> = out.iter().map(|x| (x.itag, x.start_ms, x.duration_ms)).collect();
        assert_eq!(got, [(137, 2000, 2500), (140, 1000, 5000)]);
    }

    #[test]
    fn a_seek_past_the_end_stays_inside() {
        let mut s = stream();
        s.seek(10_000);
        assert_eq!(s.player_time(), 9500);
        s.set_player_time(Some(99_000));
        assert_eq!(s.player_time(), 9500);
    }

    #[test]
    fn base64() {
        assert_eq!(base64_decode("aGVsbG8").unwrap(), b"hello");
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode("-_8").unwrap(), vec![0xfb, 0xff]);
    }

    fn live_stream(segment_ms: u64) -> SabrStream {
        let mut s = stream();
        s.cfg.live_segment_ms = Some(segment_ms);
        s.cfg.duration_ms = 0;
        s
    }

    fn live_meta(head: i64, min_ms: i64) -> Vec<u8> {
        let (mut body, mut w) = (Vec::new(), Writer::new());
        w.int(3, head).int(4, head * 1000).int(12, min_ms * 1000).int(13, 1_000_000);
        write_part(&mut body, part::LIVE_METADATA, &w.finish());
        body
    }

    /// A live answer: no lengths in its headers.
    fn live_answer(head: i64, seqs: std::ops::RangeInclusive<i64>, ms: i64) -> Vec<u8> {
        let mut body = live_meta(head, 0);
        for seq in seqs {
            for (id, itag) in [(0u8, 137), (1, 140)] {
                write_part(&mut body, part::MEDIA_HEADER, &header(id as i64, itag, false, seq, seq * ms, 0, 2));
                write_part(&mut body, part::MEDIA, &[id, 1, 2]);
                write_part(&mut body, part::MEDIA_END, &[id]);
            }
        }
        body
    }

    #[test]
    fn a_live_stream_starts_at_its_newest_segment_and_waits_for_the_next() {
        let mut s = live_stream(5000);
        s.seek_live();
        s.cfg.url = server(vec![(UMP, live_answer(100, 99..=100, 5000), false), (UMP, live_meta(100, 0), false), (UMP, live_answer(101, 101..=101, 5000), false)]);
        assert_eq!(s.player_time(), i64::MAX);
        assert_eq!(poll(&mut s).unwrap().len(), 4);
        assert_eq!((s.take_server_seek(), s.take_server_seek()), (Some(495_000), None));
        // Shorter than the stream's 5 s, so that the next one is never skipped.
        assert_eq!((s.player_time(), s.behind_head()), (504_900, Some(0)));
        assert!(poll(&mut s).unwrap().is_empty());
        assert!(!s.is_finished() && s.starved_streak == 0);
        assert_eq!(s.pending_backoff_ms(), 1250);
        assert_eq!(poll(&mut s).unwrap()[0].sequence, 101);
        assert_eq!(s.live_head().unwrap().head_sequence, Some(101));
    }

    #[test]
    fn a_live_playhead_before_the_seekable_range_moves_into_it() {
        let mut s = live_stream(5000);
        s.set_player_time(Some(1_000));
        run(&mut s, &live_meta(100, 60_000));
        assert_eq!((s.take_server_seek(), s.player_time()), (Some(60_000), 60_000));
        // A late answer doesn't take the newest segment back.
        run(&mut s, &live_meta(90, 0));
        assert_eq!(s.live_head().unwrap().head_sequence, Some(100));
        // Another broadcast is not gone on with.
        let pr = serde_json::json!({
            "videoDetails": { "videoId": "abc", "isLive": true },
            "streamingData": { "serverAbrStreamingUrl": "https://x.googlevideo.com/videoplayback?id=abc.2", "adaptiveFormats": [] },
            "playerConfig": { "mediaCommonConfig": { "mediaUstreamerRequestConfig": { "videoPlaybackUstreamerConfig": "AQID" } } },
        });
        s.cfg.url = "https://x.googlevideo.com/videoplayback?id=abc.1".into();
        assert!(format!("{:#}", s.swap_session(&pr).unwrap_err()).contains("another broadcast"));
    }

    #[test]
    fn short_live_segments_are_asked_for_ahead() {
        let mut s = live_stream(1000);
        s.cfg.url = server(vec![
            (UMP, live_answer(14, 10..=10, 1000), false),
            // Sent at the same time as the request for 11: the server takes them as they come.
            (UMP, live_answer(14, 11..=11, 1000), false),
            (UMP, live_answer(14, 11..=11, 1000), false),
            (UMP, live_answer(14, 11..=11, 1000), false),
            (UMP, live_answer(14, 11..=11, 1000), false),
        ]);
        s.seek(10_000);
        assert_eq!(poll(&mut s).unwrap().len(), 2);
        assert_eq!(s.stats.requests, 1);
        assert_eq!(poll(&mut s).unwrap().len(), 2);
        // 11 itself, and 12, 13, 14 ahead; 15 doesn't exist yet.
        assert_eq!(s.stats.requests, 5);
        assert!(!s.ahead.wants(&[12, 12]) && !s.ahead.wants(&[14, 14]) && s.ahead.wants(&[15, 15]));
        s.seek(10_000);
        assert!(s.ahead.wants(&[12, 12]));
    }

    /// 30 s of 5 s segments.
    fn indexed() -> SabrStream {
        let mut s = stream();
        s.cfg.duration_ms = 30_000;
        for t in s.video.iter_mut().chain(s.audio.iter_mut()) {
            t.index = (1..=6).map(|n| (n * 5000, 100)).collect();
        }
        s
    }

    #[test]
    fn what_an_answer_holds_is_told_by_the_index() {
        let index: Vec<_> = [5000, 9000, 17_000, 20_000].map(|e| (e, 1)).to_vec();
        assert_eq!([1, 2, 3, 4, 5].map(|n| after_answer(&index, n)), [3, 4, 4, 5, 5]);
        let mut s = indexed();
        assert_eq!(s.next_of_index(), Some(vec![1, 1]));
        s.seek(12_000);
        assert_eq!(s.next_of_index(), Some(vec![3, 3]));
        s.audio.as_mut().unwrap().add(0, 0, 5000);
        assert_eq!(s.next_of_index(), None, "other numbers than the index has");
        assert!(index_of(b"no init segment").is_empty());
    }

    #[test]
    fn the_next_answers_of_a_video_are_asked_for_ahead() {
        let two = |n: i64| [both(n, (n - 1) * 5000), both(n + 1, n * 5000)].concat();
        let seqs = |v: Vec<Segment>| v.iter().filter(|x| x.track == Track::Video).map(|x| x.sequence).collect::<Vec<_>>();
        let mut s = indexed();
        s.vod_ahead.forced = 2;
        s.cfg.url = server(vec![(UMP, two(1), false), (UMP, two(3), false), (UMP, two(5), false)]);
        s.set_player_time(Some(0));
        assert_eq!([(); 3].map(|_| seqs(poll(&mut s).unwrap())), [[1, 2], [3, 4], [5, 6]]);
        assert_eq!((s.stats.requests, s.stats.prefetched), (3, 2));

        // One that brought nothing is asked for again.
        let mut s = indexed();
        s.vod_ahead.forced = 2;
        s.cfg.url = server(vec![(UMP, two(1), false), (UMP, vec![], false), (UMP, two(3), false)]);
        s.set_player_time(Some(0));
        assert_eq!(seqs(poll(&mut s).unwrap()), [1, 2]);
        s.vod_ahead.max_ahead_ms = 0; // no more
        assert_eq!(seqs(poll(&mut s).unwrap()), [3, 4]);
        assert_eq!((s.stats.requests, s.stats.prefetched), (3, 0));
    }

    #[test]
    fn a_track_that_ended_before_the_playhead_is_over() {
        let mut s = stream();
        s.video.as_mut().unwrap().end_time_ms = Some(8000);
        s.audio.as_mut().unwrap().end_time_ms = Some(10_000);
        s.seek(9000);
        assert_eq!(s.tracks().map(|t| s.is_over(t)).collect::<Vec<_>>(), [true, false]);
        s.seek(7000);
        assert!(s.tracks().all(|t| !s.is_over(t)));
    }

    #[test]
    fn a_wait_counts_from_when_it_was_asked_for() {
        let mut s = stream();
        s.set_backoff(5000);
        s.backoff_at -= Duration::from_secs(3);
        assert!((1900..=2000).contains(&s.take_backoff_ms()));
        s.set_backoff(1000);
        s.backoff_at -= Duration::from_secs(3);
        assert_eq!(s.take_backoff_ms(), 0);
    }

    #[test]
    fn the_first_host_is_gone_back_to_a_few_times() {
        let _g = crate::gvhosts::hosts_lock();
        let url = "https://rr1---sn-back-a.googlevideo.com/videoplayback?a=1&mn=sn-back-a,sn-back-b&fvip=2";
        let on = |s: &SabrStream, net: &str| s.cfg.url.contains(&format!("{net}.googlevideo"));
        let mut s = stream();
        (s.home, s.cfg.url) = (url.into(), url.into());
        assert!(s.leave_host(HostFailure::Slow) && on(&s, "sn-back-b"));
        assert!(!s.leave_host(HostFailure::Slow) && on(&s, "sn-back-b"), "not for a slow one");
        assert!(s.leave_host(HostFailure::Unanswered) && on(&s, "sn-back-a"));
        assert!(!s.leave_host(HostFailure::Unanswered), "too soon");
        // One that can't be reached is left at once, and not gone back to.
        assert!(s.leave_host(HostFailure::Unreachable) && on(&s, "sn-back-b"));
        assert!(!s.leave_host(HostFailure::Unreachable) && on(&s, "sn-back-b"));
    }

    #[test]
    fn a_crawling_host_is_left_once_then_a_session_wished_for() {
        let _g = crate::gvhosts::hosts_lock();
        let t = Instant::now();
        let mut w = CrawlWatch { bitrate: 8_000_000, since: t, bytes: 0 };
        assert!(!w.is_crawling(1_000_000, 1, t + Duration::from_millis(2900)));
        assert!(!w.is_crawling(2_100_000, 1, t + Duration::from_secs(3)));
        // The next three seconds count by themselves.
        assert!(w.is_crawling(2_900_000, 1, t + Duration::from_secs(6)));
        assert!(!w.is_crawling(2_900_000, 2, t + Duration::from_secs(9)), "two share the line");
        let mut s = stream();
        s.cfg.url = "https://rr1---sn-wa.googlevideo.com/videoplayback?mn=sn-wa%2Csn-wb&fvip=3".into();
        assert!(s.crawling() && s.cfg.url.contains("r3---sn-wb") && !s.take_renewal_wish());
        assert!(!s.crawling() && s.take_renewal_wish());
        assert!(!s.crawling() && !s.take_renewal_wish(), "asked for a moment ago");
    }
}
