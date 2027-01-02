//! Format choice for the Feed engine.
//!
//! Rules (webOS findings, see `docs/feed-engine.md`): YouTube's > 1080p formats are VP9/AV1 only
//! in practice, and webOS 10 refuses H.264 declared at 4K, so H.264 is only ever chosen up to
//! 1080p; above that VP9 or AV1. Audio: Opus (251) next to VP9/AV1, AAC (140) next to H.264,
//! each falling back to the other; AAC first for every codec on webOS 3 (`prefer_aac`).
//! With `surround`, a Dolby 5.1 track of the same language comes before all of them.

use crate::sabr::formats::{audio_codec, best_audio_of_track, video_codec, AudioCodec, VideoCodec};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub max_height: u32,
    /// Preferred codec; others are used when they reach a higher resolution (within the cap).
    pub codec: VideoCodec,
    /// Consider HDR (PQ/HLG) formats, and prefer them at equal height.
    pub allow_hdr: bool,
    /// With `allow_hdr`: HLG formats too. False on the webOS 3 and 4 sets, whose VP9 is only
    /// told to be HDR10.
    pub allow_hlg: bool,
    /// False on a TV with no AV1 decoder (the webOS 4 sets): AV1 formats are never chosen.
    pub allow_av1: bool,
    /// AAC next to VP9 and AV1 too: webOS 3 plays no Opus here, and its picture stalls with it (#7).
    pub prefer_aac: bool,
    /// Dolby Digital 5.1 when the audio track has it (the "Surround sound" setting): plain Dolby
    /// Digital first, which every TV, soundbar and optical cable takes.
    pub surround: bool,
    /// Only formats with a direct `url` (ranged mode); false for SABR.
    pub need_url: bool,
    /// The audio track to play (`audioTrack.id`); `None`: the default (original) one.
    pub audio_track: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Choice {
    pub video: Value,
    pub audio: Option<Value>,
    pub video_codec: VideoCodec,
    pub audio_codec: Option<AudioCodec>,
}

impl Choice {
    pub fn video_itag(&self) -> i32 {
        self.video["itag"].as_i64().unwrap_or(0) as i32
    }
    pub fn audio_itag(&self) -> Option<i32> {
        self.audio.as_ref().and_then(|a| a["itag"].as_i64()).map(|i| i as i32)
    }
    /// The sound is Dolby 5.1.
    pub fn surround(&self) -> bool {
        matches!(self.audio_codec, Some(AudioCodec::Ac3 | AudioCodec::Eac3))
    }
}

fn n(f: &Value, k: &str) -> u64 {
    f[k].as_u64().or_else(|| f[k].as_str().and_then(|s| s.parse().ok())).unwrap_or(0)
}

pub fn is_hdr(f: &Value) -> bool {
    f["colorInfo"]["transferCharacteristics"].as_str().is_some_and(|t| t.contains("2084"))
        || is_hlg(f)
        || f["qualityLabel"].as_str().is_some_and(|q| q.contains("HDR"))
}

pub fn is_hlg(f: &Value) -> bool {
    f["colorInfo"]["transferCharacteristics"].as_str().is_some_and(|t| t.contains("HLG") || t.contains("B67"))
}

/// Highest cap a codec may be chosen at.
pub fn codec_cap(codec: VideoCodec, max_height: u32) -> u32 {
    match codec {
        VideoCodec::H264 => max_height.min(1080),
        _ => max_height,
    }
}

fn best_of(adaptive: &[Value], codec: VideoCodec, r: &Request) -> Option<Value> {
    let cap = codec_cap(codec, r.max_height) as u64;
    adaptive
        .iter()
        .filter(|f| video_codec(f) == Some(codec))
        .filter(|f| !r.need_url || f["url"].is_string())
        .filter(|f| r.allow_hdr || !is_hdr(f))
        .filter(|f| r.allow_hlg || !is_hlg(f))
        // The short side is the rung (a vertical 1080p video is 1080x1920).
        .filter(|f| crate::mpd::rung(f) <= cap)
        .max_by_key(|f| (crate::mpd::rung(f), n(f, "fps"), r.allow_hdr && is_hdr(f), n(f, "bitrate")))
        .cloned()
}

/// Picks the video and audio formats.
pub fn choose(adaptive: &[Value], r: Request) -> Option<Choice> {
    let mut order = vec![r.codec];
    let rest: &[VideoCodec] = if r.max_height > 1080 {
        &[VideoCodec::Vp9, VideoCodec::Av1, VideoCodec::H264]
    } else {
        &[VideoCodec::H264, VideoCodec::Vp9, VideoCodec::Av1]
    };
    for c in rest {
        if !order.contains(c) {
            order.push(*c);
        }
    }
    // Highest resolution wins; at equal height an HDR format (when allowed) beats SDR, AV1 HDR
    // beating VP9 HDR (AV1 carries its colour description in the bitstream, so the TV can switch
    // to HDR from the stream alone; VP9 keeps it in the container), then the earlier codec in
    // `order` (the requested one first). Frame rate only ranks formats within one codec.
    let hdr_rank = |f: &Value, c: VideoCodec| match (r.allow_hdr && is_hdr(f), c) {
        (true, VideoCodec::Av1) => 2,
        (true, _) => 1,
        _ => 0,
    };
    let mut best: Option<((u64, u8), Value, VideoCodec)> = None;
    for c in &order {
        if *c == VideoCodec::Av1 && !r.allow_av1 {
            continue;
        }
        if let Some(f) = best_of(adaptive, *c, &r) {
            let rank = (crate::mpd::rung(&f), hdr_rank(&f, *c));
            if best.as_ref().map_or(true, |(br, _, _)| rank > *br) {
                best = Some((rank, f, *c));
            }
        }
    }
    let (_, video, vc) = best?;
    let prefs = match vc {
        _ if r.prefer_aac => [AudioCodec::Aac, AudioCodec::Opus],
        VideoCodec::H264 => [AudioCodec::Aac, AudioCodec::Opus],
        _ => [AudioCodec::Opus, AudioCodec::Aac],
    };
    let dolby: &[AudioCodec] = if r.surround { &[AudioCodec::Ac3, AudioCodec::Eac3] } else { &[] };
    let audio = dolby.iter().chain(&prefs).find_map(|ac| {
        let usable: Vec<Value> = adaptive.iter().filter(|f| !r.need_url || f["url"].is_string()).cloned().collect();
        best_audio_of_track(&usable, *ac, r.audio_track.as_deref()).cloned()
    });
    let audio_codec = audio.as_ref().and_then(audio_codec);
    Some(Choice { video, audio, video_codec: vc, audio_codec })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fmts() -> Vec<Value> {
        vec![
            json!({"itag":137,"url":"u","mimeType":"video/mp4; codecs=\"avc1.640028\"","height":1080,"fps":30,"bitrate":4000000}),
            json!({"itag":299,"url":"u","mimeType":"video/mp4; codecs=\"avc1.64002a\"","height":1080,"fps":60,"bitrate":6000000}),
            json!({"itag":266,"url":"u","mimeType":"video/mp4; codecs=\"avc1.640033\"","height":2160,"fps":30,"bitrate":16000000}),
            json!({"itag":303,"url":"u","mimeType":"video/webm; codecs=\"vp9\"","height":1080,"fps":60,"bitrate":4000000}),
            json!({"itag":315,"url":"u","mimeType":"video/webm; codecs=\"vp9\"","height":2160,"fps":60,"bitrate":20000000}),
            json!({"itag":337,"url":"u","mimeType":"video/webm; codecs=\"vp09.02.51.10.01.09.16.09.00\"","height":2160,"fps":60,"bitrate":25000000,"colorInfo":{"transferCharacteristics":"COLOR_TRANSFER_CHARACTERISTICS_SMPTEST2084"}}),
            json!({"itag":401,"url":"u","mimeType":"video/mp4; codecs=\"av01.0.12M.08\"","height":2160,"fps":30,"bitrate":12000000}),
            json!({"itag":140,"url":"u","mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":130000}),
            json!({"itag":251,"url":"u","mimeType":"audio/webm; codecs=\"opus\"","bitrate":140000}),
        ]
    }

    fn req(max_height: u32, codec: VideoCodec) -> Request {
        Request { max_height, codec, allow_hdr: false, allow_hlg: true, allow_av1: true, prefer_aac: false, surround: false, need_url: true, audio_track: None }
    }

    #[test]
    fn h264_never_above_1080() {
        let c = choose(&fmts(), req(2160, VideoCodec::H264)).unwrap();
        // H.264 is capped at 1080p, so the 2160p VP9 wins on resolution.
        assert_eq!((c.video_itag(), c.audio_itag()), (315, Some(251)));
        let c = choose(&fmts(), req(1080, VideoCodec::H264)).unwrap();
        assert_eq!((c.video_itag(), c.audio_itag()), (299, Some(140)));
    }

    #[test]
    fn preferred_codec_wins_ties_and_av1_at_4k() {
        let c = choose(&fmts(), req(1080, VideoCodec::Vp9)).unwrap();
        assert_eq!(c.video_itag(), 303);
        // Equal height: the requested codec wins even at a lower frame rate.
        let c = choose(&fmts(), req(2160, VideoCodec::Av1)).unwrap();
        assert_eq!((c.video_itag(), c.audio_itag()), (401, Some(251)));
        // A higher resolution in another codec beats the preference.
        let c = choose(&fmts(), req(1440, VideoCodec::Av1)).unwrap();
        assert_eq!(c.video_itag(), 303);
    }

    #[test]
    fn surround_only_when_asked_and_in_the_same_language() {
        let a = |itag: i32, c: &str, id: &str, def: bool| json!({"itag":itag,"url":"u","mimeType":format!("audio/mp4; codecs=\"{c}\""),"bitrate":384000,"audioTrack":{"id":id,"audioIsDefault":def}});
        let mut f: Vec<Value> = fmts().into_iter().filter(|f| f["mimeType"].as_str().unwrap().starts_with("video")).collect();
        f.extend([a(140, "mp4a.40.2", "en.4", true), a(140, "mp4a.40.2", "de.3", false), a(328, "ec-3", "en.4", true), a(380, "ac-3", "en.4", true)]);
        let mut r = req(2160, VideoCodec::Vp9);
        let c = choose(&f, r.clone()).unwrap();
        assert_eq!((c.audio_itag(), c.surround()), (Some(140), false));
        r.surround = true;
        let c = choose(&f, r.clone()).unwrap();
        assert_eq!((c.audio_itag(), c.surround()), (Some(380), true));
        // Only Dolby Digital Plus.
        let plus: Vec<Value> = f.iter().filter(|f| f["itag"] != 380).cloned().collect();
        assert_eq!(choose(&plus, r.clone()).unwrap().audio_itag(), Some(328));
        // The dub has stereo only: stereo in its language, not 5.1 in another.
        r.audio_track = Some("de.3".into());
        let c = choose(&f, r.clone()).unwrap();
        assert_eq!((c.audio_itag(), c.audio.unwrap()["audioTrack"]["id"].as_str()), (Some(140), Some("de.3")));
        // No 5.1 at all.
        r.audio_track = None;
        assert_eq!(choose(&fmts(), r).unwrap().audio_itag(), Some(251));
    }

    #[test]
    fn hdr_only_when_allowed() {
        let mut r = req(2160, VideoCodec::Vp9);
        assert_eq!(choose(&fmts(), r.clone()).unwrap().video_itag(), 315);
        r.allow_hdr = true;
        assert_eq!(choose(&fmts(), r.clone()).unwrap().video_itag(), 337);
        // AV1 HDR at the same height wins over VP9 HDR.
        let mut f = fmts();
        f.push(json!({"itag":701,"url":"u","mimeType":"video/mp4; codecs=\"av01.0.13M.10.0.110.09.16.09.0\"","height":2160,"fps":60,"bitrate":20000000,"colorInfo":{"transferCharacteristics":"COLOR_TRANSFER_CHARACTERISTICS_SMPTEST2084"}}));
        assert_eq!(choose(&f, r.clone()).unwrap().video_itag(), 701);
        r.allow_hdr = false;
        assert_eq!(choose(&f, r).unwrap().video_itag(), 315);
    }

    #[test]
    fn no_av1_without_a_decoder() {
        let mut f = fmts();
        f.push(json!({"itag":701,"url":"u","mimeType":"video/mp4; codecs=\"av01.0.13M.10.0.110.09.16.09.0\"","height":2160,"fps":60,"bitrate":20000000,"colorInfo":{"transferCharacteristics":"COLOR_TRANSFER_CHARACTERISTICS_SMPTEST2084"}}));
        let mut r = req(2160, VideoCodec::Vp9);
        r.allow_hdr = true;
        r.allow_av1 = false;
        assert_eq!(choose(&f, r).unwrap().video_itag(), 337);
        // Preferred AV1 on such a set: the best other codec.
        let mut r = req(2160, VideoCodec::Av1);
        r.allow_av1 = false;
        assert_eq!(choose(&f, r).unwrap().video_itag(), 315);
    }

    #[test]
    fn webos_3_takes_aac_and_no_hlg() {
        let mut r = req(2160, VideoCodec::Vp9);
        r.prefer_aac = true;
        let c = choose(&fmts(), r.clone()).unwrap();
        assert_eq!((c.video_itag(), c.audio_itag()), (315, Some(140)));
        // Without an AAC format Opus is still better than silence.
        let no_aac: Vec<Value> = fmts().into_iter().filter(|f| f["itag"] != 140).collect();
        assert_eq!(choose(&no_aac, r.clone()).unwrap().audio_itag(), Some(251));
        // An HLG video plays its SDR format, an HDR10 one its HDR format.
        (r.allow_hdr, r.allow_hlg) = (true, false);
        assert_eq!(choose(&fmts(), r.clone()).unwrap().video_itag(), 337);
        let mut hlg = fmts();
        for f in hlg.iter_mut().filter(|f| f["itag"] == 337) {
            f["colorInfo"]["transferCharacteristics"] = "COLOR_TRANSFER_CHARACTERISTICS_ARIB_STD_B67".into();
        }
        assert_eq!(choose(&hlg, r.clone()).unwrap().video_itag(), 315);
        r.allow_hlg = true;
        assert_eq!(choose(&hlg, r).unwrap().video_itag(), 337);
    }

    #[test]
    fn need_url_filters_sabr_only_formats() {
        let mut f = fmts();
        for x in &mut f {
            if x["itag"] == 299 || x["itag"] == 140 {
                x.as_object_mut().unwrap().remove("url");
            }
        }
        let c = choose(&f, req(1080, VideoCodec::H264)).unwrap();
        assert_eq!((c.video_itag(), c.audio_itag()), (137, Some(251)));
        let mut r = req(1080, VideoCodec::H264);
        r.need_url = false;
        assert_eq!(choose(&f, r).unwrap().video_itag(), 299);
    }
}
