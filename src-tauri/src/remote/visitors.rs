//! One-time passwords, and whom the user has already let in.

use super::rendezvous::random_digits;
use std::time::{Duration, Instant};

type Peer = [u8; 32];

const CODE_DIGITS: u32 = 8;
const CODE_LIFETIME: Duration = Duration::from_secs(24 * 3600);
/// How long someone whose connection broke may return as before.
const RETURN_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Whether a password is a one-time one. Its form tells the two kinds apart,
/// so a permanent password must never look like this.
pub fn is_temporary(password: &str) -> bool {
    password.len() == CODE_DIGITS as usize && password.bytes().all(|b| b.is_ascii_digit())
}

/// The latest controller, as long as it may come back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visitor {
    peer: Peer,
    /// The one-time password it came in with, which works for nobody else.
    code: Option<String>,
    pub approved: bool,
    /// Unset while the session lasts.
    until: Option<Instant>,
}

#[derive(Default)]
pub struct Visitors {
    code: Option<(String, Instant)>,
    latest: Option<Visitor>,
}

impl Visitors {
    /// The one-time password to show.
    pub fn code(&mut self, now: Instant) -> String {
        let fresh =
            |(_, since): &&(String, Instant)| now.saturating_duration_since(*since) < CODE_LIFETIME;
        if let Some((code, _)) = self.code.as_ref().filter(fresh) {
            return code.clone();
        }
        // Without randomness there is none: an empty one lets nobody in.
        let Ok(code) = random_digits(CODE_DIGITS) else {
            return String::new();
        };
        self.code = Some((code.clone(), now));
        code
    }

    pub fn renew(&mut self) {
        self.code = None;
        if let Some(latest) = &mut self.latest {
            latest.code = None;
        }
    }

    /// The peer, if its earlier session still counts.
    pub fn returning(&self, peer: &Peer, now: Instant) -> Option<Visitor> {
        self.latest
            .clone()
            .filter(|v| v.peer == *peer && !v.until.is_some_and(|until| until <= now))
    }

    /// The one-time password this peer has to know.
    pub fn expected(&mut self, peer: &Peer, now: Instant) -> String {
        self.returning(peer, now)
            .and_then(|v| v.code)
            .unwrap_or_else(|| self.code(now))
    }

    /// The peer did not know the one-time password: maybe it has the new one.
    pub fn refused(&mut self, peer: &Peer) {
        if let Some(latest) = self.latest.as_mut().filter(|v| v.peer == *peer) {
            latest.code = None;
        }
    }

    /// A session starts. `before` is what `returning` said when the peer
    /// connected. Returns whether the user has approved it earlier.
    pub fn admit(&mut self, peer: Peer, temporary: bool, before: Option<Visitor>) -> bool {
        let mut visitor = before.unwrap_or(Visitor {
            peer,
            code: None,
            approved: false,
            until: None,
        });
        visitor.until = None;
        if temporary && visitor.code.is_none() {
            // Used up: the next one to ask needs another.
            visitor.code = self.code.take().map(|(code, _)| code);
        }
        let approved = visitor.approved;
        self.latest = Some(visitor);
        approved
    }

    pub fn approve(&mut self) {
        if let Some(latest) = &mut self.latest {
            latest.approved = true;
        }
    }

    /// The session is over. Only a broken connection may be taken up again.
    pub fn ended(&mut self, broken: bool, now: Instant) {
        match &mut self.latest {
            Some(latest) if broken => latest.until = Some(now + RETURN_WINDOW),
            latest => *latest = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANN: Peer = [1; 32];
    const BOB: Peer = [2; 32];

    #[test]
    fn a_code_works_once() {
        let (mut visitors, now) = (Visitors::default(), Instant::now());
        let code = visitors.code(now);
        assert!(is_temporary(&code), "{code}");
        assert_eq!(visitors.expected(&ANN, now), code);
        assert!(!visitors.admit(ANN, true, None));
        let next = visitors.code(now);
        assert_ne!(next, code);
        assert_eq!(visitors.expected(&BOB, now), next);
        visitors.ended(false, now);
        assert_eq!(visitors.expected(&ANN, now), next);
    }

    #[test]
    fn a_broken_connection_can_be_taken_up_again() {
        let (mut visitors, now) = (Visitors::default(), Instant::now());
        let code = visitors.code(now);
        visitors.admit(ANN, true, None);
        visitors.approve();
        visitors.ended(true, now);
        let later = now + RETURN_WINDOW / 2;
        assert_eq!(visitors.expected(&ANN, later), code);
        assert_ne!(visitors.expected(&BOB, later), code);
        assert_eq!(visitors.returning(&BOB, later), None);

        let before = visitors.returning(&ANN, later);
        // What the old session does last must not count.
        visitors.ended(false, later);
        assert!(visitors.admit(ANN, true, before));
        visitors.ended(true, later);

        let too_late = later + RETURN_WINDOW;
        assert_eq!(visitors.returning(&ANN, too_late), None);
        assert_ne!(visitors.expected(&ANN, too_late), code);
    }

    #[test]
    fn the_old_code_gives_way_to_the_new_one() {
        let (mut visitors, now) = (Visitors::default(), Instant::now());
        visitors.code(now);
        visitors.admit(ANN, true, None);
        visitors.ended(true, now);
        let next = visitors.code(now);
        assert_ne!(visitors.expected(&ANN, now), next);
        visitors.refused(&BOB);
        assert_ne!(visitors.expected(&ANN, now), next);
        visitors.refused(&ANN);
        assert_eq!(visitors.expected(&ANN, now), next);
    }

    #[test]
    fn codes_expire_and_can_be_renewed() {
        let (mut visitors, now) = (Visitors::default(), Instant::now());
        let code = visitors.code(now);
        assert_eq!(visitors.code(now + CODE_LIFETIME / 2), code);
        let next = visitors.code(now + CODE_LIFETIME);
        assert_ne!(next, code);
        visitors.renew();
        assert_ne!(visitors.code(now), next);
    }

    #[test]
    fn permanent_passwords_do_not_look_temporary() {
        for password in ["abcdefgh", "1234567", "123456789", "１２３４５６７８", ""] {
            assert!(!is_temporary(password), "{password}");
        }
    }
}
