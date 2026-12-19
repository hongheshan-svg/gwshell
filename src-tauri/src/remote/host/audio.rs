//! Splitting captured sound into packets.

use crate::remote::sound::{Encoder, SAMPLES};
use std::collections::VecDeque;

/// How many packets later a copy follows: losses often come in pairs.
const COPY_AFTER: usize = 2;
/// Silent pieces still sent, so that the last sound fades out properly and
/// is not taken for lost.
const FADE: u32 = 8;

pub struct Packetizer {
    encoder: Encoder,
    pending: Vec<i16>,
    sequence: u32,
    silent: u32,
    recent: VecDeque<Vec<u8>>,
}

impl Packetizer {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            encoder: Encoder::new()?,
            pending: Vec::new(),
            sequence: 0,
            silent: FADE,
            recent: VecDeque::new(),
        })
    }

    /// Each packet is a big-endian sequence number and 5 ms of sound. With
    /// `twice` a copy of each follows, for a line that loses some.
    pub fn push(&mut self, samples: &[i16], twice: bool, mut send: impl FnMut(Vec<u8>)) {
        self.pending.extend_from_slice(samples);
        let pending = std::mem::take(&mut self.pending);
        let mut chunks = pending.chunks_exact(SAMPLES);
        for chunk in &mut chunks {
            let sequence = self.sequence;
            self.sequence = sequence.wrapping_add(1);
            let Ok(chunk) = <&[i16; SAMPLES]>::try_from(chunk) else {
                continue;
            };
            // Silence need not travel; the gap in the numbers stands for it.
            self.silent = if chunk.iter().all(|s| *s == 0) {
                self.silent.saturating_add(1)
            } else {
                0
            };
            if self.silent > FADE {
                self.recent.clear();
                continue;
            }
            let Some(piece) = self.encoder.encode(chunk) else {
                continue;
            };
            let packet = [&sequence.to_be_bytes()[..], &piece].concat();
            send(packet.clone());
            self.recent.push_back(packet);
            if self.recent.len() > COPY_AFTER {
                if let Some(copy) = self.recent.pop_front().filter(|_| twice) {
                    send(copy);
                }
            }
        }
        self.pending = chunks.remainder().to_vec();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_are_numbered_and_long_silence_leaves_a_gap() {
        let mut packetizer = Packetizer::new().unwrap();
        let mut sent = Vec::new();
        packetizer.push(&[0; 480], false, |p| sent.push(p[3]));
        packetizer.push(&[100; 300], false, |p| sent.push(p[3]));
        assert!(sent.is_empty());
        packetizer.push(&[100; 180], false, |p| sent.push(p[3]));
        packetizer.push(&[0; 480 * 20], false, |p| sent.push(p[3]));
        packetizer.push(&[100; 480], false, |p| sent.push(p[3]));
        assert_eq!(sent, [1, 2, 3, 4, 5, 6, 7, 8, 9, 22]);
    }

    #[test]
    fn copies_follow_a_little_later() {
        let mut packetizer = Packetizer::new().unwrap();
        let mut sent = Vec::new();
        packetizer.push(&[100; 480 * 4], true, |p| sent.push(p[3]));
        assert_eq!(sent, [0, 1, 2, 0, 3, 1]);
    }
}
