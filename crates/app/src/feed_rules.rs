//! **The 4K engine's start and seek decisions** (`feed::engine`), as plain functions so they can
//! be tested off the TV: the engine itself compiles for the TV only.

use std::time::Duration;

/// webOS 3 and 4 (ACB): the pipeline's `sourceInfo` declaring HDR10 for a PQ picture. VP9 carries
/// its colours in the container only, so the pipeline says "none" and the TV would stay in SDR.
/// As plx-native's `vp9_hdr` (measured on webOS 4; #7 on 3.9). None: leave it as it is.
#[cfg_attr(windows, allow(dead_code))]
pub fn hdr10_source_info(envelope: &str, color: &yt_core::demux::Color) -> Option<String> {
    if color.transfer != 16 {
        return None;
    }
    let mut v: serde_json::Value = serde_json::from_str(envelope).ok()?;
    let video = v.get_mut("video")?.as_object_mut()?;
    // The TV's own HDR declaration is never overridden.
    if video.get("hdrType").and_then(|t| t.as_str()).is_some_and(|t| t != "none") {
        return None;
    }
    video.insert("hdrType".into(), "HDR10".into());
    video.insert("mediaVui".into(), serde_json::json!({ "transferCharacteristics": color.transfer, "colorPrimaries": color.primaries, "matrixCoeffs": color.matrix }));
    video.remove("mediaSei");
    Some(v.to_string())
}

/// webOS 5+: what the TV's player is told (`setHdrInfo`) about a VP9 picture in PQ or HLG, whose
/// colours are in the container only: without it the TV stays in SDR (found on a C3). Kodi's and
/// ss4s's JSON. The mastering data is always sent, as some TVs crash without (Kodi): a P3 display of
/// 1000 cd/m2 where the file doesn't say. None for SDR.
#[cfg_attr(windows, allow(dead_code))]
pub fn hdr_info(c: &yt_core::demux::Color) -> Option<String> {
    let kind = match c.transfer {
        16 => "HDR10",
        18 => "HLG",
        _ => return None,
    };
    let l = c.light.clone().unwrap_or(yt_core::demux::Light {
        primaries: [(13_250, 34_500), (7_500, 3_000), (34_000, 16_000)],
        white: (15_635, 16_450),
        min: 1,
        max: 10_000_000,
        max_cll: 0,
        max_fall: 0,
    });
    let [g, b, r] = l.primaries;
    Some(
        serde_json::json!({
            "hdrType": kind,
            "sei": {
                "displayPrimariesX0": g.0, "displayPrimariesY0": g.1,
                "displayPrimariesX1": b.0, "displayPrimariesY1": b.1,
                "displayPrimariesX2": r.0, "displayPrimariesY2": r.1,
                "whitePointX": l.white.0, "whitePointY": l.white.1,
                "minDisplayMasteringLuminance": l.min, "maxDisplayMasteringLuminance": l.max,
                "maxContentLightLevel": l.max_cll, "maxPicAverageLightLevel": l.max_fall,
            },
            "vui": {
                "transferCharacteristics": c.transfer, "colorPrimaries": c.primaries,
                "matrixCoeffs": c.matrix, "videoFullRangeFlag": c.full_range,
            },
        })
        .to_string(),
    )
}

/// A session with 5.1 sound that ended with `err` is started again in stereo: the TV's player
/// refused it. Not for the network's errors, a decoder taken by another app or a player that hangs.
#[cfg_attr(windows, allow(dead_code))]
pub fn stereo_instead(surround: bool, err: &str) -> bool {
    surround && err.starts_with("The TV's video player") && err.contains("refus")
}

/// How far the fetchers read ahead of the playhead, and how many bytes a lane may hold.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadAhead {
    /// Content time.
    pub ns: i64,
    pub video_bytes: usize,
    pub audio_bytes: usize,
}

#[cfg_attr(windows, allow(dead_code))]
impl ReadAhead {
    /// 4K VP9 runs ~2.5 MB/s; 4K60 HDR AV1 averages 3.5 MB/s with 6.7 s segments of up to 54 MB,
    /// so 48 MB held barely one of them.
    const NORMAL: ReadAhead = ReadAhead { ns: 30_000_000_000, video_bytes: 80 << 20, audio_bytes: 6 << 20 };
    /// webOS 3: the TV killed the app for its memory in 4K60 HDR. These held on a 2017 OLED (#7).
    /// The segment under way still comes on top.
    const WEBOS3: ReadAhead = ReadAhead { ns: 8_000_000_000, video_bytes: 12 << 20, audio_bytes: 2 << 20 };

    pub fn of(webos3: bool) -> ReadAhead {
        if webos3 { Self::WEBOS3 } else { Self::NORMAL }
    }

    /// Hard ceilings for the SABR lanes: one may pass its cap (not these) while the other is empty.
    pub fn video_hard(&self) -> usize {
        self.video_bytes + self.video_bytes / 2
    }

    pub fn audio_hard(&self) -> usize {
        2 * self.audio_bytes
    }
}

/// Buffer this much video and audio (paused) before Play, after a Load or a seek.
pub const PRIME_NS: i64 = 700_000_000;
pub const PRIME_AUDIO_NS: i64 = 300_000_000;
/// ...or start anyway once this much video is buffered (audioless / starved audio)...
pub const PRIME_VIDEO_MAX_NS: i64 = 2_500_000_000;
/// ...but with an audio track, only after waiting this long for its first audio: video
/// downloads faster, and Play without audio left the picture without its clock (about one start
/// in ten on the C3; after a reload it ran at about 3x).
pub const PRIME_AUDIO_WAIT: Duration = Duration::from_secs(8);
/// How long a seek may wait for the first video unit of its generation (slow networks included).
pub const SEEK_LANDING_TIMEOUT: Duration = Duration::from_secs(30);

/// What priming has buffered so far.
#[derive(Clone, Copy, Debug, Default)]
pub struct Prime {
    pub has_audio: bool,
    /// Video and audio buffered past the start point (ns).
    pub video_ns: i64,
    pub audio_ns: i64,
    /// Any video / audio unit fed at all.
    pub any_video: bool,
    pub any_audio: bool,
    /// The audio is fed to its end (it may stop before the picture does, or before a seek's target).
    pub audio_done: bool,
    /// Both tracks are fed to their end (a short clip, or the end of the video).
    pub all_fed: bool,
    /// The pipeline takes no more video for now (a seek whose keyframe lies far before its target
    /// fills it with video that is decoded but not shown).
    pub pipeline_full: bool,
    /// Time since priming began.
    pub waited: Duration,
}

/// Whether priming may end and Play be sent: enough of both tracks; or a lot of video with the
/// audio started (or given up on); or everything fed.
pub fn primed(p: Prime) -> bool {
    let audio_ready_or_given_up = !p.has_audio || p.any_audio || p.audio_done || p.waited > PRIME_AUDIO_WAIT;
    (p.video_ns >= PRIME_NS && (!p.has_audio || p.audio_done || p.audio_ns >= PRIME_AUDIO_NS))
        || (p.video_ns >= PRIME_VIDEO_MAX_NS && audio_ready_or_given_up)
        || (p.all_fed && p.any_video)
        || (p.pipeline_full && p.any_video && audio_ready_or_given_up)
}

/// A seek waiting for its first video unit: keep waiting, or give up with the reason.
pub fn landing_wait(video_drained: bool, waited: Duration) -> Result<(), &'static str> {
    if video_drained {
        Err("no video after the seek target")
    } else if waited > SEEK_LANDING_TIMEOUT {
        Err("timed out waiting for media after a seek")
    } else {
        Ok(())
    }
}

/// No new picture for this long while playing: the picture has stalled.
pub const STALL_AFTER: Duration = Duration::from_millis(700);
/// A rebuffering pause ends once this much video is fed past the picture (or all of it is).
pub const REBUFFER_TARGET_NS: i64 = 3_000_000_000;
/// How much further than usual the feed may run while the picture is stalled with media at hand.
pub const STALL_EXTRA_MAX_NS: i64 = 4_000_000_000;

/// Where a live stream starts: `asked` (a restart where the viewer was, a remembered place; 0:
/// none) when that is clearly behind live and YouTube still has it (12 hours), else a little
/// behind the newest segment (`edge_ns`).
pub fn live_start(asked_ns: i64, edge_ns: i64, delay_ns: i64) -> i64 {
    const NEAR_LIVE_NS: i64 = 30_000_000_000;
    const KEPT_NS: i64 = 12 * 3600 * 1_000_000_000;
    let at_edge = (edge_ns - delay_ns).max(0);
    if asked_ns > 0 && asked_ns < at_edge - NEAR_LIVE_NS && asked_ns > at_edge - KEPT_NS { asked_ns } else { at_edge }
}

/// What to do about a picture that has not moved for `stalled_for` while playing.
#[derive(Debug, PartialEq)]
pub enum Stall {
    Fine,
    /// The download has media: the feed limit, which follows the picture, held it back. Feed
    /// this much further than the limit (it grows with the stall).
    FeedFurther(i64),
    /// The download has run dry: pause audio and video together until enough is buffered. A
    /// pipeline that kept its clock running (it is loaded as a live one) played the audio on and
    /// showed the video seconds late afterwards: the picture froze and then ran out of sync.
    Rebuffer,
}

/// Rebuffering only with less than this fed past the picture: a video of a few still pictures
/// (long frames) has seconds fed ahead of a picture that rightly does not move.
pub const REBUFFER_BELOW_NS: i64 = 500_000_000;

pub fn stall(stalled_for: Duration, download_empty: bool, video_ahead_ns: i64) -> Stall {
    if stalled_for < STALL_AFTER {
        Stall::Fine
    } else if download_empty && video_ahead_ns < REBUFFER_BELOW_NS {
        Stall::Rebuffer
    } else {
        Stall::FeedFurther((stalled_for.as_nanos() as i64).min(STALL_EXTRA_MAX_NS))
    }
}

/// Whether a rebuffering pause may end: enough video fed past the picture, all of it, or as
/// much as the pipeline takes (some video ahead and the pipeline full).
pub fn rebuffered(video_ahead_ns: i64, all_fed: bool, pipeline_full: bool) -> bool {
    all_fed || video_ahead_ns >= REBUFFER_TARGET_NS || (pipeline_full && video_ahead_ns > 0)
}

/// Two rebufferings within this time: the connection cannot carry this quality.
pub const SLOW_WINDOW_MS: u64 = 60_000;

/// Counts rebufferings; `note` says when the video should drop a quality step.
#[derive(Default)]
pub struct SlowWatch {
    last: Option<u64>,
}

impl SlowWatch {
    /// A rebuffering began at `now_ms`: true when it is the second within [`SLOW_WINDOW_MS`].
    pub fn note(&mut self, now_ms: u64) -> bool {
        let slow = self.last.is_some_and(|t| now_ms.saturating_sub(t) <= SLOW_WINDOW_MS);
        self.last = Some(now_ms);
        slow
    }
}

/// The quality steps (the short side of the picture) a too slow video drops through.
pub const QUALITY_STEPS: [u32; 6] = [2160, 1440, 1080, 720, 480, 360];

/// The next step below a picture of `width` x `height` (its short side), if any.
pub fn lower_quality(width: u32, height: u32) -> Option<u32> {
    let short = if width > 0 && height > 0 { width.min(height) } else { height.max(width) };
    QUALITY_STEPS.into_iter().find(|q| *q < short.saturating_sub(8))
}

#[cfg(test)]
mod slow_tests {
    use super::*;

    #[test]
    fn a_live_stream_starts_where_it_was_left_only_clearly_behind_live() {
        const S: i64 = 1_000_000_000;
        assert_eq!(live_start(0, 1000 * S, 12 * S), 988 * S);
        assert_eq!(live_start(400 * S, 1000 * S, 12 * S), 400 * S, "rewound: stays there");
        assert_eq!(live_start(970 * S, 1000 * S, 12 * S), 988 * S, "was at the live edge");
        assert_eq!(live_start(5000 * S, 1000 * S, 12 * S), 988 * S, "past the edge");
        assert_eq!(live_start(0, 5 * S, 12 * S), 0);
        assert_eq!(live_start(400 * S, 100_000 * S, 12 * S), 99_988 * S, "no longer there");
    }

    #[test]
    fn audio_that_ended_is_not_waited_for() {
        let p = Prime { has_audio: true, video_ns: PRIME_NS, any_video: true, ..Default::default() };
        assert!(!primed(p));
        assert!(primed(Prime { audio_done: true, ..p }));
    }

    #[test]
    fn two_rebufferings_within_a_minute_mean_too_slow() {
        let mut w = SlowWatch::default();
        assert!(!w.note(1_000), "one is a hiccup");
        assert!(w.note(40_000));
        let mut w = SlowWatch::default();
        assert!(!w.note(0));
        assert!(!w.note(61_000), "a minute apart: still fine");
        assert!(w.note(100_000));
    }

    #[test]
    fn the_quality_drops_one_step_at_a_time() {
        assert_eq!(lower_quality(3840, 2160), Some(1440));
        assert_eq!(lower_quality(2560, 1440), Some(1080));
        assert_eq!(lower_quality(1920, 1080), Some(720));
        assert_eq!(lower_quality(1920, 1036), Some(720), "a cropped 1080p");
        assert_eq!(lower_quality(1080, 1920), Some(720), "portrait: its short side");
        assert_eq!(lower_quality(640, 360), None, "nothing lower");
        assert_eq!(lower_quality(0, 0), None);
    }
}

#[cfg(test)]
mod stall_tests {
    use super::*;

    #[test]
    fn a_short_gap_between_pictures_is_fine() {
        assert_eq!(stall(Duration::from_millis(300), true, 0), Stall::Fine);
        assert_eq!(stall(Duration::from_millis(699), false, 0), Stall::Fine);
    }

    #[test]
    fn a_stall_with_an_empty_download_pauses_both_tracks() {
        assert_eq!(stall(Duration::from_millis(800), true, 100_000_000), Stall::Rebuffer);
    }

    #[test]
    fn a_still_picture_with_video_fed_ahead_is_not_rebuffered() {
        assert_eq!(stall(Duration::from_millis(1200), true, 1_500_000_000), Stall::FeedFurther(1_200_000_000));
    }

    #[test]
    fn a_stall_with_media_at_hand_feeds_further_up_to_a_cap() {
        assert_eq!(stall(Duration::from_millis(1000), false, 0), Stall::FeedFurther(1_000_000_000));
        assert_eq!(stall(Duration::from_secs(60), false, 0), Stall::FeedFurther(STALL_EXTRA_MAX_NS));
    }

    #[test]
    fn rebuffering_ends_with_three_seconds_ahead_or_at_the_end() {
        assert!(!rebuffered(2_999_000_000, false, false));
        assert!(rebuffered(3_000_000_000, false, false));
        assert!(rebuffered(0, true, false));
        // The pipeline takes no more: waiting for the full three seconds would never end.
        assert!(rebuffered(1_200_000_000, false, true));
        assert!(!rebuffered(0, false, true));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webos_3_reads_less_ahead() {
        let (old, new) = (ReadAhead::of(true), ReadAhead::of(false));
        assert_eq!((new.video_bytes, new.video_hard(), new.audio_hard()), (80 << 20, 120 << 20, 12 << 20));
        assert_eq!((old.video_bytes, old.video_hard(), old.audio_hard()), (12 << 20, 18 << 20, 4 << 20));
        // Still more than playback waits for before it starts.
        assert!(old.ns > PRIME_VIDEO_MAX_NS);
    }

    #[test]
    fn a_refused_surround_track_falls_back_to_stereo() {
        assert!(stereo_instead(true, "The TV's video player refused this video: error 601 x"));
        assert!(stereo_instead(true, "The TV's video player kept refusing the video's data"));
        assert!(!stereo_instead(false, "The TV's video player refused this video"));
        for other in ["The TV's video player stopped responding. Restart ytnative.", "the TV took the video decoder back", "itag 380: HTTP 403"] {
            assert!(!stereo_instead(true, other), "{other}");
        }
    }

    #[test]
    fn the_player_is_told_about_vp9_hdr() {
        let mut c = yt_core::demux::Color { primaries: 9, transfer: 16, matrix: 9, ..Default::default() };
        let v: serde_json::Value = serde_json::from_str(&hdr_info(&c).unwrap()).unwrap();
        assert_eq!((v["hdrType"].as_str(), v["sei"]["maxDisplayMasteringLuminance"].as_i64(), v["vui"]["videoFullRangeFlag"].as_bool()), (Some("HDR10"), Some(10_000_000), Some(false)));
        c.light = Some(yt_core::demux::Light { primaries: [(1, 2), (3, 4), (5, 6)], max: 40_000_000, max_cll: 900, ..Default::default() });
        let v: serde_json::Value = serde_json::from_str(&hdr_info(&c).unwrap()).unwrap();
        assert_eq!((v["sei"]["displayPrimariesX0"].as_i64(), v["sei"]["displayPrimariesY2"].as_i64(), v["sei"]["maxContentLightLevel"].as_i64()), (Some(1), Some(6), Some(900)));
        c.transfer = 18;
        assert!(hdr_info(&c).unwrap().contains("\"HLG\""));
        c.transfer = 1;
        assert!(hdr_info(&c).is_none());
    }

    #[test]
    fn a_pq_picture_is_declared_hdr10() {
        let env = r#"{"context":"_x","content":"movie","video":{"frameRate":0,"width":3840,"height":2160,"hdrType":"none"}}"#;
        let color = |transfer| yt_core::demux::Color { primaries: 9, transfer, matrix: 9, ..Default::default() };
        let v: serde_json::Value = serde_json::from_str(&hdr10_source_info(env, &color(16)).unwrap()).unwrap();
        assert_eq!((v["video"]["hdrType"].as_str(), v["video"]["mediaVui"]["transferCharacteristics"].as_i64()), (Some("HDR10"), Some(16)));
        assert_eq!((v["context"].as_str(), v["video"]["width"].as_i64()), (Some("_x"), Some(3840)));
        // SDR and HLG are left alone, as are the TV's own declaration and anything unknown.
        assert!(hdr10_source_info(env, &color(1)).is_none() && hdr10_source_info(env, &color(18)).is_none());
        assert!(hdr10_source_info(&env.replace("none", "HDR10"), &color(16)).is_none());
        assert!(hdr10_source_info("no json", &color(16)).is_none() && hdr10_source_info("{}", &color(16)).is_none());
    }

    const MS: i64 = 1_000_000;

    fn p() -> Prime {
        Prime { has_audio: true, ..Default::default() }
    }

    #[test]
    fn play_waits_for_both_tracks() {
        assert!(!primed(p()));
        assert!(!primed(Prime { video_ns: 700 * MS, ..p() }), "video alone is not enough");
        assert!(primed(Prime { video_ns: 700 * MS, audio_ns: 300 * MS, any_video: true, any_audio: true, ..p() }));
        assert!(!primed(Prime { video_ns: 699 * MS, audio_ns: 5000 * MS, any_audio: true, ..p() }));
    }

    #[test]
    fn a_lot_of_video_starts_once_the_audio_has_begun() {
        let lots = Prime { video_ns: 2500 * MS, any_video: true, ..p() };
        assert!(!primed(lots), "no audio yet: the picture would have no clock");
        assert!(primed(Prime { any_audio: true, audio_ns: 100 * MS, ..lots }));
        assert!(!primed(Prime { waited: Duration::from_secs(7), ..lots }));
        assert!(primed(Prime { waited: Duration::from_secs(9), ..lots }), "audio given up on after 8 s");
        // A seek far past its keyframe: the pipeline fills before the target is reached.
        let full = Prime { video_ns: -2000 * MS, any_video: true, pipeline_full: true, ..p() };
        assert!(!primed(full), "waits for the first audio");
        assert!(primed(Prime { any_audio: true, ..full }));
    }

    #[test]
    fn a_video_without_audio_needs_video_only() {
        assert!(primed(Prime { has_audio: false, video_ns: 700 * MS, any_video: true, ..Default::default() }));
    }

    #[test]
    fn a_short_clip_fed_to_its_end_starts_whatever_its_length() {
        assert!(primed(Prime { video_ns: 200 * MS, audio_ns: 200 * MS, any_video: true, any_audio: true, all_fed: true, ..p() }));
        assert!(!primed(Prime { all_fed: true, ..p() }), "nothing to show at all");
    }

    #[test]
    fn a_seek_waits_up_to_30_seconds_for_its_keyframe() {
        assert_eq!(landing_wait(false, Duration::from_secs(29)), Ok(()));
        assert!(landing_wait(false, Duration::from_secs(31)).is_err());
        assert!(landing_wait(true, Duration::ZERO).is_err(), "nothing more will come");
    }
}
