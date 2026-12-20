//! Sound on the wire: Opus without its look-ahead, in pieces of 5 ms. Its
//! bytes are so few that a lossy line gets each piece twice.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use unsafe_libopus::{
    opus_decode, opus_decoder_create, opus_decoder_destroy, opus_encode, opus_encoder_create,
    opus_encoder_ctl, opus_encoder_destroy, OpusDecoder, OpusEncoder,
    OPUS_APPLICATION_RESTRICTED_LOWDELAY, OPUS_SET_BITRATE_REQUEST,
    OPUS_SET_PACKET_LOSS_PERC_REQUEST,
};

const RATE: i32 = 48_000;
const CHANNELS: usize = 2;
/// 5 ms of both channels.
pub const SAMPLES: usize = 240 * CHANNELS;
/// Music in stereo is indistinguishable from the original well below this.
const BITS_PER_SECOND: i32 = 192_000;
const MAX_PIECE: usize = 1000;

pub struct Encoder(*mut OpusEncoder);

// SAFETY: the state belongs to this value alone and is used by `&mut` only.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new() -> Result<Self, String> {
        let mut error = 0;
        // SAFETY: plain values and a valid place for the error.
        let state = unsafe {
            opus_encoder_create(
                RATE,
                CHANNELS as i32,
                OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut error,
            )
        };
        if state.is_null() || error != 0 {
            return Err(format!("sound encoder: error {error}"));
        }
        // SAFETY: a valid state, and both requests take one number.
        unsafe {
            opus_encoder_ctl!(state, OPUS_SET_BITRATE_REQUEST, BITS_PER_SECOND);
            // Leans less on earlier pieces, which may be missing.
            opus_encoder_ctl!(state, OPUS_SET_PACKET_LOSS_PERC_REQUEST, 5i32);
        }
        Ok(Self(state))
    }

    pub fn encode(&mut self, samples: &[i16; SAMPLES]) -> Option<Vec<u8>> {
        let mut piece = vec![0; MAX_PIECE];
        // SAFETY: the lengths are those of the two buffers.
        let len = unsafe {
            opus_encode(
                self.0,
                samples.as_ptr(),
                (SAMPLES / CHANNELS) as i32,
                piece.as_mut_ptr(),
                MAX_PIECE as i32,
            )
        };
        piece.truncate(usize::try_from(len).ok().filter(|len| *len > 0)?);
        Some(piece)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by `new` and dropped once.
        unsafe { opus_encoder_destroy(self.0) }
    }
}

struct Decoder(*mut OpusDecoder);

// SAFETY: as for the encoder.
unsafe impl Send for Decoder {}

impl Decoder {
    fn new() -> Result<Self, String> {
        let mut error = 0;
        // SAFETY: plain values and a valid place for the error.
        let state = unsafe { opus_decoder_create(RATE, CHANNELS as i32, &mut error) };
        if state.is_null() || error != 0 {
            return Err(format!("sound decoder: error {error}"));
        }
        Ok(Self(state))
    }

    /// Without a piece, what it may have sounded like.
    fn decode(&mut self, piece: Option<&[u8]>) -> [i16; SAMPLES] {
        let mut samples = [0; SAMPLES];
        let (data, len) = match piece.filter(|p| !p.is_empty() && p.len() <= MAX_PIECE) {
            Some(piece) => (piece.as_ptr(), piece.len() as i32),
            None => (std::ptr::null(), 0),
        };
        // SAFETY: the lengths are those of the two buffers; more than fits
        // into `samples` is refused with an error and leaves it as it is.
        unsafe {
            opus_decode(
                self.0,
                data,
                len,
                samples.as_mut_ptr(),
                (SAMPLES / CHANNELS) as i32,
                0,
            )
        };
        samples
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by `new` and dropped once.
        unsafe { opus_decoder_destroy(self.0) }
    }
}

/// A longer gap is silence, which is not sent.
const MOST_LOST: i32 = 8;
/// So far behind means that the sound was started anew.
const ANEW: i32 = -64;
/// How long to wait for a late piece or its copy.
const PATIENCE: Duration = Duration::from_millis(15);

/// Puts the pieces in order, drops copies and fills in what is lost.
pub struct Incoming {
    decoder: Decoder,
    next: Option<u32>,
    early: BTreeMap<u32, Vec<u8>>,
    waiting_since: Option<Instant>,
}

impl Incoming {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            decoder: Decoder::new()?,
            next: None,
            early: BTreeMap::new(),
            waiting_since: None,
        })
    }

    /// When to call `give_up` at the latest.
    pub fn deadline(&self) -> Option<Instant> {
        self.waiting_since.map(|since| since + PATIENCE)
    }

    pub fn take(
        &mut self,
        now: Instant,
        sequence: u32,
        piece: &[u8],
        out: &mut impl FnMut(u32, &[i16; SAMPLES]),
    ) {
        let ahead = self
            .next
            .map_or(i32::MAX, |next| sequence.wrapping_sub(next) as i32);
        if (ANEW + 1..0).contains(&ahead) {
            return;
        }
        if !(0..=MOST_LOST).contains(&ahead) {
            while !self.early.is_empty() {
                self.give_up(now, out);
            }
            self.next = Some(sequence);
        }
        self.early.insert(sequence, piece.to_vec());
        self.drain(now, out);
    }

    /// Stop waiting for the piece that is due.
    pub fn give_up(&mut self, now: Instant, out: &mut impl FnMut(u32, &[i16; SAMPLES])) {
        if let Some(next) = self.next {
            // The numbers come from outside and wrap around, so only what lies
            // just ahead counts: filling any other gap would take forever.
            let ahead = |sequence: &u32| sequence.wrapping_sub(next);
            self.early
                .retain(|sequence, _| ahead(sequence) <= MOST_LOST as u32);
            let gap = self.early.keys().map(ahead).min().unwrap_or(0);
            for lost in 0..gap {
                out(next.wrapping_add(lost), &self.decoder.decode(None));
            }
            self.next = Some(next.wrapping_add(gap));
        }
        self.drain(now, out);
    }

    fn drain(&mut self, now: Instant, out: &mut impl FnMut(u32, &[i16; SAMPLES])) {
        while let Some((next, piece)) = self.next.and_then(|n| Some((n, self.early.remove(&n)?))) {
            out(next, &self.decoder.decode(Some(&piece)));
            self.next = Some(next.wrapping_add(1));
            self.waiting_since = None;
        }
        if self.early.is_empty() {
            self.waiting_since = None;
        } else {
            self.waiting_since.get_or_insert(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(piece: usize) -> [i16; SAMPLES] {
        std::array::from_fn(|i| {
            let at = (piece * SAMPLES + i) / CHANNELS;
            let wave = (at as f64 / 48_000.0 * 440.0 * std::f64::consts::TAU).sin();
            (wave * if i % 2 == 0 { 9000.0 } else { 4500.0 }) as i16
        })
    }

    /// The largest jump from one sample of the left channel to the next.
    fn jump(sound: &[i16]) -> i32 {
        let left: Vec<i32> = sound.iter().step_by(2).map(|s| i32::from(*s)).collect();
        left.windows(2).map(|w| (w[1] - w[0]).abs()).max().unwrap()
    }

    #[test]
    fn a_tone_survives_loss_copies_and_a_wrong_order() {
        let mut encoder = Encoder::new().unwrap();
        let pieces: Vec<_> = (0..200)
            .map(|i| encoder.encode(&tone(i)).unwrap())
            .collect();
        let bytes: usize = pieces.iter().map(Vec::len).sum();
        assert!(bytes < 30_000, "{bytes} bytes for a second");
        let mut incoming = Incoming::new().unwrap();
        let (mut sound, mut order) = (Vec::new(), Vec::new());
        let mut out = |sequence: u32, samples: &[i16; SAMPLES]| {
            order.push(sequence);
            sound.extend_from_slice(samples);
        };
        let start = Instant::now();
        for i in 0..200u32 {
            let now = start + Duration::from_millis(5) * i;
            // 50 is lost, 100 and 101 swap places, 120 comes twice.
            let which = match i {
                50 => continue,
                100 => 101,
                101 => 100,
                other => other,
            };
            incoming.take(now, which, &pieces[which as usize], &mut out);
            if which == 120 {
                incoming.take(now, which, &pieces[120], &mut out);
            }
            if incoming.deadline().is_some_and(|at| at <= now) {
                incoming.give_up(now, &mut out);
            }
        }
        assert_eq!(order, (0..200).collect::<Vec<_>>());
        // After the start, a 440 Hz tone never moves faster than this.
        assert!(
            jump(&sound[SAMPLES * 4..]) < 900,
            "{}",
            jump(&sound[SAMPLES * 4..])
        );
        let right = sound[SAMPLES * 4..].iter().skip(1).step_by(2);
        let right = right.map(|s| s.unsigned_abs()).max().unwrap();
        assert!((4200..4900).contains(&right), "{right}");
    }

    #[test]
    fn silence_and_a_new_start_are_no_loss() {
        let mut encoder = Encoder::new().unwrap();
        let mut incoming = Incoming::new().unwrap();
        let piece = encoder.encode(&tone(0)).unwrap();
        let mut order = Vec::new();
        for sequence in [0, 1, 400, 401, 0, 1] {
            incoming.take(Instant::now(), sequence, &piece, &mut |s, _| order.push(s));
        }
        assert_eq!(order, [0, 1, 400, 401, 0, 1]);
        assert_eq!(incoming.deadline(), None);
    }

    #[test]
    fn wild_jumps_are_not_filled_in() {
        let start = Instant::now();
        let runs: [&[u32]; 3] = [
            &[0, 3, 5, 1_000_000],
            &[u32::MAX - 2, 0, u32::MAX, 3, 2],
            &[7, 9, 12, 15, 0x8000_0007, 2, 4],
        ];
        for sequences in runs {
            let mut incoming = Incoming::new().unwrap();
            let mut heard = 0;
            for (i, sequence) in sequences.iter().enumerate() {
                let now = start + Duration::from_millis(i as u64);
                incoming.take(now, *sequence, &[], &mut |_, _| heard += 1);
            }
            // One gap at a time, and no more gaps than pieces may be early.
            for _ in 0..=MOST_LOST {
                incoming.give_up(start + PATIENCE, &mut |_, _| heard += 1);
            }
            assert!(heard < 40, "{heard} pieces from {sequences:?}");
            assert!(incoming.early.is_empty() && incoming.deadline().is_none());
        }
    }

    #[test]
    fn nonsense_makes_no_harm() {
        let mut incoming = Incoming::new().unwrap();
        let mut heard = 0;
        let mut seed = 1u32;
        for sequence in 0..3000 {
            let piece: Vec<u8> = (0..sequence as usize % 1400)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    (seed >> 16) as u8
                })
                .collect();
            incoming.take(Instant::now(), sequence, &piece, &mut |_, _| heard += 1);
        }
        assert_eq!(heard, 3000);
    }
}
