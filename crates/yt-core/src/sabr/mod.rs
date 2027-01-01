//! SABR ("server ABR", `serverAbrStreamingUrl`) media client.
//!
//! YouTube is moving every client to SABR: instead of one URL per format, the player POSTs a
//! protobuf `VideoPlaybackAbrRequest` describing what it holds, and the server answers with a UMP
//! stream of control parts and fMP4/WebM segments. This module is a small blocking implementation:
//!
//! - [`proto`]: hand-written protobuf codec for the needed messages,
//! - [`ump`]: incremental UMP framing parser,
//! - [`formats`]: format selection helpers (best H.264/VP9/AV1 ≤ height, best AAC/Opus),
//! - [`prefetch`]: the next answers of a live stream, asked for ahead,
//! - [`vod_ahead`]: the next answers of a video whose server sends them too slowly,
//! - [`client`]: [`SabrStream`], the session that yields [`Segment`]s.
//!
//! See `client.rs` for the protocol notes; `live.rs` holds the `#[ignore]` live tests.
//!
//! ## Which clients deliver SABR media (measured 2026-11-12, PC, no PO token anywhere)
//!
//! | `/player` client          | auth      | formats w/ URL | SABR media POST                          |
//! |---------------------------|-----------|----------------|------------------------------------------|
//! | VISIONOS                  | anonymous | all            | **200, media**, protection OK; seek to 60 s and to the end OK |
//! | IOS                       | anonymous | all            | 200, media, protection ATTESTATION_PENDING |
//! | ANDROID_VR                | anonymous | all            | 200, media                               |
//! | TVHTML5 7.x               | signed in | none (SABR only) | **HTTP 403** (also with Origin/Referer or Bearer headers) |
//! | TVHTML5 7.x               | anonymous | —              | UNPLAYABLE                               |
//! | VISIONOS/IOS/ANDROID_VR/TVHTML5_SIMPLY | signed in | — | `/player` HTTP 400 (no OAuth support)     |
//! | TVHTML5_SIMPLY(_EMBEDDED_PLAYER) | any | —            | unplayable / "no longer supported"       |
//!
//! So: play through the anonymous VISIONOS response (it carries both direct URLs and a SABR URL),
//! keep the signed-in TV client for metadata. The TV client's SABR endpoint wants a GVS PO token
//! (which we cannot mint); [`SabrStream::set_po_token`] is there for when one is available.
//! NewTube measured IOS/ANDROID_VR returning ATTESTATION_REQUIRED for positions ≥ ~60 s, VISIONOS
//! is not walled.
//!
//! Measured again 2026-12-27 (`live_how_far`, 8 runs, download mode): IOS and ANDROID_VR stop at
//! 62 s every time (attestation required; ANDROID_VR just answers without media), VISIONOS in 3 of
//! the 8. The TV client, signed in or not, gets 41 formats with URLs and no SABR URL. So SABR is
//! still no replacement for direct URLs; an attestation demand ends the stream and the app then
//! asks the TV client (`player.rs`, `refused`).
//!
//! Live streams, measured 2026-12-30 (`live_streams`, VISIONOS, segments of 1, 2 and 5 s): they
//! start at the newest segment or in the past and go on without a gap, but in 7 of
//! 10 runs the attestation wall came 29 s after the start, however much was played by then (in a
//! later round of 6 not within the 30 s tried). The app plays live streams from their
//! `&sq=` URLs; the feed engine has no live SABR transport.

pub mod client;
pub mod formats;
pub mod prefetch;
pub mod proto;
pub mod ump;
pub mod vod_ahead;

#[cfg(test)]
mod live;

pub use client::{SabrConfig, SabrFailure, SabrStats, SabrStream, Segment};
pub use formats::{best_audio, best_video, AudioCodec, SabrFormat, Track, VideoCodec};
pub use proto::ClientInfo;
