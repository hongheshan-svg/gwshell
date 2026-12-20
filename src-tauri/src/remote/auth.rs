//! Password authentication (SPAKE2 with explicit key confirmation).
//!
//! Both endpoint ids go into the exchange. iroh has already tied those ids to
//! the TLS session, so a relayed or substituted peer derives a different key.
//! The controller confirms first: a guesser learns nothing from the host until
//! it has shown the right password, and each wrong guess costs one attempt.

use parking_lot::Mutex;
use ring::hmac;
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

const CONTROLLER_LABEL: &[u8] = b"gwshell-remote-v1 controller";
const HOST_LABEL: &[u8] = b"gwshell-remote-v1 host";

const FAILURE_WINDOW: Duration = Duration::from_secs(10 * 60);
const MAX_FAILURES_PER_PEER: usize = 5;
/// Endpoint ids are free to create, so a per-peer limit alone is no limit.
const MAX_FAILURES_TOTAL: usize = 30;
const MAX_KNOWN: usize = 64;

/// One side of an exchange that has sent its message and awaits the peer's.
pub struct Exchange {
    state: Spake2<Ed25519Group>,
    outbound: Vec<u8>,
    is_controller: bool,
}

/// Key confirmation values derived from a finished exchange.
pub struct Confirmation {
    key: hmac::Key,
    transcript: Vec<u8>,
}

impl Exchange {
    pub fn controller(password: &str, controller_id: &[u8], host_id: &[u8]) -> Self {
        let (state, outbound) = Spake2::<Ed25519Group>::start_a(
            &Password::new(password.as_bytes()),
            &Identity::new(controller_id),
            &Identity::new(host_id),
        );
        Self {
            state,
            outbound,
            is_controller: true,
        }
    }

    pub fn host(password: &str, controller_id: &[u8], host_id: &[u8]) -> Self {
        let (state, outbound) = Spake2::<Ed25519Group>::start_b(
            &Password::new(password.as_bytes()),
            &Identity::new(controller_id),
            &Identity::new(host_id),
        );
        Self {
            state,
            outbound,
            is_controller: false,
        }
    }

    pub fn message(&self) -> &[u8] {
        &self.outbound
    }

    pub fn finish(self, inbound: &[u8]) -> Result<Confirmation, String> {
        let secret = self
            .state
            .finish(inbound)
            .map_err(|_| "malformed authentication message".to_string())?;
        let (controller, host) = if self.is_controller {
            (self.outbound.as_slice(), inbound)
        } else {
            (inbound, self.outbound.as_slice())
        };
        let mut transcript = Vec::with_capacity(controller.len() + host.len());
        transcript.extend_from_slice(controller);
        transcript.extend_from_slice(host);
        Ok(Confirmation {
            key: hmac::Key::new(hmac::HMAC_SHA256, &secret),
            transcript,
        })
    }
}

impl Confirmation {
    fn input(&self, label: &[u8]) -> Vec<u8> {
        [label, &self.transcript].concat()
    }

    pub fn controller_tag(&self) -> Vec<u8> {
        hmac::sign(&self.key, &self.input(CONTROLLER_LABEL))
            .as_ref()
            .to_vec()
    }

    pub fn host_tag(&self) -> Vec<u8> {
        hmac::sign(&self.key, &self.input(HOST_LABEL))
            .as_ref()
            .to_vec()
    }

    /// Constant-time check of the controller's tag.
    pub fn verify_controller(&self, tag: &[u8]) -> bool {
        hmac::verify(&self.key, &self.input(CONTROLLER_LABEL), tag).is_ok()
    }

    /// Constant-time check of the host's tag.
    pub fn verify_host(&self, tag: &[u8]) -> bool {
        hmac::verify(&self.key, &self.input(HOST_LABEL), tag).is_ok()
    }
}

/// Limits password guesses per peer and across all peers.
#[derive(Default)]
pub struct AttemptLimiter {
    attempts: Mutex<HashMap<[u8; 32], Vec<Instant>>>,
    /// Who knew the password before. Strangers cannot lock them out by using
    /// up the attempts of all.
    known: Mutex<VecDeque<[u8; 32]>>,
}

impl AttemptLimiter {
    /// Reserve an attempt before the exchange starts. Counting up front stops
    /// parallel connections from all passing the check before any one fails.
    pub fn begin(&self, peer: &[u8; 32]) -> bool {
        self.begin_at(peer, Instant::now())
    }

    fn begin_at(&self, peer: &[u8; 32], now: Instant) -> bool {
        let mut attempts = self.attempts.lock();
        attempts.retain(|_, times| {
            times.retain(|t| now.saturating_duration_since(*t) < FAILURE_WINDOW);
            !times.is_empty()
        });
        let total: usize = attempts.values().map(Vec::len).sum();
        let own = attempts.get(peer).map_or(0, Vec::len);
        let crowded = total >= MAX_FAILURES_TOTAL && !self.known.lock().contains(peer);
        if crowded || own >= MAX_FAILURES_PER_PEER {
            return false;
        }
        attempts.entry(*peer).or_default().push(now);
        true
    }

    /// Forget a peer's attempts once it has authenticated.
    pub fn succeeded(&self, peer: &[u8; 32]) {
        self.attempts.lock().remove(peer);
        let mut known = self.known.lock();
        known.retain(|id| id != peer);
        known.push_back(*peer);
        if known.len() > MAX_KNOWN {
            known.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(controller_pw: &str, host_pw: &str, host_seen_by_controller: &[u8]) -> (bool, bool) {
        let a = Exchange::controller(controller_pw, b"controller", host_seen_by_controller);
        let b = Exchange::host(host_pw, b"controller", b"host");
        let (msg_a, msg_b) = (a.message().to_vec(), b.message().to_vec());
        let a = a.finish(&msg_b).unwrap();
        let b = b.finish(&msg_a).unwrap();
        (
            b.verify_controller(&a.controller_tag()),
            a.verify_host(&b.host_tag()),
        )
    }

    #[test]
    fn matching_passwords_confirm_both_ways() {
        assert_eq!(run("s3cret", "s3cret", b"host"), (true, true));
    }

    #[test]
    fn wrong_password_fails_both_ways() {
        assert_eq!(run("guess", "s3cret", b"host"), (false, false));
    }

    #[test]
    fn substituted_host_identity_fails() {
        assert_eq!(run("s3cret", "s3cret", b"attacker"), (false, false));
    }

    #[test]
    fn a_tag_cannot_be_reflected_back() {
        let a = Exchange::controller("pw", b"c", b"h");
        let b = Exchange::host("pw", b"c", b"h");
        let msg_b = b.message().to_vec();
        let a = a.finish(&msg_b).unwrap();
        assert!(!a.verify_host(&a.controller_tag()));
    }

    #[test]
    fn malformed_message_is_an_error() {
        assert!(Exchange::host("pw", b"c", b"h").finish(b"junk").is_err());
    }

    #[test]
    fn limiter_blocks_one_peer_then_recovers() {
        let limiter = AttemptLimiter::default();
        let start = Instant::now();
        let peer = [1u8; 32];
        for _ in 0..MAX_FAILURES_PER_PEER {
            assert!(limiter.begin_at(&peer, start));
        }
        assert!(!limiter.begin_at(&peer, start));
        assert!(limiter.begin_at(&[2u8; 32], start));
        assert!(limiter.begin_at(&peer, start + FAILURE_WINDOW));
    }

    #[test]
    fn limiter_blocks_rotating_identities() {
        let limiter = AttemptLimiter::default();
        let start = Instant::now();
        for i in 0..MAX_FAILURES_TOTAL {
            assert!(limiter.begin_at(&[i as u8; 32], start));
        }
        assert!(!limiter.begin_at(&[0xff; 32], start));
        // Somebody who got in before still may, as often as anyone.
        limiter.succeeded(&[0xff; 32]);
        for _ in 0..MAX_FAILURES_PER_PEER {
            assert!(limiter.begin_at(&[0xff; 32], start));
        }
        assert!(!limiter.begin_at(&[0xff; 32], start));
    }

    #[test]
    fn success_clears_the_peer() {
        let limiter = AttemptLimiter::default();
        let peer = [1u8; 32];
        for _ in 0..MAX_FAILURES_PER_PEER {
            limiter.begin(&peer);
        }
        limiter.succeeded(&peer);
        assert!(limiter.begin(&peer));
    }
}
