//! "My devices": the computers of one user that trust each other.
//!
//! This file holds only data and rules, nothing that touches the network, so
//! that the rules can be tested on their own. A member is tied to the endpoint
//! id of its computer (iroh proves it), never to a name. Removing a member
//! leaves a tombstone for its `member` id that wins over every record and is
//! kept; pairing again makes a new `member` id.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub const MAX_MEMBERS: usize = 64;
pub const MAX_REMOVED: usize = 512;
const MAX_NAME: usize = 64;

/// Digits of the device code and of the one-time secret in a pairing code.
const CODE_DIGITS: usize = 12;
const SECRET_DIGITS: usize = 8;
pub const PAIRING_LIFETIME: Duration = Duration::from_secs(5 * 60);
const PAIRING_TRIES: u8 = 3;

/// The other side picks its name, so it may contain anything.
pub fn clean_name(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    let name = name.trim();
    if name.is_empty() { "?" } else { name }.to_string()
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_code(text: &str) -> bool {
    text.len() == CODE_DIGITS && text.bytes().all(|b| b.is_ascii_digit())
}

/// A random 128-bit id, as hex.
pub fn new_member_id() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Empty text stands for "none" in the optional fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub member: String,
    /// Where this computer is reached, and who it is when it hosts.
    pub endpoint: String,
    /// Who it is when it controls through relays only.
    #[serde(default)]
    pub relay: String,
    pub name: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub added_at: u64,
    /// The `member` that took this one in.
    #[serde(default)]
    pub added_by: String,
    /// Raised by the computer itself whenever it changes name or code.
    #[serde(default)]
    pub rev: u64,
}

impl Member {
    fn cleaned(mut self) -> Option<Self> {
        self.name = clean_name(&self.name);
        let fine = is_hex(&self.member, 32)
            && is_hex(&self.endpoint, 64)
            && (self.relay.is_empty() || (is_hex(&self.relay, 64) && self.relay != self.endpoint))
            && (self.code.is_empty() || is_code(&self.code))
            && (self.added_by.is_empty() || is_hex(&self.added_by, 32));
        fine.then_some(self)
    }

    /// The ids this computer connects from.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        [self.endpoint.as_str(), self.relay.as_str()]
            .into_iter()
            .filter(|id| !id.is_empty())
    }

    /// Which of two records of one member and one endpoint wins.
    fn newer(&self) -> (u64, &str, &str, &str, u64, &str) {
        (
            self.rev,
            &self.name,
            &self.relay,
            &self.code,
            self.added_at,
            &self.added_by,
        )
    }
}

/// What is left of a removed member: enough to tell it, and to tell the
/// computer itself that it was removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removed {
    pub member: String,
    #[serde(default)]
    pub at: u64,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub relay: String,
}

impl Removed {
    fn cleaned(self) -> Option<Self> {
        let fine = is_hex(&self.member, 32)
            && (self.endpoint.is_empty() || is_hex(&self.endpoint, 64))
            && (self.relay.is_empty() || is_hex(&self.relay, 64));
        fine.then_some(self)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        [self.endpoint.as_str(), self.relay.as_str()]
            .into_iter()
            .filter(|id| !id.is_empty())
    }
}

/// What goes over the wire and into the database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wire {
    pub members: Vec<Member>,
    pub removed: Vec<Removed>,
}

/// The members and the tombstones, always cleaned and within bounds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Group {
    members: BTreeMap<String, Member>,
    removed: BTreeMap<String, Removed>,
}

impl Group {
    /// Whatever comes from outside is cleaned first: bad records are dropped.
    pub fn from_wire(wire: Wire) -> Self {
        let mut group = Self::default();
        // Bounded before the work: a stranger's list may be anything.
        for removed in wire.removed.into_iter().take(MAX_REMOVED * 2) {
            if let Some(removed) = removed.cleaned() {
                group.put_removed(removed);
            }
        }
        for member in wire.members.into_iter().take(MAX_MEMBERS * 2) {
            if let Some(member) = member.cleaned() {
                group.put_member(member);
            }
        }
        group.normalise();
        group
    }

    pub fn to_wire(&self) -> Wire {
        Wire {
            members: self.members.values().cloned().collect(),
            removed: self.removed.values().cloned().collect(),
        }
    }

    /// Only the tombstones: what a removed computer is told, and nothing more.
    pub fn removals_only(&self) -> Wire {
        Wire {
            members: Vec::new(),
            removed: self.removed.values().cloned().collect(),
        }
    }

    pub fn members(&self) -> impl Iterator<Item = &Member> {
        self.members.values()
    }

    pub fn member(&self, id: &str) -> Option<&Member> {
        self.members.get(id)
    }

    pub fn removed(&self) -> impl Iterator<Item = &Removed> {
        self.removed.values()
    }

    pub fn is_removed(&self, member: &str) -> bool {
        self.removed.contains_key(member)
    }

    pub fn len(&self) -> usize {
        self.members.len()
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// The member that connects from this endpoint id.
    pub fn by_id(&self, id: &str) -> Option<&Member> {
        self.members.values().find(|m| m.ids().any(|own| own == id))
    }

    /// The tombstone of a computer that connects from this endpoint id.
    pub fn removed_by_id(&self, id: &str) -> Option<&Removed> {
        self.removed.values().find(|r| r.ids().any(|own| own == id))
    }

    fn put_removed(&mut self, removed: Removed) {
        let key = |r: &Removed| (r.at, r.endpoint.clone(), r.relay.clone());
        match self.removed.get(&removed.member) {
            Some(old) if key(old) <= key(&removed) => {}
            _ => {
                self.removed.insert(removed.member.clone(), removed);
            }
        }
    }

    fn put_member(&mut self, member: Member) {
        match self.members.get(&member.member) {
            // The id of an existing member never changes.
            Some(old) if old.endpoint != member.endpoint => {}
            Some(old) if old.newer() >= member.newer() => {}
            _ => {
                self.members.insert(member.member.clone(), member);
            }
        }
    }

    /// Tombstones win, nobody is two members, and the bounds hold.
    fn normalise(&mut self) {
        if self.removed.len() > MAX_REMOVED {
            let mut all: Vec<_> = std::mem::take(&mut self.removed).into_values().collect();
            all.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.member.cmp(&b.member)));
            all.truncate(MAX_REMOVED);
            self.removed = all.into_iter().map(|r| (r.member.clone(), r)).collect();
        }
        self.members.retain(|id, _| !self.removed.contains_key(id));
        // Two records of one computer: the smaller `member` stays.
        let mut taken = BTreeSet::new();
        self.members.retain(|_, m| {
            if m.ids().any(|id| taken.contains(id)) {
                return false;
            }
            taken.extend(m.ids().map(str::to_string));
            true
        });
        if self.members.len() > MAX_MEMBERS {
            let mut all: Vec<_> = std::mem::take(&mut self.members).into_values().collect();
            all.sort_by(|a, b| (a.added_at, &a.member).cmp(&(b.added_at, &b.member)));
            all.truncate(MAX_MEMBERS);
            self.members = all.into_iter().map(|m| (m.member.clone(), m)).collect();
        }
    }

    /// Union of both, minus the removed. What this group already has is not
    /// changed by the other one: a record cannot move a member to another
    /// endpoint id. Otherwise the order does not matter.
    pub fn merge(&self, other: &Group) -> Group {
        let mut group = self.clone();
        for removed in other.removed.values() {
            group.put_removed(removed.clone());
        }
        for member in other.members.values() {
            group.put_member(member.clone());
        }
        group.normalise();
        group
    }

    /// Take one member out for good.
    pub fn remove(&mut self, member: &str, at: u64) -> Option<Member> {
        let gone = self.members.remove(member)?;
        self.put_removed(Removed {
            member: gone.member.clone(),
            at,
            endpoint: gone.endpoint.clone(),
            relay: gone.relay.clone(),
        });
        self.normalise();
        Some(gone)
    }

    /// Add or replace a record directly, such as one's own.
    pub fn insert(&mut self, member: Member) -> bool {
        let Some(member) = member.cleaned() else {
            return false;
        };
        if self.removed.contains_key(&member.member) {
            return false;
        }
        self.put_member(member);
        self.normalise();
        true
    }
}

/// How the user sees a pairing code: five groups of four digits. The first
/// twelve are the device code, the last eight the secret that is good once.
pub fn format_pairing(code: &str, secret: &str) -> String {
    let digits = format!("{code}{secret}");
    digits
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Accept the code however it was typed or pasted: (device code, secret).
pub fn parse_pairing(input: &str) -> Result<(String, String), String> {
    let digits: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '·' | '.'))
        .collect();
    if digits.len() != CODE_DIGITS + SECRET_DIGITS || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("pairing_code_invalid".into());
    }
    let (code, secret) = digits.split_at(CODE_DIGITS);
    Ok((code.to_string(), secret.to_string()))
}

pub fn new_secret() -> Result<String, String> {
    super::rendezvous::random_digits(SECRET_DIGITS as u32)
}

/// A pairing code that is being shown: good for a while and for one success.
#[derive(Debug, Clone)]
pub struct Pairing {
    pub code: String,
    secret: String,
    until: Instant,
    tries_left: u8,
    busy: bool,
    done: bool,
}

/// How an attempt that was let in ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing more to do: it is used up.
    Used,
    /// Wrong secret, or the other side gave up. The try stays counted.
    Failed,
}

impl Pairing {
    pub fn new(code: String, secret: String, now: Instant) -> Self {
        Self {
            code,
            secret,
            until: now + PAIRING_LIFETIME,
            tries_left: PAIRING_TRIES,
            busy: false,
            done: false,
        }
    }

    pub fn shown(&self) -> String {
        format_pairing(&self.code, &self.secret)
    }

    pub fn left(&self, now: Instant) -> Duration {
        self.until.saturating_duration_since(now)
    }

    /// Whether anybody can still get in with it.
    pub fn active(&self, now: Instant) -> bool {
        !self.done && self.tries_left > 0 && now < self.until
    }

    /// Reserve a try, one at a time. Counting up front stops parallel
    /// connections from all guessing before any one of them has failed.
    pub fn begin(&mut self, now: Instant) -> Result<String, &'static str> {
        if !self.active(now) {
            return Err("pairing_void");
        }
        if self.busy {
            return Err("pairing_busy");
        }
        self.tries_left -= 1;
        self.busy = true;
        Ok(self.secret.clone())
    }

    #[cfg(test)]
    pub fn expire(&mut self) {
        self.until = Instant::now();
    }

    pub fn end(&mut self, outcome: Outcome) {
        self.busy = false;
        if outcome == Outcome::Used {
            self.done = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(seed: u8, len: usize) -> String {
        (0..len / 2)
            .map(|i| format!("{:02x}", seed.wrapping_add(i as u8)))
            .collect()
    }

    fn member(n: u8) -> Member {
        Member {
            member: hex(n, 32),
            endpoint: hex(n.wrapping_add(100), 64),
            relay: hex(n.wrapping_add(200), 64),
            name: format!("device {n}"),
            code: String::new(),
            added_at: u64::from(n),
            added_by: String::new(),
            rev: 0,
        }
    }

    fn group(members: &[u8], removed: &[u8]) -> Group {
        Group::from_wire(Wire {
            members: members.iter().map(|n| member(*n)).collect(),
            removed: removed
                .iter()
                .map(|n| Removed {
                    member: hex(*n, 32),
                    at: 5,
                    endpoint: hex(n.wrapping_add(100), 64),
                    relay: String::new(),
                })
                .collect(),
        })
    }

    /// Deterministic noise, so that a failure can be repeated.
    struct Noise(u64);
    impl Noise {
        fn next(&mut self, below: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % below
        }
    }

    fn random_group(noise: &mut Noise) -> Group {
        let pick = |noise: &mut Noise| -> Vec<u8> {
            (0..noise.next(6)).map(|_| noise.next(12) as u8).collect()
        };
        let (members, removed) = (pick(noise), pick(noise));
        let mut records = group(&members, &[]);
        for n in &members {
            if noise.next(3) != 0 {
                continue;
            }
            // A newer version of the same record.
            let mut changed = member(*n);
            changed.rev = noise.next(4);
            changed.name = format!("renamed {}", noise.next(3));
            records = records.merge(&Group::from_wire(Wire {
                members: vec![changed],
                removed: vec![],
            }));
        }
        records.merge(&group(&[], &removed))
    }

    #[test]
    fn merging_is_commutative_associative_and_idempotent() {
        let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
        for _ in 0..300 {
            let (a, b, c) = (
                random_group(&mut noise),
                random_group(&mut noise),
                random_group(&mut noise),
            );
            assert_eq!(a.merge(&b), b.merge(&a));
            assert_eq!(a.merge(&b).merge(&c), a.merge(&b.merge(&c)));
            assert_eq!(a.merge(&a), a);
            assert_eq!(a.merge(&b).merge(&b), a.merge(&b));
        }
    }

    #[test]
    fn any_order_of_many_lists_gives_one_result() {
        let mut noise = Noise(42);
        for _ in 0..100 {
            let lists: Vec<_> = (0..6).map(|_| random_group(&mut noise)).collect();
            let all = |order: &[usize]| {
                order
                    .iter()
                    .fold(Group::default(), |sum, i| sum.merge(&lists[*i]))
            };
            let first = all(&[0, 1, 2, 3, 4, 5]);
            for _ in 0..8 {
                let mut order: Vec<usize> = (0..6).collect();
                for i in (1..order.len()).rev() {
                    order.swap(i, noise.next(i as u64 + 1) as usize);
                }
                assert_eq!(all(&order), first, "{order:?}");
            }
        }
    }

    #[test]
    fn a_tombstone_beats_every_record_and_stays() {
        let with = group(&[1, 2, 3], &[]);
        let removed = group(&[], &[2]);
        let merged = with.merge(&removed);
        assert!(merged.member(&hex(2, 32)).is_none());
        assert!(merged.is_removed(&hex(2, 32)));
        // A device that was away and still has the member brings it back to nothing.
        assert!(merged.merge(&with).member(&hex(2, 32)).is_none());
        let mut insert = merged.clone();
        assert!(!insert.insert(member(2)));
    }

    #[test]
    fn pairing_again_makes_a_member_that_is_not_removed() {
        let mut group = group(&[1, 2], &[]);
        let old = group.remove(&hex(2, 32), 9).unwrap();
        let mut again = member(2);
        again.member = hex(77, 32);
        assert!(group.insert(again));
        assert_eq!(group.by_id(&old.endpoint).unwrap().member, hex(77, 32));
        assert!(group.removed_by_id(&old.endpoint).is_some());
    }

    #[test]
    fn a_record_cannot_move_a_member_to_another_endpoint() {
        let local = group(&[1], &[]);
        let mut hostile = member(1);
        hostile.endpoint = hex(9, 64);
        hostile.rev = 99;
        let merged = local.merge(&Group::from_wire(Wire {
            members: vec![hostile],
            removed: vec![],
        }));
        assert_eq!(merged, local);
    }

    #[test]
    fn one_endpoint_is_one_member_whatever_the_order() {
        let (low, mut high) = (member(1), member(2));
        high.endpoint = low.endpoint.clone();
        let wire = |m: &Member| {
            Group::from_wire(Wire {
                members: vec![m.clone()],
                removed: vec![],
            })
        };
        let (a, b) = (
            wire(&low).merge(&wire(&high)),
            wire(&high).merge(&wire(&low)),
        );
        assert_eq!(a, b);
        assert_eq!(a.len(), 1);
        assert!(a.member(&low.member).is_some());
        // The relay id counts as well.
        let mut by_relay = member(3);
        by_relay.relay = low.endpoint.clone();
        assert_eq!(wire(&low).merge(&wire(&by_relay)).len(), 1);
    }

    #[test]
    fn newer_records_replace_older_ones_of_the_same_member() {
        let old = group(&[1], &[]);
        let mut renamed = member(1);
        renamed.rev = 1;
        renamed.name = "new name".into();
        let merged = old.merge(&Group::from_wire(Wire {
            members: vec![renamed],
            removed: vec![],
        }));
        assert_eq!(merged.member(&hex(1, 32)).unwrap().name, "new name");
        assert_eq!(merged.merge(&old), merged);
    }

    #[test]
    fn lists_stay_within_bounds_and_names_are_cleaned() {
        let big = Group::from_wire(Wire {
            members: (0..200u32)
                .map(|n| Member {
                    member: format!("{n:032x}"),
                    endpoint: format!("{n:064x}"),
                    relay: String::new(),
                    ..member(1)
                })
                .collect(),
            removed: vec![],
        });
        assert_eq!(big.len(), MAX_MEMBERS);
        let removed = Group::from_wire(Wire {
            members: vec![],
            removed: (0..2000u32)
                .map(|n| Removed {
                    member: format!("{n:032x}"),
                    at: u64::from(n),
                    endpoint: String::new(),
                    relay: String::new(),
                })
                .collect(),
        });
        assert_eq!(removed.removed().count(), MAX_REMOVED);
        let mut rude = member(1);
        rude.name = format!("  \u{7}{}\n", "x".repeat(500));
        let one = Group::from_wire(Wire {
            members: vec![rude],
            removed: vec![],
        });
        let name = &one.member(&hex(1, 32)).unwrap().name;
        assert!(name.chars().count() <= MAX_NAME);
        assert!(name.starts_with('x'));
        assert!(!name.chars().any(char::is_control));
        let mut bad = member(2);
        bad.endpoint = "nonsense".into();
        let mut bad_id = member(3);
        bad_id.member = "short".into();
        let none = Group::from_wire(Wire {
            members: vec![bad, bad_id],
            removed: vec![],
        });
        assert!(none.is_empty());
    }

    #[test]
    fn a_removed_computer_is_told_only_what_was_removed() {
        let mut group = group(&[1, 2], &[]);
        group.remove(&hex(2, 32), 3).unwrap();
        let notice = group.removals_only();
        assert!(notice.members.is_empty());
        assert_eq!(notice.removed.len(), 1);
    }

    #[test]
    fn pairing_codes_are_grouped_and_parsed_back() {
        let shown = format_pairing("123456789012", "98765432");
        assert_eq!(shown, "1234 5678 9012 9876 5432");
        assert_eq!(
            parse_pairing(&shown).unwrap(),
            ("123456789012".to_string(), "98765432".to_string())
        );
        assert!(parse_pairing("1234 5678 9012 9876 543").is_err());
        assert!(parse_pairing("1234 5678 9012 9876 543x").is_err());
        assert!(parse_pairing("12345678901298765432-1").is_err());
        assert!(parse_pairing("1234-5678-9012-9876-5432").is_ok());
    }

    #[test]
    fn a_pairing_code_is_used_once_for_a_while_and_a_few_tries() {
        let now = Instant::now();
        let fresh = || Pairing::new("1".repeat(12), "2".repeat(8), now);
        let mut pairing = fresh();
        assert_eq!(pairing.begin(now).unwrap(), "2".repeat(8));
        // One at a time.
        assert_eq!(pairing.begin(now), Err("pairing_busy"));
        pairing.end(Outcome::Used);
        assert_eq!(pairing.begin(now), Err("pairing_void"));

        let mut pairing = fresh();
        for _ in 0..PAIRING_TRIES {
            assert!(pairing.begin(now).is_ok());
            pairing.end(Outcome::Failed);
        }
        assert!(!pairing.active(now));
        assert_eq!(pairing.begin(now), Err("pairing_void"));

        let mut pairing = fresh();
        assert!(pairing.active(now + PAIRING_LIFETIME - Duration::from_secs(1)));
        assert_eq!(pairing.begin(now + PAIRING_LIFETIME), Err("pairing_void"));
    }

    #[test]
    fn ids_are_lowercase_hex_of_the_right_length() {
        let id = iroh::SecretKey::from_bytes(&[7; 32]).public().to_string();
        assert!(is_hex(&id, 64), "{id}");
        assert!(is_hex(&new_member_id().unwrap(), 32));
    }
}
