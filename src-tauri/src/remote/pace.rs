//! How much may be under way at once. The usual rules take any lost packet
//! for a full line and slow down, or send a sudden picture no faster than the
//! little that went before it. Here only waiting on the way, or losing a lot,
//! counts as a full line.

use iroh::endpoint::{Controller, ControllerFactory, ControllerMetrics, RttEstimator};
use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

const START_PACKETS: u64 = 32;
const MIN_PACKETS: u64 = 8;
const MAX_WINDOW: u64 = 64 << 20;
/// Waiting on the way that is fine.
const MIN_QUEUE: Duration = Duration::from_millis(15);
/// So many packets may wait in a queue, however slow the line.
const QUEUED_PACKETS: u64 = 20;
/// The shortest way is looked for anew every one to two of these.
const FORGET: Duration = Duration::from_secs(6);
/// So many packets tell how many get lost.
const LOSS_PACKETS: u64 = 100;
const MUCH_LOSS: f64 = 0.1;

#[derive(Debug, Clone)]
pub struct Pace {
    mtu: u64,
    window: u64,
    /// Doubling until something speaks against it.
    starting: bool,
    /// Fastest round trips of this spell and the last.
    fastest: [Duration; 2],
    spell: Instant,
    round: Instant,
    round_fastest: Duration,
    /// The window was used up in this round.
    used_up: bool,
    /// Bytes confirmed in this round, and bytes a second at best, in this
    /// spell and the last.
    arrived: u64,
    rate: [f64; 2],
    /// Rounds in a row with too much waiting.
    slow_rounds: u32,
    acked: u64,
    lost: u64,
    /// Let the queue run dry in this spell, to see how short the way is.
    emptied: bool,
}

impl Pace {
    fn new(now: Instant, mtu: u16) -> Self {
        Self {
            mtu: mtu.into(),
            window: START_PACKETS * u64::from(mtu),
            starting: true,
            fastest: [Duration::MAX; 2],
            spell: now,
            round: now,
            round_fastest: Duration::MAX,
            used_up: false,
            arrived: 0,
            rate: [0.0; 2],
            slow_rounds: 0,
            acked: 0,
            lost: 0,
            emptied: false,
        }
    }

    fn resize(&mut self, window: u64) {
        self.window = window.clamp(MIN_PACKETS * self.mtu, MAX_WINDOW);
    }

    fn confirmed(&mut self, now: Instant, sent: Instant, bytes: u64) {
        self.acked += bytes;
        self.arrived += bytes;
        if sent >= self.round {
            self.round_fastest = self.round_fastest.min(now - sent);
        }
    }

    fn look(&mut self, now: Instant) {
        if self.round_fastest != Duration::MAX {
            self.end_round(now);
        }
        if self.acked + self.lost > LOSS_PACKETS * self.mtu {
            let share = self.lost as f64 / (self.acked + self.lost) as f64;
            (self.acked, self.lost) = (0, 0);
            if share > MUCH_LOSS {
                self.starting = false;
                self.resize(self.window / 4 * 3);
            }
        }
    }

    /// Looks at what the last round trip showed.
    fn end_round(&mut self, now: Instant) {
        let took = std::mem::replace(&mut self.round_fastest, Duration::MAX);
        let used_up = std::mem::take(&mut self.used_up);
        let lasted = now.saturating_duration_since(self.round).max(took);
        let rate = std::mem::take(&mut self.arrived) as f64 / lasted.as_secs_f64().max(1e-6);
        self.round = now;
        if now - self.spell > FORGET {
            self.fastest = [took, self.fastest[0]];
            self.rate = [0.0, self.rate[0]];
            self.spell = now;
            self.emptied = false;
        }
        self.fastest[0] = self.fastest[0].min(took);
        self.rate[0] = self.rate[0].max(rate);
        let base = self.fastest[0].min(self.fastest[1]);
        let fine = MIN_QUEUE.max(base / 4);

        // How much of what is under way stands in a queue. Others may fill the
        // line as well: who then makes room for them ends up with nothing, so
        // this side always keeps a little in there.
        let queue = took - base;
        let waiting = self.window as f64 * queue.as_secs_f64() / took.as_secs_f64().max(1e-6);
        if queue > fine && waiting > (QUEUED_PACKETS * self.mtu) as f64 {
            self.slow_rounds += 1;
        } else {
            self.slow_rounds = 0;
        }
        // Once may be chance, where the way takes now longer, now shorter.
        if self.slow_rounds > 1 {
            self.slow_rounds = 0;
            self.starting = false;
            let rate = if used_up {
                rate
            } else {
                self.rate[0].max(self.rate[1])
            };
            // A little less than the line holds, so that the queue empties.
            let mut holds = rate * base.as_secs_f64() * 0.85;
            if std::mem::replace(&mut self.emptied, true) {
                holds = holds
                    .max(self.window as f64 / waiting * (QUEUED_PACKETS / 2 * self.mtu) as f64);
            }
            self.resize(self.window.min(holds as u64));
            // What was sent before this still shows the old queue.
            self.round = now + took;
        } else if used_up && self.slow_rounds == 0 {
            let more = if self.starting {
                self.window
            } else {
                (self.window / 8).max(2 * self.mtu)
            };
            self.resize(self.window + more);
        }
    }
}

impl Controller for Pace {
    fn on_cwnd_limited(&mut self) {
        self.used_up = true;
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        _pn: u64,
        _app_limited: bool,
        _rtt: &RttEstimator,
    ) {
        self.confirmed(now, sent, bytes);
    }

    fn on_end_acks(&mut self, now: Instant, _in_flight: u64, _app_limited: bool, _pn: Option<u64>) {
        self.look(now);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        persistent: bool,
        ecn: bool,
        lost: u64,
        _pn: u64,
    ) {
        self.lost += lost;
        if persistent {
            // The line was gone, and may be another one now.
            *self = Self::new(now, self.mtu as u16);
        } else if ecn && sent >= self.round {
            self.starting = false;
            self.round = now;
            self.resize(self.window / 5 * 4);
        }
    }

    fn on_mtu_update(&mut self, mtu: u16) {
        self.mtu = mtu.into();
        self.resize(self.window);
    }

    fn window(&self) -> u64 {
        self.window
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut metrics = ControllerMetrics::default();
        metrics.congestion_window = self.window;
        metrics
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        START_PACKETS * self.mtu
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

pub struct PaceFactory;

impl ControllerFactory for PaceFactory {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        Box::new(Pace::new(now, mtu))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MTU: u64 = 1200;

    /// Sends as much as it may for `seconds` over a line that carries
    /// `rate` bytes a second and takes 40 ms there and back, with one packet
    /// in `lose` lost. Returns how long one waited at most in the last second,
    /// in ms, and the bytes a second that got through.
    fn run(pace: &mut Pace, at: &mut Instant, seconds: u64, rate: u64, lose: u64) -> (u64, u64) {
        let base = Duration::from_millis(40);
        let end = *at + Duration::from_secs(seconds);
        let mut free = *at;
        let mut under_way = std::collections::VecDeque::new();
        let (mut sent_bytes, mut count, mut through, mut waited) = (0, 0u64, 0, Duration::ZERO);
        while *at < end {
            while sent_bytes + MTU <= pace.window() {
                free = free.max(*at) + Duration::from_secs_f64(MTU as f64 / rate as f64);
                count += 1;
                under_way.push_back((*at, free + base, lose > 0 && count % lose == 0));
                sent_bytes += MTU;
            }
            pace.on_cwnd_limited();
            let (sent, back, lost) = under_way.pop_front().unwrap();
            *at = back;
            sent_bytes -= MTU;
            if lost {
                pace.on_congestion_event(*at, sent, false, false, MTU, 0);
                continue;
            }
            through += MTU;
            if end - Duration::from_secs(1) < *at {
                waited = waited.max((*at - sent).saturating_sub(base));
            }
            pace.confirmed(*at, sent, MTU);
            pace.look(*at);
        }
        (waited.as_millis() as u64, through / seconds)
    }

    #[test]
    fn a_line_is_filled_but_hardly_waited_for() {
        for rate in [125_000, 1_000_000, 12_500_000] {
            let mut at = Instant::now();
            let mut pace = Pace::new(at, MTU as u16);
            let (waited, through) = run(&mut pace, &mut at, 20, rate, 0);
            // What may always wait takes longer on a slow line.
            let most = 120 + QUEUED_PACKETS * MTU * 1000 / rate;
            assert!(waited < most, "{rate}: waited {waited} ms");
            assert!(through > rate / 10 * 8, "{rate}: only {through}");
        }
    }

    #[test]
    fn a_few_lost_packets_do_not_matter_but_many_do() {
        let mut at = Instant::now();
        let mut pace = Pace::new(at, MTU as u16);
        let (_, through) = run(&mut pace, &mut at, 10, 1_000_000, 33);
        assert!(through > 700_000, "only {through}");
        for _ in 0..30 {
            pace.on_congestion_event(at, at, false, false, 60 * MTU, 0);
            pace.confirmed(at, at - Duration::from_millis(40), 60 * MTU);
            pace.look(at);
        }
        assert_eq!(pace.window(), MIN_PACKETS * MTU);
    }

    #[test]
    fn a_slower_line_is_noticed() {
        let mut at = Instant::now();
        let mut pace = Pace::new(at, MTU as u16);
        run(&mut pace, &mut at, 10, 5_000_000, 0);
        let (waited, through) = run(&mut pace, &mut at, 20, 500_000, 0);
        assert!(waited < 120 && through > 300_000, "{waited} ms, {through}");
    }
}
