//! A font family of Google Fonts (<https://fonts.google.com>) by the name typed: its regular and
//! its bold cut as TrueType files. Nothing is asked for before the viewer names a font.

use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use std::io::Read;
use std::time::Duration;

const CSS_URL: &str = "https://fonts.googleapis.com/css";
/// Every family's name, for a name typed in another way ("robotoslab").
const LIST_URL: &str = "https://fonts.google.com/metadata/fonts";
/// Without these the files have the basic Latin letters only (#99: a font for Arabic came without
/// its Arabic); with them, all the font has for the languages subtitles come in.
const SUBSETS: &str = "latin,latin-ext,cyrillic,cyrillic-ext,greek,greek-ext,vietnamese,arabic,hebrew,\
devanagari,bengali,gujarati,gurmukhi,kannada,malayalam,oriya,tamil,telugu,sinhala,thai,lao,khmer,myanmar,tibetan,\
armenian,georgian,ethiopic,japanese,korean,chinese-simplified,chinese-traditional,chinese-hongkong";
const FILES: &str = "https://fonts.gstatic.com/";
/// The stylesheet names one TrueType file per cut for a browser it does not know, where a current
/// one gets WOFF2 in pieces.
const USER_AGENT: &str = "Mozilla/5.0";
/// A family with all of Chinese or Japanese is about 10 MB a cut.
const MAX_FILE: u64 = 25 << 20;
const TIMEOUT: Duration = Duration::from_secs(90);

pub struct Family {
    /// As Google spells it.
    pub name: String,
    pub regular: Vec<u8>,
    /// The same as `regular` for a family of one weight.
    pub bold: Vec<u8>,
}

#[derive(Debug, PartialEq)]
struct Cut {
    weight: u32,
    url: String,
}

/// The family called `typed`, in any case and spacing; `Ok(None)`: Google Fonts has none.
pub fn fetch(http: &Client, typed: &str) -> Result<Option<Family>> {
    let typed = typed.split_whitespace().collect::<Vec<_>>().join(" ");
    if plain(&typed).is_empty() {
        return Ok(None);
    }
    let mut css = stylesheet(http, &typed)?;
    let titled = title_case(&typed);
    if css.is_none() && titled != typed {
        css = stylesheet(http, &titled)?;
    }
    if css.is_none() {
        let list = http.get(LIST_URL).header("User-Agent", USER_AGENT).timeout(TIMEOUT).send()?.error_for_status()?.text()?;
        if let Some(name) = in_list(&list, &typed)? {
            css = stylesheet(http, &name)?;
        }
    }
    let Some((name, cuts)) = css else { return Ok(None) };
    let (regular, bold) = (nearest(&cuts, 400), nearest(&cuts, 700));
    let regular_file = file(http, &regular.url)?;
    let bold_file = if bold == regular { regular_file.clone() } else { file(http, &bold.url)? };
    Ok(Some(Family { name, regular: regular_file, bold: bold_file }))
}

/// The family's name and upright cuts; `None` when there is no family of exactly this name.
fn stylesheet(http: &Client, name: &str) -> Result<Option<(String, Vec<Cut>)>> {
    // Every weight: the ones a family lacks are left out, but it has to have one of them.
    let family = format!("{name}:100,200,300,400,500,600,700,800,900");
    let r = http.get(CSS_URL).query(&[("family", family.as_str()), ("subset", SUBSETS)]).header("User-Agent", USER_AGENT).timeout(TIMEOUT).send()?;
    // Its answer to an unknown name.
    if matches!(r.status().as_u16(), 400 | 404) {
        return Ok(None);
    }
    let css = r.error_for_status()?.text()?;
    parse_css(&css).map(Some).context("Google Fonts: a stylesheet without fonts")
}

fn parse_css(css: &str) -> Option<(String, Vec<Cut>)> {
    let mut name = None;
    let mut cuts = Vec::new();
    for block in css.split("@font-face").skip(1) {
        let value = |key: &str| block.split(key).nth(1).and_then(|v| v.split(';').next()).map(str::trim);
        let url = value("src:").and_then(|v| v.split("url(").nth(1)).and_then(|v| v.split(')').next());
        let (Some(family), Some(weight), Some(url)) = (value("font-family:"), value("font-weight:").and_then(|w| w.parse().ok()), url) else { continue };
        if url.starts_with(FILES) && value("font-style:") != Some("italic") {
            name.get_or_insert_with(|| family.trim_matches(['\'', '"']).to_string());
            cuts.push(Cut { weight, url: url.to_string() });
        }
    }
    name.filter(|n| !n.is_empty()).map(|n| (n, cuts))
}

/// `cuts` is never empty (`parse_css`).
fn nearest(cuts: &[Cut], weight: u32) -> &Cut {
    cuts.iter().min_by_key(|c| c.weight.abs_diff(weight)).expect("a family has a cut")
}

/// A family of the list, to choose from.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
pub struct Listed {
    #[serde(rename = "family")]
    pub name: String,
    #[serde(default)]
    subsets: Vec<String>,
    /// Its place among all of them, the most used first.
    #[serde(default)]
    popularity: u32,
}

impl Listed {
    /// It has the letters subtitles in `lang` need.
    pub fn writes(&self, lang: &str) -> bool {
        let need = subset_of(lang);
        self.subsets.iter().any(|s| s == need)
    }
}

/// The subset with the letters of a language (an ISO code, maybe with a region or script).
fn subset_of(lang: &str) -> &'static str {
    match lang.split(['-', '_']).next().unwrap_or("") {
        "ru" | "uk" | "be" | "bg" | "sr" | "mk" => "cyrillic",
        "kk" | "mn" => "cyrillic-ext",
        "el" => "greek",
        "vi" => "vietnamese",
        "ar" | "fa" | "ur" => "arabic",
        "he" | "iw" => "hebrew",
        "hi" | "mr" => "devanagari",
        "bn" => "bengali",
        "pa" => "gurmukhi",
        "ta" => "tamil",
        "te" => "telugu",
        "gu" => "gujarati",
        "kn" => "kannada",
        "ml" => "malayalam",
        "th" => "thai",
        "hy" => "armenian",
        "ka" => "georgian",
        "ja" => "japanese",
        "ko" => "korean",
        "zh" if matches!(lang, "zh-Hant" | "zh-TW" | "zh-HK") => "chinese-traditional",
        "zh" => "chinese-simplified",
        "hu" | "pl" | "cs" | "sk" | "sl" | "hr" | "bs" | "ro" | "tr" | "lt" | "lv" | "et" | "az" | "sq" | "eo" | "cy" | "mt" => "latin-ext",
        _ => "latin",
    }
}

/// Every family of Google Fonts that writes text, the most used first.
pub fn list(http: &Client) -> Result<Vec<Listed>> {
    parse_list(&http.get(LIST_URL).header("User-Agent", USER_AGENT).timeout(TIMEOUT).send()?.error_for_status()?.text()?)
}

fn parse_list(json: &str) -> Result<Vec<Listed>> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct All {
        family_metadata_list: Vec<Listed>,
    }
    let mut all: All = serde_json::from_str(&json[json.find('{').unwrap_or(0)..]).context("Google Fonts: no list")?;
    // Bar codes, symbols and school writing on ruled lines are no subtitles.
    all.family_metadata_list.retain(|f| !["Barcode", "Emoji", "Symbols", "Guides", "Math", "Linefont", "Wavefont"].iter().any(|w| f.name.contains(w)));
    all.family_metadata_list.sort_by_key(|f| f.popularity);
    Ok(all.family_metadata_list)
}

/// The families of `list` (the most used first) to offer for `typed`: those with the letters of
/// `lang` before the others, then a name that starts with what is typed before one with a word
/// that does, before one that has it anywhere. Nothing typed: only those with the letters.
pub fn matching<'a>(list: &'a [Listed], typed: &str, lang: &str) -> Vec<&'a Listed> {
    let want = plain(typed);
    if want.is_empty() {
        return list.iter().filter(|f| f.writes(lang)).collect();
    }
    let rank = |f: &Listed| {
        let name = plain(&f.name);
        let words: Vec<&str> = f.name.split(' ').collect();
        if name.starts_with(&want) {
            Some(0)
        } else if (1..words.len()).any(|i| plain(&words[i..].concat()).starts_with(&want)) {
            Some(1)
        } else {
            name.contains(&want).then_some(2)
        }
    };
    let mut out: Vec<(bool, u8, &Listed)> = list.iter().filter_map(|f| rank(f).map(|r| (!f.writes(lang), r, f))).collect();
    out.sort_by_key(|&(lacks, r, _)| (lacks, r));
    out.into_iter().map(|(_, _, f)| f).collect()
}

fn file(http: &Client, url: &str) -> Result<Vec<u8>> {
    let r = http.get(url).header("User-Agent", USER_AGENT).timeout(TIMEOUT).send()?.error_for_status()?;
    let mut out = Vec::new();
    r.take(MAX_FILE + 1).read_to_end(&mut out)?;
    if out.len() as u64 > MAX_FILE {
        bail!("{url}: larger than {MAX_FILE} bytes");
    }
    if !matches!(out.get(..4), Some([0, 1, 0, 0] | b"OTTO" | b"true")) {
        bail!("{url}: not a font");
    }
    Ok(out)
}

fn title_case(s: &str) -> String {
    let word = |w: &str| {
        let mut c = w.chars();
        c.next().map(|f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect::<String>()).unwrap_or_default()
    };
    s.split(' ').map(word).collect::<Vec<_>>().join(" ")
}

/// Only what tells names apart: letters and digits in lower case.
fn plain(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// The family of the list `typed` means: the same letters, or the only one that starts with them.
fn in_list(list: &str, typed: &str) -> Result<Option<String>> {
    // Google puts )]}' before some of its JSON.
    let v: serde_json::Value = serde_json::from_str(&list[list.find('{').unwrap_or(0)..])?;
    let names: Vec<&str> = v["familyMetadataList"].as_array().context("Google Fonts: no list")?.iter().filter_map(|f| f["family"].as_str()).collect();
    let want = plain(typed);
    if let Some(n) = names.iter().find(|n| plain(n) == want) {
        return Ok(Some(n.to_string()));
    }
    let mut starts = names.iter().filter(|n| plain(n).starts_with(&want));
    Ok(starts.next().filter(|_| starts.next().is_none()).map(|n| n.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stylesheet_gives_the_cuts() {
        let face = |style: &str, w: u32, url: &str| format!("@font-face {{\n  font-family: 'Roboto Slab';\n  font-style: {style};\n  font-weight: {w};\n  src: url({url}) format('truetype');\n}}\n");
        let f = |n: &str| format!("{FILES}s/{n}.ttf");
        let css = [face("normal", 300, &f("l")), face("italic", 400, &f("i")), face("normal", 500, &f("m")), face("normal", 900, &f("b")), face("normal", 400, "https://elsewhere.example/x.ttf")].concat();
        let (name, cuts) = parse_css(&css).unwrap();
        assert_eq!(name, "Roboto Slab");
        assert_eq!(cuts.iter().map(|c| c.weight).collect::<Vec<_>>(), [300, 500, 900]);
        assert_eq!((nearest(&cuts, 700).weight, nearest(&cuts[2..], 400).weight), (500, 900));
        assert_eq!(parse_css("<html>"), None);
    }

    #[test]
    fn names_are_found_however_typed() {
        let list = r#")]}'
            {"familyMetadataList":[{"family":"Roboto"},{"family":"Roboto Slab"},{"family":"IBM Plex Sans"},{"family":"Lobster"},{"family":"Lobster Two"}]}"#;
        let find = |s: &str| in_list(list, s).unwrap();
        assert_eq!(find("ibm plex-sans").as_deref(), Some("IBM Plex Sans"));
        assert_eq!(find("robotoslab").as_deref(), Some("Roboto Slab"));
        assert_eq!(find("lobster").as_deref(), Some("Lobster"));
        assert_eq!(find("lobst"), None, "two of them");
        assert_eq!(find("ibm").as_deref(), Some("IBM Plex Sans"));
        assert_eq!(title_case("atkinson HYPERLEGIBLE"), "Atkinson Hyperlegible");
    }

    #[test]
    fn the_list_offers_the_fonts_that_can_write_the_language() {
        let l = parse_list(
            r#")]}'
            {"axisRegistry":[],"familyMetadataList":[
            {"family":"Open Sans","subsets":["menu","latin","latin-ext","hebrew"],"popularity":3},
            {"family":"Noto Sans Arabic","subsets":["menu","latin","arabic"],"popularity":4},
            {"family":"Sansita","subsets":["menu","latin"],"popularity":9},
            {"family":"Libre Barcode 39","subsets":["menu","latin"],"popularity":1},
            {"family":"Roboto","subsets":["menu","latin","latin-ext"],"popularity":2}]}"#,
        )
        .unwrap();
        let names = |typed: &str, lang: &str| matching(&l, typed, lang).iter().map(|f| f.name.clone()).collect::<Vec<_>>();
        assert_eq!(names("", "en"), ["Roboto", "Open Sans", "Noto Sans Arabic", "Sansita"]);
        assert_eq!(names("", "hu"), ["Roboto", "Open Sans"]);
        assert_eq!(names(" ", "ar"), ["Noto Sans Arabic"]);
        assert_eq!(names("sans", "en"), ["Sansita", "Open Sans", "Noto Sans Arabic"]);
        assert_eq!(names("SANS", "ar"), ["Noto Sans Arabic", "Sansita", "Open Sans"], "the others after it");
        assert_eq!(names("opensa", "en"), ["Open Sans"]);
        assert!(names("xyz", "en").is_empty());
        assert_eq!((subset_of("zh-Hant"), subset_of("pt-BR"), subset_of("sr-Latn")), ("chinese-traditional", "latin", "cyrillic"));
        assert!(parse_list("<html>").is_err());
    }

    #[test]
    #[ignore = "network"]
    fn live_list() {
        let l = list(&crate::net::builder().build().unwrap()).unwrap();
        println!("{} families, {:?}", l.len(), l.iter().take(5).map(|f| &f.name).collect::<Vec<_>>());
        assert!(l.len() > 1500);
        for lang in ["en", "hu", "ru", "ar", "he", "hi", "th", "ja", "ko", "zh-Hans", "zh-Hant", "el", "vi", "ka", "hy"] {
            assert!(!matching(&l, "", lang).is_empty(), "{lang}");
        }
    }

    #[test]
    #[ignore = "network"]
    fn live_fetch() {
        let http = crate::net::builder().build().unwrap();
        for (typed, name) in [("lobster", "Lobster"), ("ibm plex sans", "IBM Plex Sans"), ("buda", "Buda"), ("cairo", "Cairo")] {
            let f = fetch(&http, typed).unwrap().unwrap();
            println!("{typed}: {} {} {}", f.name, f.regular.len(), f.bold.len());
            assert_eq!(f.name, name);
            assert!(name == "Buda" || f.regular.len() > if name == "Cairo" { 80_000 } else { 150_000 }, "more than basic Latin");
        }
        assert!(fetch(&http, "no such font at all").unwrap().is_none());
    }
}
