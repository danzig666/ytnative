//! Diagnostic: which picture formats of a video are left out, and why (`without_misfits`).
//! cargo run -p yt-core --example misfits -- VIDEO_ID...
use yt_core::sabr::formats::{is_dub_picture, without_misfits};

fn main() -> anyhow::Result<()> {
    let mut s = yt_core::session::Session::new()?;
    for id in std::env::args().skip(1) {
        let r = match s.resolve(&id) {
            Ok(r) => r,
            Err(e) => {
                println!("{id}: {e:#}");
                continue;
            }
        };
        let raw = r.raw["streamingData"]["adaptiveFormats"].as_array().cloned().unwrap_or_default();
        println!("{id} via {:?}, {} s: {} formats, {} kept", r.client, r.length_secs, raw.len(), r.adaptive.len());
        for f in raw.iter().filter(|f| f["mimeType"].as_str().is_some_and(|m| m.starts_with("video/"))) {
            let kept = without_misfits(raw.clone(), r.length_secs).contains(f);
            println!("  {:>4} {:>5}p {:>9} ms xtags {} dub {} {}", f["itag"], f["height"], f["approxDurationMs"].as_str().unwrap_or("-"), f["xtags"], is_dub_picture(f), if kept { "" } else { "LEFT OUT" });
        }
    }
    Ok(())
}
