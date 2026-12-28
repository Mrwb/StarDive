//! Binary media frames: `[1 byte kind][8 bytes float64 ts][4 bytes uint32 seq][payload]`,
//! header big endian (struct `>BdI`, 13 bytes).

pub const HEADER_BYTES: usize = 13;
pub const DISPLAY_PRIORITY_FOREGROUND: u8 = 2;
pub const DISPLAY_PRIORITY_REFERENCE: u8 = 3;
pub const DISPLAY_PRIORITY_PREVIEW: u8 = 4;
const DISPLAY_SEGMENT_CHUNK_BYTES: usize = 8192;
const DISPLAY_SEGMENT_MAX_BODY: usize = 4 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaKind {
    /// Client -> brain JPEG screen frame.
    ScreenFrame = 1,
    /// Client -> brain PCM16 24 kHz mono audio.
    AudioIn = 2,
    /// Brain -> client PCM16 24 kHz mono agent voice.
    VoiceOut = 3,
    /// Owner-only client -> brain linked multi-display frame segment (`screen.segments.v1`).
    DisplaySegment = 4,
}

impl MediaKind {
    pub fn from_byte(b: u8) -> Option<MediaKind> {
        match b {
            1 => Some(MediaKind::ScreenFrame),
            2 => Some(MediaKind::AudioIn),
            3 => Some(MediaKind::VoiceOut),
            4 => Some(MediaKind::DisplaySegment),
            _ => None,
        }
    }
}

pub fn encode(kind: MediaKind, ts: f64, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_BYTES + payload.len());
    out.push(kind as u8);
    out.extend_from_slice(&ts.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode(frame: &[u8]) -> Result<(MediaKind, f64, u32, &[u8]), String> {
    if frame.len() < HEADER_BYTES {
        return Err("short media frame".into());
    }
    let kind = MediaKind::from_byte(frame[0]).ok_or("unknown media kind")?;
    let ts = f64::from_be_bytes(frame[1..9].try_into().unwrap());
    let seq = u32::from_be_bytes(frame[9..13].try_into().unwrap());
    if !ts.is_finite() || ts < 0.0 {
        return Err("invalid media timestamp".into());
    }
    if kind == MediaKind::DisplaySegment {
        let body = &frame[HEADER_BYTES..];
        if body.len() < 17 {
            return Err("short display segment".into());
        }
        let number = |i: usize| u32::from_be_bytes(body[i..i + 4].try_into().unwrap());
        let offset = number(4);
        let length = number(8);
        let prefix = if offset == 0 { 49 } else { 17 };
        let count = body.len().saturating_sub(prefix);
        if number(0) == 0
            || number(13) == 0
            || !(2..=4).contains(&body[12])
            || length > 4 << 20
            || !(1..=8192).contains(&count)
            || count > length.saturating_sub(offset) as usize
        {
            return Err("invalid display segment".into());
        }
    }
    Ok((kind, ts, seq, &frame[HEADER_BYTES..]))
}

/// Encode one display frame (metadata JSON + JPEG bytes) into `screen.segments.v1`
/// binary packets compatible with `freefall.server.display_stream.DisplayInbox`.
#[allow(clippy::too_many_arguments)]
pub fn encode_display_segments(
    source_id: u32,
    priority: u8,
    source_seq: u32,
    frame_seq: u32,
    ts: f64,
    width: u32,
    height: u32,
    scale: f64,
    captured: f64,
    jpeg: &[u8],
) -> Result<Vec<Vec<u8>>, String> {
    if source_id == 0 || source_seq == 0 || !(2..=4).contains(&priority) || !ts.is_finite() || ts < 0.0 {
        return Err("invalid display segment parameters".into());
    }
    if jpeg.is_empty() || width == 0 || height == 0 {
        return Err("empty display frame".into());
    }
    let clamped_captured = if captured.is_finite() && captured >= 0.0 {
        captured.min(ts)
    } else {
        ts
    };
    let meta = serde_json::json!({
        "seq": frame_seq,
        "display": source_id,
        "width": width,
        "height": height,
        "scale": scale,
        "captured": clamped_captured,
    })
    .to_string();
    let meta_bytes = meta.as_bytes();
    if meta_bytes.is_empty() || meta_bytes.len() > 2048 {
        return Err("display metadata length out of bounds".into());
    }
    let total_len = 2 + meta_bytes.len() + jpeg.len();
    if total_len > DISPLAY_SEGMENT_MAX_BODY {
        return Err("display frame exceeds 4 MiB segment cap".into());
    }
    let mut body = Vec::with_capacity(total_len);
    body.extend_from_slice(&(meta_bytes.len() as u16).to_be_bytes());
    body.extend_from_slice(meta_bytes);
    body.extend_from_slice(jpeg);
    let digest = crate::owner::sha256(&body);

    let mut packets = Vec::with_capacity(total_len.div_ceil(DISPLAY_SEGMENT_CHUNK_BYTES));
    let mut offset = 0usize;
    while offset < body.len() {
        let end = (offset + DISPLAY_SEGMENT_CHUNK_BYTES).min(body.len());
        let chunk = &body[offset..end];
        let extra = if offset == 0 { 32 } else { 0 };
        let mut payload = Vec::with_capacity(17 + extra + chunk.len());
        payload.extend_from_slice(&source_id.to_be_bytes());
        payload.extend_from_slice(&(offset as u32).to_be_bytes());
        payload.extend_from_slice(&(body.len() as u32).to_be_bytes());
        payload.push(priority);
        payload.extend_from_slice(&source_seq.to_be_bytes());
        if offset == 0 {
            payload.extend_from_slice(&digest);
        }
        payload.extend_from_slice(chunk);
        packets.push(encode(MediaKind::DisplaySegment, ts, frame_seq, &payload));
        offset = end;
    }
    Ok(packets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_matches_python_struct_layout() {
        let f = encode(MediaKind::ScreenFrame, 0.5, 17, b"jpeg");
        // struct.pack(">BdI", 1, 0.5, 17) in Python
        assert_eq!(&f[..13], &[1, 0x3f, 0xe0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 17]);
        let (k, ts, seq, p) = decode(&f).unwrap();
        assert_eq!((k, ts, seq, p), (MediaKind::ScreenFrame, 0.5, 17, &b"jpeg"[..]));
        assert!(decode(&f[..5]).is_err());
        assert!(decode(&encode(MediaKind::VoiceOut, f64::NAN, 1, b"")).is_err());
    }

    #[test]
    fn display_segment_has_a_distinct_source_counter_and_a_bounded_body() {
        let mut payload = vec![0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 3, 2, 0, 0, 0, 1];
        payload.extend_from_slice(&[0u8; 32]);
        payload.extend_from_slice(b"abc");
        let packet = |p: &[u8]| encode(MediaKind::DisplaySegment, 0.5, 9, p);
        assert_eq!(decode(&packet(&payload)).unwrap().2, 9);
        assert!(decode(&packet(&payload[..49])).is_err());
        payload[16] = 0;
        assert!(decode(&packet(&payload)).is_err());
        assert!(decode(&packet(&payload[..8])).is_err());
    }

    #[test]
    fn encode_display_segments_chunks_and_hashes_multi_packet_frames() {
        let fake_jpeg = vec![0xAB; 20_000];
        let packets = encode_display_segments(
            2,
            DISPLAY_PRIORITY_REFERENCE,
            4,
            19,
            2.5,
            1280,
            720,
            1.0,
            2.4,
            &fake_jpeg,
        )
        .unwrap();
        assert_eq!(packets.len(), 3);
        let mut body = Vec::new();
        let mut digest = [0u8; 32];
        for (i, pkt) in packets.iter().enumerate() {
            let (kind, ts, seq, payload) = decode(pkt).unwrap();
            assert_eq!(kind, MediaKind::DisplaySegment);
            assert_eq!(ts, 2.5);
            assert_eq!(seq, 19);
            assert_eq!(u32::from_be_bytes(payload[0..4].try_into().unwrap()), 2);
            assert_eq!(payload[12], DISPLAY_PRIORITY_REFERENCE);
            assert_eq!(u32::from_be_bytes(payload[13..17].try_into().unwrap()), 4);
            if i == 0 {
                digest.copy_from_slice(&payload[17..49]);
                body.extend_from_slice(&payload[49..]);
            } else {
                body.extend_from_slice(&payload[17..]);
            }
        }
        assert_eq!(crate::owner::sha256(&body), digest);
        let meta_len = u16::from_be_bytes(body[0..2].try_into().unwrap()) as usize;
        let meta: serde_json::Value = serde_json::from_slice(&body[2..2 + meta_len]).unwrap();
        assert_eq!(meta["seq"], 19);
        assert_eq!(meta["display"], 2);
        assert_eq!(meta["width"], 1280);
        assert_eq!(meta["height"], 720);
        assert_eq!(&body[2 + meta_len..], fake_jpeg.as_slice());
    }
}
