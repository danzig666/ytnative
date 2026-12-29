//! The subtitle font the viewer named from Google Fonts: downloaded into the data folder and
//! handed to the text engine. The settings keep its name only: files that are gone (another TV,
//! settings from a backup) are downloaded again.

use plx_gfx::text::UserFace;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use yt_core::ext::google_fonts::Listed;

/// After a font that could not be had; the viewer naming it again asks at once.
const RETRY_MS: u32 = 10 * 60 * 1000;

/// The family in use or being loaded for the settings ("": none).
static WANTED: Mutex<String> = Mutex::new(String::new());
/// A worker's answer to [`tick`], with the family it is.
static READY: Mutex<Option<(String, UserFace)>> = Mutex::new(None);
static FAILED: AtomicBool = AtomicBool::new(false);
static FAILED_AT: AtomicU32 = AtomicU32::new(0);

/// (Under "<slug>-<cut>.ttf", v0.2.108 kept files without Arabic and the like: not read any more.)
fn files(name: &str) -> [PathBuf; 2] {
    let slug: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    ["bold", "regular"].map(|cut| yt_core::fsutil::data_dir().join("google-font").join(format!("{slug}.{cut}.ttf")))
}

fn load(name: &str) -> anyhow::Result<UserFace> {
    let [bold, regular] = files(name);
    UserFace::load(bold, regular).map_err(|e| anyhow::anyhow!("{name}: {e}"))
}

/// Worker: the family called `typed`, downloaded and read; `None`: there is none.
pub fn download(typed: &str) -> anyhow::Result<Option<(String, UserFace)>> {
    let Some(f) = yt_core::ext::google_fonts::fetch(&crate::player::ext().http, typed)? else { return Ok(None) };
    let [bold, regular] = files(&f.name);
    std::fs::create_dir_all(bold.parent().unwrap())?;
    yt_core::fsutil::write_atomic(&bold, &f.bold)?;
    yt_core::fsutil::write_atomic(&regular, &f.regular)?;
    let face = load(&f.name)?;
    crate::log(&format!("google font: {} downloaded, {} KiB", f.name, (f.bold.len() + f.regular.len()) >> 10));
    Ok(Some((f.name, face)))
}

/// Main thread: subtitles can be drawn in it from now on. Other families' files go.
pub fn install(name: &str, face: UserFace) {
    *WANTED.lock().unwrap() = name.to_string();
    FAILED.store(false, Ordering::Relaxed);
    plx_gfx::text::set_user_face(Some(face));
    let keep = files(name);
    if let Ok(dir) = std::fs::read_dir(keep[0].parent().unwrap()) {
        for f in dir.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "ttf") && !keep.contains(p)) {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// The fonts to choose from, once the keyboard asked for them; `Err`: they could not be had.
static LIST: Mutex<Option<Result<Arc<Vec<Listed>>, ()>>> = Mutex::new(None);

/// What there is of the list so far (`None`: still loading).
pub fn list() -> Option<Result<Arc<Vec<Listed>>, ()>> {
    LIST.lock().unwrap().clone()
}

/// Worker: loads the list, unless it is there.
pub fn load_list() {
    if matches!(list(), Some(Ok(_))) {
        return;
    }
    *LIST.lock().unwrap() = None;
    let r = yt_core::ext::google_fonts::list(&crate::player::ext().http).map(Arc::new).map_err(|e| crate::log(&format!("google font list: {e:#}")));
    *LIST.lock().unwrap() = Some(r);
}

/// Main thread, every frame: the font follows the settings' `name`.
pub fn tick(name: &str, now_ms: u32) {
    if let Some((n, face)) = READY.lock().unwrap().take() {
        if n == name {
            install(name, face);
        }
    }
    let mut wanted = WANTED.lock().unwrap();
    if FAILED.load(Ordering::Relaxed) {
        match FAILED_AT.load(Ordering::Relaxed) {
            0 => FAILED_AT.store(now_ms.max(1), Ordering::Relaxed),
            at if now_ms.wrapping_sub(at) >= RETRY_MS => {
                FAILED.store(false, Ordering::Relaxed);
                wanted.clear();
            }
            _ => {}
        }
    }
    if *wanted == name {
        return;
    }
    *wanted = name.to_string();
    FAILED.store(false, Ordering::Relaxed);
    FAILED_AT.store(0, Ordering::Relaxed);
    plx_gfx::text::set_user_face(None);
    if name.is_empty() {
        return;
    }
    let name = name.to_string();
    let started = plx_base::task::spawn("google font", move || {
        let r = load(&name).or_else(|_| match download(&name)? {
            Some((_, face)) => Ok(face),
            None => anyhow::bail!("{name}: not on Google Fonts"),
        });
        match r {
            Ok(face) => {
                *READY.lock().unwrap() = Some((name, face));
                plx_machine::present::wake_from_worker();
            }
            Err(e) => {
                crate::log(&format!("google font: {e:#}"));
                FAILED.store(true, Ordering::Relaxed);
            }
        }
    });
    if started.is_none() {
        FAILED.store(true, Ordering::Relaxed);
    }
}
