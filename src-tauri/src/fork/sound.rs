//! A song as plain sound, for the preview on a client.
//!
//! `WebKit`'s own player waits 0.3 to 4 seconds before a long song sounds, even with its bytes at hand. So the host
//! decodes the song with the decks' decoder, which starts at any frame at once, and the page plays the samples as
//! they come (`sound.ts`). They are addressed in bytes like a file's, so `near.rs` keeps and warms them like one.

use std::io::ErrorKind;
use std::path::PathBuf;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use rbl_deck::decode::Streamer;

/// Stereo samples of 16 bits, little-endian, at this rate.
const RATE: u32 = 44_100;
const FRAME: u64 = 4;
pub const KIND: &str = "audio/x-rbxport-sound";
/// Frames decoded at a time: small enough that the first ones leave at once.
const BLOCK: usize = 4096;

/// What `headers` ask for of the song at `path`. 415 when its length is unknown or it cannot be decoded: the page then
/// plays the file itself.
pub async fn sound(path: PathBuf, headers: &HeaderMap) -> Response {
    let headers = headers.clone();
    let (begin, begun) = tokio::sync::oneshot::channel();
    let (send, receive) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    tokio::task::spawn_blocking(move || {
        let opened = Streamer::open(&path, RATE).ok().filter(|song| song.total_frames() > 0);
        let Some(mut song) = opened else {
            let _ = begin.send(Err(StatusCode::UNSUPPORTED_MEDIA_TYPE));
            return;
        };
        let size = song.total_frames() * FRAME;
        let whole = headers.get(header::RANGE).is_none();
        let Some((from, to)) = (if whole { Some((0, size - 1)) } else { super::near::range(&headers, size) }) else {
            let _ = begin.send(Err(StatusCode::RANGE_NOT_SATISFIABLE));
            return;
        };
        if song.seek(from / FRAME).is_err() {
            let _ = begin.send(Err(StatusCode::UNSUPPORTED_MEDIA_TYPE));
            return;
        }
        if begin.send(Ok((from, to, size, whole))).is_err() {
            return;
        }
        let mut before = usize::try_from(from % FRAME).unwrap_or(0);
        let mut left = usize::try_from(to - from + 1).unwrap_or(usize::MAX);
        let mut block = vec![0_f32; BLOCK * 2];
        while left > 0 {
            let frames = match song.fill(&mut block) {
                Ok(frames) => frames,
                Err(_) => {
                    let _ = send.blocking_send(Err(ErrorKind::InvalidData.into()));
                    return;
                }
            };
            // A file can hold less than it declares. The rest is silence, as on a deck.
            let mut bytes = Vec::with_capacity(BLOCK * 4);
            if frames == 0 {
                bytes.resize(BLOCK * 4, 0);
            } else {
                bytes.extend(block.iter().take(frames * 2).flat_map(|sample| whole_sample(*sample).to_le_bytes()));
            }
            let part = Bytes::from(bytes).slice(before..);
            before = 0;
            let part = part.slice(..part.len().min(left));
            left -= part.len();
            if send.blocking_send(Ok(part)).is_err() {
                return;
            }
        }
    });
    match begun.await {
        Ok(Ok((from, to, size, whole))) => {
            let body = Body::from_stream(futures_util::stream::unfold(receive, |mut receive| async move { receive.recv().await.map(|item| (item, receive)) }));
            let mut response = Response::new(body);
            *response.status_mut() = if whole { StatusCode::OK } else { StatusCode::PARTIAL_CONTENT };
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(KIND));
            headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(to - from + 1));
            if let (false, Ok(range)) = (whole, HeaderValue::from_str(&format!("bytes {from}-{to}/{size}"))) {
                headers.insert(header::CONTENT_RANGE, range);
            }
            response
        }
        Ok(Err(status)) => status.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// The scale symphonia read a 16-bit sample with, so such a file arrives as it is.
#[allow(clippy::cast_possible_truncation)]
fn whole_sample(sample: f32) -> i16 {
    (sample * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
mod tests {
    use super::*;

    /// A WAV of `frames` stereo frames at 44.1 kHz, and its samples as bytes.
    fn wav(path: &std::path::Path, frames: u32) -> Vec<u8> {
        let sound: Vec<u8> = (0..frames).flat_map(|n| [(n % 30_000) as i16, -((n % 20_000) as i16)]).flat_map(i16::to_le_bytes).collect();
        let size = sound.len() as u32;
        let mut file = Vec::new();
        file.extend(b"RIFF");
        file.extend((36 + size).to_le_bytes());
        file.extend(b"WAVEfmt ");
        file.extend(16_u32.to_le_bytes());
        for part in [1_u16, 2] { file.extend(part.to_le_bytes()) }
        for part in [44_100_u32, 176_400] { file.extend(part.to_le_bytes()) }
        for part in [4_u16, 16] { file.extend(part.to_le_bytes()) }
        file.extend(b"data");
        file.extend(size.to_le_bytes());
        file.extend(&sound);
        std::fs::write(path, file).unwrap();
        sound
    }

    async fn ask(path: &std::path::Path, range: Option<&str>) -> (StatusCode, Option<String>, Vec<u8>) {
        let mut headers = HeaderMap::new();
        if let Some(range) = range { headers.insert(header::RANGE, range.parse().unwrap()); }
        let response = sound(path.to_owned(), &headers).await;
        let range = response.headers().get(header::CONTENT_RANGE).map(|value| value.to_str().unwrap().to_owned());
        (response.status(), range, axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn any_part_of_a_song_is_the_same_sound_as_in_the_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        let whole = wav(&path, 100_000);
        assert_eq!(ask(&path, None).await, (StatusCode::OK, None, whole.clone()));
        for (from, to) in [(0, 65_535), (65_536, 131_071), (200_001, 200_010), (399_990, 399_999)] {
            let (status, range, part) = ask(&path, Some(&format!("bytes={from}-{to}"))).await;
            assert_eq!((status, range.as_deref()), (StatusCode::PARTIAL_CONTENT, Some(format!("bytes {from}-{to}/400000").as_str())));
            assert_eq!(part, whole[from..=to], "{from}-{to}");
        }
        assert_eq!(ask(&path, Some("bytes=390000-")).await.2, whole[390_000..]);
        assert_eq!(ask(&path, Some("bytes=400000-")).await.0, StatusCode::RANGE_NOT_SATISFIABLE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_is_no_song_is_left_to_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp3");
        std::fs::write(&path, b"not a song").unwrap();
        assert_eq!(ask(&path, None).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(ask(&dir.path().join("gone.mp3"), None).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
}
