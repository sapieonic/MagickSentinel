//! Reads a call back out of the gateway's object store, `…/<channel>/<seq>.opus`.

use anyhow::{ensure, Context, Result};
use audiopus::{coder::Decoder, Channels, SampleRate};
use sentinel_capture::{FRAME_SAMPLES, SAMPLE_RATE};
use std::path::Path;

/// One channel's audio, 16 kHz mono. Fails if a segment is missing or malformed.
pub fn read_channel(call: &Path, channel: u8) -> Result<Vec<i16>> {
    let dir = call.join(channel.to_string());
    let mut segments: Vec<_> = std::fs::read_dir(&dir)
        .with_context(|| format!("nothing uploaded in {}", dir.display()))?
        .map(|e| Ok(e?.path()))
        .collect::<Result<_>>()?;
    segments.sort();
    let mut decoder = Decoder::new(SampleRate::Hz16000, Channels::Mono)?;
    let mut out = Vec::with_capacity(segments.len() * SAMPLE_RATE as usize);
    for (seq, path) in segments.iter().enumerate() {
        ensure!(
            path.file_stem().is_some_and(|s| s.to_string_lossy() == format!("{seq:08}")),
            "segment {seq} is missing; found {}",
            path.display()
        );
        let bytes = std::fs::read(path)?;
        let (mut at, mut packets) = (0, 0);
        while at < bytes.len() {
            let head = bytes.get(at..at + 2).context("a packet length is cut short")?;
            let len = u16::from_le_bytes([head[0], head[1]]) as usize;
            let packet = bytes.get(at + 2..at + 2 + len).context("a packet is cut short")?;
            let mut frame = [0i16; FRAME_SAMPLES];
            // No packet at all stands for audio that was not captured.
            if len > 0 {
                let n = decoder.decode(Some(packet), &mut frame[..], false)?;
                ensure!(n == FRAME_SAMPLES, "a packet of {n} samples");
            }
            out.extend_from_slice(&frame);
            at += 2 + len;
            packets += 1;
        }
        ensure!(packets == 50, "segment {seq} has {packets} packets");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::content;
    use crate::voice::{Speaker, Voice};
    use sentinel_agent::encode::SegmentEncoder;
    use sentinel_core::protocol::Channel;

    #[test]
    fn what_the_agent_encodes_is_read_back_and_a_missing_segment_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let channel = dir.path().join("1");
        std::fs::create_dir(&channel).unwrap();
        let mut encoder = SegmentEncoder::new(Channel::Near).unwrap();
        let voice = Voice::new(Speaker::Near).render(SAMPLE_RATE, 4_000);
        for frame in voice.chunks_exact(FRAME_SAMPLES) {
            if let Some(s) = encoder.push_frame(frame).unwrap() {
                std::fs::write(channel.join(format!("{:08}.opus", s.seq)), &s.payload).unwrap();
            }
        }
        let heard = read_channel(dir.path(), 1).unwrap();
        assert_eq!(heard.len(), 4 * SAMPLE_RATE as usize);
        assert!(content(&heard).is_only(Speaker::Near), "{:?}", content(&heard));
        std::fs::remove_file(channel.join("00000001.opus")).unwrap();
        assert!(read_channel(dir.path(), 1).unwrap_err().to_string().contains("segment 1"));
    }
}
