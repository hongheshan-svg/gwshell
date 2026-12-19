//! Switching this computer off later. The plan belongs to the computer, not to
//! the session that made it, so it outlasts that one.

use super::protocol::PowerAction;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

pub const MAX_MINUTES: u32 = 24 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub action: PowerAction,
    pub at: Instant,
}

impl Plan {
    pub fn left(&self) -> Duration {
        self.at.saturating_duration_since(Instant::now())
    }
}

#[derive(Clone)]
pub struct Timer(Arc<watch::Sender<Option<Plan>>>);

impl Default for Timer {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(None)))
    }
}

impl Timer {
    pub fn plan(&self) -> Option<Plan> {
        *self.0.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<Plan>> {
        self.0.subscribe()
    }

    pub fn cancel(&self) {
        self.0.send_replace(None);
    }

    /// Replaces an earlier plan. `act` runs on a thread that may block.
    pub fn set(&self, action: PowerAction, minutes: u32, act: impl FnOnce() + Send + 'static) {
        let minutes = minutes.clamp(1, MAX_MINUTES);
        let plan = Plan {
            action,
            at: Instant::now() + Duration::from_secs(u64::from(minutes) * 60),
        };
        self.0.send_replace(Some(plan));
        let timer = self.clone();
        tokio::spawn(async move {
            let mut changes = timer.subscribe();
            tokio::select! {
                () = tokio::time::sleep_until(plan.at) => {}
                _ = changes.wait_for(|now| *now != Some(plan)) => return,
            }
            // Cancelled or done, never both.
            let due = timer.0.send_if_modified(|now| {
                let due = *now == Some(plan);
                if due {
                    *now = None;
                }
                due
            });
            if due {
                let _ = tokio::task::spawn_blocking(act).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    const MINUTE: Duration = Duration::from_secs(60);

    fn counter() -> (Arc<AtomicU32>, impl Fn(u32) -> Box<dyn FnOnce() + Send>) {
        let sum = Arc::new(AtomicU32::new(0));
        let shared = sum.clone();
        let add = move |n| -> Box<dyn FnOnce() + Send> {
            let sum = shared.clone();
            Box::new(move || {
                sum.fetch_add(n, Ordering::SeqCst);
            })
        };
        (sum, add)
    }

    #[tokio::test(start_paused = true)]
    async fn a_plan_is_carried_out_once_and_in_time() {
        let (timer, (sum, add)) = (Timer::default(), counter());
        timer.set(PowerAction::Shutdown, 5, add(1));
        tokio::time::sleep(MINUTE * 4).await;
        assert_eq!(sum.load(Ordering::SeqCst), 0);
        assert!(timer.plan().is_some_and(|p| p.left() <= MINUTE));
        tokio::time::sleep(MINUTE * 2).await;
        assert_eq!(sum.load(Ordering::SeqCst), 1);
        assert_eq!(timer.plan(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_or_replaced_plan_does_nothing() {
        let (timer, (sum, add)) = (Timer::default(), counter());
        timer.set(PowerAction::Shutdown, 5, add(1));
        tokio::time::sleep(MINUTE).await;
        timer.set(PowerAction::Restart, 10, add(10));
        tokio::time::sleep(MINUTE * 8).await;
        assert_eq!(sum.load(Ordering::SeqCst), 0);
        tokio::time::sleep(MINUTE * 3).await;
        assert_eq!(sum.load(Ordering::SeqCst), 10);
        timer.set(PowerAction::Shutdown, 5, add(100));
        timer.cancel();
        tokio::time::sleep(MINUTE * 10).await;
        assert_eq!(sum.load(Ordering::SeqCst), 10);
    }

    #[tokio::test(start_paused = true)]
    async fn it_is_never_at_once_nor_too_far_away() {
        let timer = Timer::default();
        timer.set(PowerAction::Shutdown, 0, || {});
        assert!(timer.plan().unwrap().left() >= MINUTE);
        timer.set(PowerAction::Shutdown, u32::MAX, || {});
        assert!(timer.plan().unwrap().left() <= MINUTE * MAX_MINUTES);
    }
}
