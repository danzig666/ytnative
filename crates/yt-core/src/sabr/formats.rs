//! Format selection over a `/player` response's `streamingData.adaptiveFormats` (works for SABR-only
//! responses too: formats carry itag/lastModified/xtags even when they have no `url`).

use super::proto::{FormatId, Reader};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track {
    Video,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    Vp9,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Aac,
    Opus,
    /// Dolby Digital (itag 380), 5.1.
    Ac3,
    /// Dolby Digital Plus (itag 328), 5.1.
    Eac3,
}

/// One adaptive format as SABR needs it.
#[derive(Debug, Clone)]
pub struct SabrFormat {
    pub id: FormatId,
    pub track: Track,
    /// e.g. `video/mp4; codecs="avc1.640028"`.
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u64,
    pub approx_duration_ms: u64,
    pub audio_track_id: Option<String>,
    pub is_drc: bool,
}

impl SabrFormat {
    pub fn from_json(f: &Value) -> Option<SabrFormat> {
        let mime = f["mimeType"].as_str()?.to_string();
        let track = if mime.starts_with("video/") {
            Track::Video
        } else if mime.starts_with("audio/") {
            Track::Audio
        } else {
            return None;
        };
        let num = |k: &str| f[k].as_u64().or_else(|| f[k].as_str().and_then(|s| s.parse().ok()));
        Some(SabrFormat {
            id: FormatId {
                itag: f["itag"].as_i64()? as i32,
                lmt: num("lastModified").unwrap_or(0),
                xtags: f["xtags"].as_str().map(str::to_string),
            },
            track,
            mime_type: mime,
            width: num("width").unwrap_or(0) as u32,
            height: num("height").unwrap_or(0) as u32,
            fps: num("fps").unwrap_or(0) as u32,
            bitrate: num("bitrate").unwrap_or(0),
            approx_duration_ms: num("approxDurationMs").unwrap_or(0),
            audio_track_id: f["audioTrack"]["id"].as_str().map(str::to_string),
            is_drc: f["isDrc"].as_bool().unwrap_or(false),
        })
    }

    pub fn itag(&self) -> i32 {
        self.id.itag
    }

    /// True for WebM (VP9/Opus) formats, false for MP4.
    pub fn is_webm(&self) -> bool {
        self.mime_type.contains("/webm")
    }
}

fn codecs(f: &Value) -> &str {
    f["mimeType"].as_str().unwrap_or("")
}

pub fn video_codec(f: &Value) -> Option<VideoCodec> {
    let m = codecs(f);
    if !m.starts_with("video/") {
        return None;
    }
    if m.contains("avc1") {
        Some(VideoCodec::H264)
    } else if m.contains("vp9") || m.contains("vp09") {
        Some(VideoCodec::Vp9)
    } else if m.contains("av01") {
        Some(VideoCodec::Av1)
    } else {
        None
    }
}

pub fn audio_codec(f: &Value) -> Option<AudioCodec> {
    let m = codecs(f);
    if !m.starts_with("audio/") {
        return None;
    }
    if m.contains("mp4a") {
        Some(AudioCodec::Aac)
    } else if m.contains("opus") {
        Some(AudioCodec::Opus)
    } else if m.contains("ac-3") {
        Some(AudioCodec::Ac3)
    } else if m.contains("ec-3") {
        Some(AudioCodec::Eac3)
    } else {
        None
    }
}

fn is_hdr(f: &Value) -> bool {
    f["colorInfo"]["transferCharacteristics"].as_str().is_some_and(|t| t.contains("2084") || t.contains("HLG"))
        || f["qualityLabel"].as_str().is_some_and(|q| q.contains("HDR"))
}

fn n(f: &Value, k: &str) -> u64 {
    f[k].as_u64().or_else(|| f[k].as_str().and_then(|s| s.parse().ok())).unwrap_or(0)
}

/// Best SDR video of `codec` with height ≤ `max_height` (by height, then fps, then bitrate).
pub fn best_video(adaptive: &[Value], codec: VideoCodec, max_height: u32) -> Option<&Value> {
    adaptive
        .iter()
        .filter(|f| video_codec(f) == Some(codec) && !is_hdr(f) && crate::mpd::rung(f) <= max_height as u64)
        .max_by_key(|f| (crate::mpd::rung(f), n(f, "fps"), n(f, "bitrate")))
}

/// A DRC (dynamic range compressed) or voice-boost (speech raised, music lowered) copy of an audio
/// format: YouTube serves both under the original's itag.
pub fn is_variant(f: &Value) -> bool {
    f["isDrc"].as_bool().unwrap_or(false) || f["isVb"].as_bool().unwrap_or(false)
}

/// A format's xtags, the key/value pairs telling copies of an itag apart (`sr=1`, `lang=en-US`,
/// `vcont=lr`): a base64 protobuf in the answer, `a=b:c=d` in the stream's URL.
fn xtags(f: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = f["xtags"].as_str().and_then(|x| crate::comment_threads::decode_b64(&crate::actions::percent_decode(x))).unwrap_or_default();
    for (_, pair) in Reader::new(&bytes).filter(|(field, _)| *field == 1) {
        let (mut k, mut v) = (None, None);
        for (field, val) in Reader::new(pair.bytes()) {
            match field {
                1 => k = Some(val.string()),
                2 => v = Some(val.string()),
                _ => {}
            }
        }
        out.extend(k.zip(v));
    }
    let query = f["url"].as_str().and_then(|u| u.split_once('?')).map_or("", |q| q.1);
    if let Some(x) = query.split('&').find_map(|p| p.strip_prefix("xtags=")) {
        out.extend(crate::actions::percent_decode(x).split(':').filter_map(|p| p.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())));
    }
    out
}

/// A picture made for one of the video's dubs (its `vsat` tag names the language). Asked for with
/// the original sound YouTube may refuse it (SmartTube: `_yIecg3hmOc`, AV1 1080p for pt-BR).
pub fn is_dub_picture(f: &Value) -> bool {
    if !codecs(f).starts_with("video/") {
        return false;
    }
    let t = xtags(f);
    t.iter().any(|(k, v)| k == "vcont" && v == "lr") && t.iter().any(|(k, _)| k == "vsat")
}

/// The pictures of a video end within this of each other; one that ends sooner is cut short.
const MAX_END_DIFFERENCE_MS: u64 = 2_000;

/// The formats without the pictures that don't fit the video: those made for a dub, and those that
/// stop seconds before the others (SmartTube: all AV1 formats of `KHoHFKaZhmE` end 10 s early, so
/// the picture froze while the sound went on). One with nothing as high in its place stays, and so
/// does H.264 when there is no other H.264: engine A plays nothing else.
pub fn without_misfits(adaptive: Vec<Value>, length_secs: u64) -> Vec<Value> {
    let is_video = |f: &Value| codecs(f).starts_with("video/");
    // Not one much past the video's length: that is a bogus figure. A live stream has no length.
    let longest = adaptive.iter().filter(|f| is_video(f)).map(|f| n(f, "approxDurationMs")).filter(|d| length_secs > 0 && *d <= length_secs * 1000 + 1000).max().unwrap_or(0);
    let misfit: Vec<bool> = adaptive
        .iter()
        .map(|f| {
            let ms = n(f, "approxDurationMs");
            is_video(f) && (is_dub_picture(f) || (ms > 0 && ms + MAX_END_DIFFERENCE_MS <= longest))
        })
        .collect();
    if !misfit.contains(&true) {
        return adaptive;
    }
    let drop: Vec<bool> = adaptive
        .iter()
        .zip(&misfit)
        .map(|(f, bad)| {
            let others = || adaptive.iter().zip(&misfit).filter(|(o, bad)| !**bad && is_video(o) && (o["url"].is_string() || !f["url"].is_string())).map(|(o, _)| o);
            *bad && others().any(|o| crate::mpd::rung(o) >= crate::mpd::rung(f)) && (video_codec(f) != Some(VideoCodec::H264) || others().any(|o| video_codec(o) == Some(VideoCodec::H264)))
        })
        .collect();
    adaptive.into_iter().zip(drop).filter(|(_, d)| !d).map(|(f, _)| f).collect()
}

/// Best audio of `codec`: not a DRC or voice-boost copy, the default (original) language track when tracks are labelled,
/// highest bitrate.
pub fn best_audio(adaptive: &[Value], codec: AudioCodec) -> Option<&Value> {
    let any_default = adaptive.iter().any(|f| f["audioTrack"]["audioIsDefault"].as_bool() == Some(true));
    adaptive
        .iter()
        .filter(|f| audio_codec(f) == Some(codec) && !is_variant(f))
        .filter(|f| !any_default || f["audioTrack"]["audioIsDefault"].as_bool() == Some(true))
        .max_by_key(|f| n(f, "bitrate"))
}

/// Best audio of `codec` in audio track `track` (an `audioTrack.id` such as "de-DE.3"); the
/// default track's ([`best_audio`]) when `track` is `None` or the video has no such track.
pub fn best_audio_of_track<'a>(adaptive: &'a [Value], codec: AudioCodec, track: Option<&str>) -> Option<&'a Value> {
    let Some(id) = track else { return best_audio(adaptive, codec) };
    let has_track = adaptive.iter().any(|f| f["audioTrack"]["id"].as_str() == Some(id));
    if !has_track {
        return best_audio(adaptive, codec);
    }
    adaptive
        .iter()
        .filter(|f| audio_codec(f) == Some(codec) && !is_variant(f))
        .filter(|f| f["audioTrack"]["id"].as_str() == Some(id))
        .max_by_key(|f| n(f, "bitrate"))
}

/// Finds a format by itag in audio track `track` (dubbed tracks repeat the original's itags);
/// [`by_itag`] when `track` is `None` or no format of that itag is in it.
pub fn by_itag_of_track<'a>(adaptive: &'a [Value], itag: i32, track: Option<&str>) -> Option<&'a Value> {
    track
        .and_then(|id| {
            let mut c: Vec<&Value> = adaptive.iter().filter(|f| f["itag"].as_i64() == Some(itag as i64) && f["audioTrack"]["id"].as_str() == Some(id)).collect();
            c.sort_by_key(|f| is_variant(f));
            c.first().copied()
        })
        .or_else(|| by_itag(adaptive, itag))
}

/// Finds a format by itag, preferring the non-DRC default audio track when an itag repeats.
pub fn by_itag(adaptive: &[Value], itag: i32) -> Option<&Value> {
    let mut c: Vec<&Value> = adaptive.iter().filter(|f| f["itag"].as_i64() == Some(itag as i64)).collect();
    c.sort_by_key(|f| {
        (
            is_variant(f) || is_dub_picture(f),
            f["audioTrack"]["audioIsDefault"].as_bool() == Some(false),
        )
    });
    c.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selection() {
        let a = vec![
            json!({"itag":137,"mimeType":"video/mp4; codecs=\"avc1.640028\"","height":1080,"fps":30,"bitrate":4000000,"lastModified":"1"}),
            json!({"itag":299,"mimeType":"video/mp4; codecs=\"avc1.64002a\"","height":1080,"fps":60,"bitrate":6000000,"lastModified":"1"}),
            json!({"itag":264,"mimeType":"video/mp4; codecs=\"avc1.640032\"","height":1440,"fps":30,"bitrate":9000000,"lastModified":"1"}),
            json!({"itag":248,"mimeType":"video/webm; codecs=\"vp9\"","height":1080,"fps":30,"bitrate":3000000,"lastModified":"1"}),
            json!({"itag":140,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":131000,"isVb":true,"lastModified":"1"}),
            json!({"itag":140,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":130000,"lastModified":"1"}),
            json!({"itag":140,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":130000,"isDrc":true,"lastModified":"1"}),
            json!({"itag":251,"mimeType":"audio/webm; codecs=\"opus\"","bitrate":140000,"lastModified":"1"}),
        ];
        assert_eq!(best_video(&a, VideoCodec::H264, 1080).unwrap()["itag"], 299);
        assert_eq!(best_video(&a, VideoCodec::Vp9, 1080).unwrap()["itag"], 248);
        assert!(best_video(&a, VideoCodec::Av1, 1080).is_none());
        let aac = best_audio(&a, AudioCodec::Aac).unwrap();
        assert_eq!(aac["itag"], 140);
        assert!(aac["isDrc"].is_null() && aac["isVb"].is_null());
        assert_eq!(best_audio(&a, AudioCodec::Opus).unwrap()["itag"], 251);
        assert!(by_itag(&a, 140).unwrap()["isDrc"].is_null() && by_itag(&a, 140).unwrap()["isVb"].is_null());
        let f = SabrFormat::from_json(&a[0]).unwrap();
        assert_eq!((f.track, f.height, f.id.lmt), (Track::Video, 1080, 1));
    }

    fn video(itag: i32, codec: &str, height: u32, ms: u64) -> Value {
        json!({"itag":itag,"url":"https://x/v?a=1","mimeType":format!("video/mp4; codecs=\"{codec}\""),"height":height,"approxDurationMs":ms.to_string()})
    }

    fn itags(a: &[Value]) -> Vec<i64> {
        a.iter().filter_map(|f| f["itag"].as_i64()).collect()
    }

    #[test]
    fn a_picture_that_stops_early_is_left_out() {
        let sound = json!({"itag":140,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","approxDurationMs":"200000"});
        let a = vec![video(399, "av01.0.08M.08", 1080, 244_680), video(248, "vp9", 1080, 254_712), video(137, "avc1.640028", 1080, 254_754), sound];
        assert_eq!(itags(&without_misfits(a.clone(), 254)), [248, 137, 140]);
        // No length: a live stream.
        assert_eq!(without_misfits(a.clone(), 0).len(), 4);
        // A bogus length is no measure for the others.
        let mut b = a.clone();
        b.push(video(18, "avc1.42001E", 360, 900_000));
        assert_eq!(itags(&without_misfits(b, 254)), [248, 137, 140, 18]);
        // The only 4K one stays, and so does the only H.264.
        let c = vec![video(401, "av01.0.12M.08", 2160, 244_680), video(248, "vp9", 1080, 254_712), video(137, "avc1.640028", 1080, 244_680)];
        assert_eq!(itags(&without_misfits(c, 254)), [401, 248, 137]);
    }

    #[test]
    fn a_picture_made_for_a_dub_is_left_out() {
        use crate::sabr::proto::Writer;
        let mut w = Writer::new();
        for (k, v) in [("vcont", "lr"), ("vsat", "pt-BR.10")] {
            w.msg(1, |p| {
                p.string(1, k).string(2, v);
            });
        }
        let mut answer = video(399, "av01.0.08M.08", 1080, 254_700);
        answer["xtags"] = json!(crate::comment_threads::encode_b64(&w.buf));
        let mut url = video(399, "av01.0.08M.08", 1080, 254_700);
        url["url"] = json!("https://x/v?a=1&xtags=vcont%3Dlr%3Avsat%3Dpt-BR.10&b=2");
        let mut upscaled = video(248, "vp9", 1080, 254_700);
        upscaled["xtags"] = json!("CgcKAnNyEgEx");
        assert_eq!(xtags(&upscaled), [("sr".to_string(), "1".to_string())]);
        assert!(is_dub_picture(&answer) && is_dub_picture(&url) && !is_dub_picture(&upscaled));
        let plain = video(399, "av01.0.08M.08", 1080, 254_700);
        let all = vec![answer.clone(), url, upscaled, plain.clone()];
        assert_eq!(itags(&without_misfits(all, 254)), [248, 399]);
        assert_eq!(by_itag(&[answer, plain.clone()], 399), Some(&plain));
    }

    #[test]
    fn a_chosen_audio_track_is_kept() {
        let t = |id: &str, def: bool, br: u64| json!({"itag":140,"mimeType":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":br,"audioTrack":{"id":id,"audioIsDefault":def}});
        let a = vec![t("en.4", true, 130000), t("de-DE.3", false, 129000), t("fr-FR.3", false, 128000)];
        assert_eq!(best_audio_of_track(&a, AudioCodec::Aac, None).unwrap()["audioTrack"]["id"], "en.4");
        assert_eq!(best_audio_of_track(&a, AudioCodec::Aac, Some("de-DE.3")).unwrap()["audioTrack"]["id"], "de-DE.3");
        assert_eq!(best_audio_of_track(&a, AudioCodec::Aac, Some("xx.1")).unwrap()["audioTrack"]["id"], "en.4");
        assert_eq!(by_itag_of_track(&a, 140, Some("fr-FR.3")).unwrap()["audioTrack"]["id"], "fr-FR.3");
        assert_eq!(by_itag_of_track(&a, 140, None).unwrap()["audioTrack"]["id"], "en.4");
    }
}
