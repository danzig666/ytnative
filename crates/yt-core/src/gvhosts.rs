//! The other host a googlevideo media URL can be asked on, and the media networks that failed
//! lately (SmartTube's `GoogleVideoHosts`, reviewed through 2027-01-01).
//!
//! A media URL names its server's network (`rr1---sn-4gxb5u-qo3l.googlevideo.com`) and, in
//! `mn=` and `fvip=`, a second one: `r{fvip}---{mn[1]}.googlevideo.com` with `fallback_count=1`,
//! the host the YouTube app moves to when the first doesn't answer. A network that failed to
//! answer is skipped for a while: the next requests (the other track's, the next video's, a
//! restart's) would otherwise hang on it again, e.g. on an ISP-hosted cache node that hangs on
//! cache misses.
//!
//! For SABR streams it also remembers where a network's redirects ended up (the next stream starts
//! there when its URL names that host) and which networks were left (crawled, or had nothing of the
//! video): no redirect leads back there, and for a day a URL's other host is asked first.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const SUFFIX: &str = ".googlevideo.com";

/// How long a network that failed to answer stays skipped.
const FAILED_TTL: Duration = Duration::from_secs(30 * 60);
/// A network that fails again this soon after its last failure, its skip over, is skipped twice as
/// long as then, up to [`MAX_FAILED_TTL`].
const REFAIL_MEMORY: Duration = Duration::from_secs(3 * 24 * 3600);
const MAX_FAILED_TTL: Duration = Duration::from_secs(24 * 3600);
/// How long a redirect counts for the next streams.
const REDIRECT_TTL: Duration = Duration::from_secs(10 * 60);
/// Redirects followed in a row to where the streams ended up.
const MAX_REDIRECT_HOPS: usize = 4;
const MAX_REDIRECTS: usize = 32;
/// How long a network whose media crawled is not gone back to for a redirect.
const AVOIDED_TTL: Duration = Duration::from_secs(5 * 60);
/// How long a URL's other host is asked before a network that was left.
const LEFT_TTL: Duration = Duration::from_secs(24 * 3600);

/// A network's last failure: when, and how long it is skipped for it.
#[derive(Clone, Copy)]
struct Failure {
    at: Instant,
    skip: Duration,
}

impl Failure {
    /// The failure at `now` of a network whose last one was `last`.
    fn next(last: Option<Failure>, now: Instant) -> Failure {
        let skip = match last {
            Some(f) if now < f.at + f.skip => f.skip,
            Some(f) if now.duration_since(f.at) <= REFAIL_MEMORY => (f.skip * 2).min(MAX_FAILED_TTL),
            _ => FAILED_TTL,
        };
        Failure { at: now, skip }
    }
}

static FAILED: Mutex<Option<HashMap<String, Failure>>> = Mutex::new(None);
/// By network: the one it redirected to last, and when.
static REDIRECTS: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);
/// By network: when it was left.
static AVOIDED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

fn host_of(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.contains('@') {
        return None;
    }
    Some(authority.split(':').next().unwrap_or(authority))
}

/// The media network of a host: `sn-4gxb5u-qo3l` of `rr1---sn-4gxb5u-qo3l.googlevideo.com`.
pub fn network(host: &str) -> Option<String> {
    let host = host.to_ascii_lowercase();
    let name = host.strip_suffix(SUFFIX)?;
    let (_, net) = name.split_once("---")?;
    (!net.is_empty()).then(|| net.to_string())
}

fn is_label(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    let q = q.split('#').next().unwrap_or(q);
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (crate::actions::percent_decode(k) == key).then(|| crate::actions::percent_decode(v))
    })
}

/// The URL on the second host the URL names, `None` when it names none or is on it already.
pub fn fallback_url(url: &str) -> Option<String> {
    let host = host_of(url)?;
    if !host.to_ascii_lowercase().ends_with(SUFFIX) {
        return None;
    }
    let fvip = query_param(url, "fvip")?;
    let mn = query_param(url, "mn")?;
    let second = mn.split(',').nth(1)?;
    if !is_label(&fvip) || !is_label(second) {
        return None;
    }
    let to = format!("r{fvip}---{second}{SUFFIX}");
    if to.eq_ignore_ascii_case(host) {
        return None;
    }
    let at = url.find(host)?;
    let moved = format!("{}{to}{}", &url[..at], &url[at + host.len()..]);
    let (base, frag) = moved.split_once('#').map_or((moved.as_str(), ""), |(b, f)| (b, f));
    let sep = if !base.contains('?') { "?" } else if base.ends_with('?') || base.ends_with('&') { "" } else { "&" };
    let frag = if frag.is_empty() { String::new() } else { format!("#{frag}") };
    Some(format!("{base}{sep}fallback_count=1{frag}"))
}

/// Whether two URLs' hosts are of the same media network.
pub fn same_network(a: &str, b: &str) -> bool {
    let net = |u| host_of(u).and_then(network);
    net(a).is_some_and(|n| net(b) == Some(n))
}

/// The URL's network is asked again: its failure is forgotten.
pub fn clear_failure(url: &str) {
    let Some(net) = host_of(url).and_then(network) else { return };
    if let Ok(mut g) = FAILED.lock() {
        g.as_mut().and_then(|m| m.remove(&net));
    }
}

/// Skips the network of the URL's host for a while.
pub fn mark_failed(url: &str) {
    let Some(net) = host_of(url).and_then(network) else { return };
    if let Ok(mut g) = FAILED.lock() {
        let map = g.get_or_insert_with(HashMap::new);
        let f = Failure::next(map.get(&net).copied(), Instant::now());
        map.insert(net, f);
    }
}

/// Whether the network of the URL's host failed lately.
pub fn is_failed(url: &str) -> bool {
    let Some(net) = host_of(url).and_then(network) else { return false };
    let Ok(g) = FAILED.lock() else { return false };
    g.as_ref().and_then(|m| m.get(&net)).is_some_and(|f| f.at.elapsed() < f.skip)
}

/// A SABR stream asked on `from` was sent to `to`.
pub fn mark_redirected(from: &str, to: &str) {
    let net = |u| host_of(u).and_then(network);
    let (Some(from), Some(to)) = (net(from), net(to)) else { return };
    if from == to {
        return;
    }
    if let Ok(mut g) = REDIRECTS.lock() {
        let map = g.get_or_insert_with(HashMap::new);
        if map.len() >= MAX_REDIRECTS && !map.contains_key(&from) {
            if let Some(oldest) = map.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| k.clone()) {
                map.remove(&oldest);
            }
        }
        map.insert(from, (to, Instant::now()));
    }
}

/// Where the streams asked on this URL's network ended up lately. `None` when it did not redirect,
/// or its redirects go round or on for too long: no end is known then.
fn redirect_end(url: &str) -> Option<String> {
    let from = host_of(url).and_then(network)?;
    let g = REDIRECTS.lock().ok()?;
    let map = g.as_ref()?;
    let mut seen = vec![from];
    loop {
        match map.get(seen.last()?).filter(|(_, at)| at.elapsed() < REDIRECT_TTL) {
            None => return if seen.len() > 1 { seen.pop() } else { None },
            Some((to, _)) if seen.contains(to) || seen.len() > MAX_REDIRECT_HOPS => return None,
            Some((to, _)) => seen.push(to.clone()),
        }
    }
}

/// The URL's network crawled, or has nothing of the video: no redirect is followed back there for
/// a while.
pub fn mark_avoided(url: &str) {
    let Some(net) = host_of(url).and_then(network) else { return };
    if let Ok(mut g) = AVOIDED.lock() {
        let map = g.get_or_insert_with(HashMap::new);
        map.retain(|_, at| at.elapsed() < LEFT_TTL);
        map.insert(net, Instant::now());
    }
}

pub fn is_avoided(url: &str) -> bool {
    left_within(url, AVOIDED_TTL)
}

fn left_within(url: &str, ttl: Duration) -> bool {
    let Some(net) = host_of(url).and_then(network) else { return false };
    let Ok(g) = AVOIDED.lock() else { return false };
    g.as_ref().and_then(|m| m.get(&net)).is_some_and(|at| at.elapsed() < ttl)
}

/// The other host of the URL, if it names one that neither failed nor crawled lately.
pub fn usable_fallback(url: &str) -> Option<String> {
    fallback_url(url).filter(|f| !is_failed(f) && !is_avoided(f))
}

/// The URL a SABR stream starts at: on its second host when that is where the first one's network
/// sent the last streams (each redirect costs a round trip), when the first one was left in the
/// last day and the second wasn't, or when the first one failed lately.
pub fn sabr_start(url: &str) -> String {
    let end = redirect_end(url);
    if let Some(other) = usable_fallback(url).filter(|f| end.is_some() && host_of(f).and_then(network) == end) {
        return other;
    }
    if left_within(url, LEFT_TTL) {
        if let Some(other) = usable_fallback(url).filter(|f| !left_within(f, LEFT_TTL)) {
            return other;
        }
    }
    avoiding_failed(url)
}

/// Where a SABR stream redirected from `from` to `to` goes: not onto a network that failed or
/// crawled lately, unless its other host is the one that redirects here (it would again).
pub fn redirect_target(from: &str, to: &str) -> String {
    if is_failed(to) || is_avoided(to) {
        if let Some(other) = usable_fallback(to).filter(|o| !same_network(o, from)) {
            return other;
        }
    }
    to.to_string()
}

/// The URL to ask: on its second host when its own network failed lately (and the second one
/// didn't), else as it is.
pub fn avoiding_failed(url: &str) -> String {
    if is_failed(url) {
        if let Some(f) = fallback_url(url).filter(|f| !is_failed(f)) {
            return f;
        }
    }
    url.to_string()
}

/// Whether an error is a server that didn't answer: no connection, or not even its headers in
/// time. Not an HTTP refusal, which says nothing against the host, and not a download that was
/// slow halfway (its body).
pub fn is_unanswered(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_connect() || (r.is_timeout() && !r.is_body() && !r.is_decode())))
}

/// A server that took the connection and then sent nothing until the timeout: asking it again only
/// waits as long once more.
pub fn is_silent(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_timeout() && !r.is_connect() && !r.is_body() && !r.is_decode()))
}

/// For tests that mark hosts: they share the marks, and [`clear_failed`] drops all of them.
#[cfg(test)]
pub(crate) fn hosts_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn clear_failed() {
    *FAILED.lock().unwrap() = None;
    *REDIRECTS.lock().unwrap() = None;
    *AVOIDED.lock().unwrap() = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://rr1---sn-4gxb5u-qo3l.googlevideo.com/videoplayback?expire=1762756396&itag=18&mn=sn-4gxb5u-qo3l%2Csn-3c27sn7y&fvip=8&sig=AOq0QJ8";

    #[test]
    fn the_second_host_is_the_one_the_url_names() {
        assert_eq!(fallback_url(URL).unwrap(), URL.replace("rr1---sn-4gxb5u-qo3l", "r8---sn-3c27sn7y") + "&fallback_count=1");
        let u = "https://rr1---sn-a.googlevideo.com:8443/videoplayback?mn=sn-a,sn-b&fvip=3#frag";
        assert_eq!(fallback_url(u).unwrap(), "https://r3---sn-b.googlevideo.com:8443/videoplayback?mn=sn-a,sn-b&fvip=3&fallback_count=1#frag");
        for none in [
            "https://rr1---sn-a.googlevideo.com/videoplayback?mn=sn-a%2Csn-b",
            "https://rr1---sn-a.googlevideo.com/videoplayback?mn=sn-a&fvip=3",
            "https://rr1---sn-a.googlevideo.com/videoplayback?mn=sn-a%2C&fvip=3",
            "https://rr1---sn-a.googlevideo.com/videoplayback?fvip=3",
            "https://rr1---sn-a.googlevideo.com/videoplayback?mn=sn-a%2Csn-b&fvip=",
            "https://example.com/videoplayback?mn=sn-a%2Csn-b&fvip=3",
            "https://rr1---sn-a.googlevideo.com/videoplayback?mn=sn-a%2Csn-b.evil.com%2F&fvip=3",
            "https://rr1---sn-a.googlevideo.com/videoplayback?mn=sn-a%2Csn-b&fvip=3.x",
            "https://R3---sn-b.googlevideo.com/videoplayback?mn=sn-a%2Csn-b&fvip=3",
        ] {
            assert_eq!(fallback_url(none), None, "{none}");
        }
    }

    #[test]
    fn a_failed_network_is_skipped() {
        let _g = hosts_lock();
        clear_failed();
        assert_eq!(network("rr1---sn-4gxb5u-qo3l.googlevideo.com").as_deref(), Some("sn-4gxb5u-qo3l"));
        assert_eq!(network("www.youtube.com"), None);
        assert_eq!(avoiding_failed(URL), URL);
        mark_failed(URL);
        assert!(is_failed(URL));
        assert!(!is_failed("https://r8---sn-3c27sn7y.googlevideo.com/videoplayback?itag=18"));
        assert_eq!(avoiding_failed(URL), fallback_url(URL).unwrap());
        // Both failed: the URL as it is.
        mark_failed(&fallback_url(URL).unwrap());
        assert_eq!(avoiding_failed(URL), URL);
        clear_failed();
    }

    /// These tests use networks of their own: they run beside the others.
    fn at(net: &str, other: &str) -> String {
        format!("https://rr1---sn-{net}.googlevideo.com/videoplayback?mn=sn-{net}%2Csn-{other}&fvip=3")
    }

    #[test]
    fn a_failure_soon_after_the_last_is_skipped_longer() {
        let t = Instant::now();
        let min = |n: u64| Duration::from_secs(n * 60);
        let a = Failure::next(None, t);
        assert_eq!(a.skip, FAILED_TTL);
        assert_eq!(Failure::next(Some(a), t + min(10)).skip, FAILED_TTL);
        let b = Failure::next(Some(a), t + min(32));
        assert_eq!(b.skip, FAILED_TTL * 2);
        assert_eq!(Failure::next(Some(b), t + min(32 + 4 * 24 * 60)).skip, FAILED_TTL);
        let long = Failure { at: t, skip: MAX_FAILED_TTL };
        assert_eq!(Failure::next(Some(long), t + MAX_FAILED_TTL + min(1)).skip, MAX_FAILED_TTL);
    }

    #[test]
    fn a_stream_starts_where_the_last_ones_were_sent() {
        let _g = hosts_lock();
        let url = at("ra", "rb");
        assert_eq!(sabr_start(&url), url);
        // Sent on twice, to the URL's other host.
        mark_redirected(&url, &at("rc", "rd"));
        assert_eq!(sabr_start(&url), url, "not a host the URL names");
        mark_redirected(&at("rc", "rd"), &at("rb", "rd"));
        assert_eq!(sabr_start(&url), fallback_url(&url).unwrap());
        // Round in a circle: no end.
        mark_redirected(&at("rb", "rd"), &url);
        assert_eq!(sabr_start(&url), url);
    }

    #[test]
    fn no_redirect_back_to_a_host_that_crawled() {
        let _g = hosts_lock();
        let (from, to) = (at("ca", "cb"), at("cc", "cd"));
        assert_eq!(redirect_target(&from, &to), to);
        mark_avoided(&to);
        assert_eq!(redirect_target(&from, &to), fallback_url(&to).unwrap());
        assert_eq!(redirect_target(&at("cd", "ce"), &to), to, "its other host redirected here");
        // Nor does the next stream start there.
        assert_eq!(sabr_start(&to), fallback_url(&to).unwrap());
        mark_avoided(&fallback_url(&to).unwrap());
        assert_eq!(redirect_target(&from, &to), to);
        assert_eq!(sabr_start(&to), to, "both were left");
    }
}
