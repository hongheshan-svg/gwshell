//! Splitting captured sound into packets. Uncompressed on purpose: 1.5 Mbit/s
//! is small next to the video, and a codec would add latency.

/// 5 ms of 48 kHz stereo, which fits one datagram on any path.
const SAMPLES: usize = 240 * 2;

#[derive(Default)]
pub struct Packetizer {
    pending: Vec<i16>,
    sequence: u32,
}

impl Packetizer {
    /// Each packet is a big-endian sequence number and little-endian samples.
    pub fn push(&mut self, samples: &[i16], mut send: impl FnMut(Vec<u8>)) {
        self.pending.extend_from_slice(samples);
        let whole = self.pending.len() / SAMPLES * SAMPLES;
        for chunk in self.pending[..whole].chunks_exact(SAMPLES) {
            let sequence = self.sequence;
            self.sequence = sequence.wrapping_add(1);
            // Silence need not travel; the gap in the numbers stands for it.
            if chunk.iter().all(|s| *s == 0) {
                continue;
            }
            let mut packet = Vec::with_capacity(4 + SAMPLES * 2);
            packet.extend_from_slice(&sequence.to_be_bytes());
            packet.extend(chunk.iter().flat_map(|s| s.to_le_bytes()));
            send(packet);
        }
        self.pending.drain(..whole);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_even_sized_and_silence_leaves_a_gap() {
        let mut packetizer = Packetizer::default();
        let mut sent = Vec::new();
        packetizer.push(&[1; 300], |p| sent.push(p));
        assert!(sent.is_empty());
        packetizer.push(&[1; 180], |p| sent.push(p));
        packetizer.push(&[0; 480], |p| sent.push(p));
        packetizer.push(&[-2; 480], |p| sent.push(p));
        assert_eq!(sent.len(), 2);
        assert!(sent.iter().all(|p| p.len() == 964));
        assert_eq!(sent[0][..6], [0, 0, 0, 0, 1, 0]);
        assert_eq!(sent[1][..6], [0, 0, 0, 2, 0xfe, 0xff]);
    }
}
