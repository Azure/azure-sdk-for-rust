// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Monotonic and UTC time with test-controlled clocks.

use std::time::{Duration, Instant};
#[cfg(any(test, feature = "__internal_mocking"))]
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use time::OffsetDateTime;

/// A real clock by default, or a shared, manually advanced clock in tests.
#[derive(Clone, Debug, Default)]
pub(crate) struct Clock(ClockKind);

#[derive(Clone, Debug, Default)]
enum ClockKind {
    #[default]
    Real,
    #[cfg(any(test, feature = "__internal_mocking"))]
    Fake(Arc<FakeClock>),
}

#[cfg(not(any(test, feature = "__internal_mocking")))]
const _: () = assert!(std::mem::size_of::<Clock>() == 0);

#[cfg(any(test, feature = "__internal_mocking"))]
#[derive(Debug)]
struct FakeClock {
    state: Mutex<FakeClockState>,
}

#[cfg(any(test, feature = "__internal_mocking"))]
#[derive(Debug)]
struct FakeClockState {
    now: Instant,
    utc: OffsetDateTime,
    next_id: u64,
    sleepers: Vec<FakeSleeper>,
}

#[cfg(any(test, feature = "__internal_mocking"))]
#[derive(Debug)]
struct FakeSleeper {
    id: u64,
    deadline: Instant,
    waker: Option<Waker>,
}

#[cfg(any(test, feature = "__internal_mocking"))]
struct FakeSleep {
    clock: Arc<FakeClock>,
    duration: Duration,
    registration: Option<(u64, Instant)>,
}

#[cfg(any(test, feature = "__internal_mocking"))]
impl Future for FakeSleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let mut state = this.clock.state.lock().expect("fake clock mutex");
        if let Some((id, deadline)) = this.registration {
            if state.now >= deadline {
                state.sleepers.retain(|sleeper| sleeper.id != id);
                this.registration = None;
                return Poll::Ready(());
            }
            if let Some(sleeper) = state.sleepers.iter_mut().find(|sleeper| sleeper.id == id) {
                sleeper.waker = Some(cx.waker().clone());
            }
            return Poll::Pending;
        }
        if this.duration.is_zero() {
            return Poll::Ready(());
        }
        let Some(deadline) = state.now.checked_add(this.duration) else {
            return Poll::Ready(());
        };
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.sleepers.push(FakeSleeper {
            id,
            deadline,
            waker: Some(cx.waker().clone()),
        });
        this.registration = Some((id, deadline));
        Poll::Pending
    }
}

#[cfg(any(test, feature = "__internal_mocking"))]
impl Drop for FakeSleep {
    fn drop(&mut self) {
        if let Some((id, _)) = self.registration.take() {
            if let Ok(mut state) = self.clock.state.lock() {
                state.sleepers.retain(|sleeper| sleeper.id != id);
            }
        }
    }
}

impl Clock {
    /// Returns the current monotonic time from this clock.
    pub fn now(&self) -> Instant {
        match &self.0 {
            ClockKind::Real => Instant::now(),
            #[cfg(any(test, feature = "__internal_mocking"))]
            ClockKind::Fake(inner) => inner.state.lock().expect("fake clock mutex").now,
        }
    }

    /// Returns the current UTC wall-clock time from this clock.
    #[cfg_attr(not(feature = "unstable_change_feed_processor"), allow(dead_code))]
    pub fn utc_now(&self) -> OffsetDateTime {
        match &self.0 {
            ClockKind::Real => OffsetDateTime::now_utc(),
            #[cfg(any(test, feature = "__internal_mocking"))]
            ClockKind::Fake(inner) => inner.state.lock().expect("fake clock mutex").utc,
        }
    }

    /// Sleeps from the first poll until this clock advances by `duration`.
    ///
    /// Durations outside the runtime timer's supported range use a zero-duration sleep.
    pub async fn sleep(&self, duration: Duration) {
        let duration = azure_core::time::Duration::try_from(duration)
            .unwrap_or(azure_core::time::Duration::ZERO);
        match &self.0 {
            ClockKind::Real => azure_core::sleep(duration).await,
            #[cfg(any(test, feature = "__internal_mocking"))]
            ClockKind::Fake(inner) => {
                let duration = Duration::try_from(duration).expect("sleep duration is nonnegative");
                FakeSleep {
                    clock: Arc::clone(inner),
                    duration,
                    registration: None,
                }
                .await;
            }
        }
    }

    /// Creates an independent fake clock that moves only when advanced; clones share its time.
    #[cfg(any(test, feature = "__internal_mocking"))]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new_test() -> Self {
        Self::new_test_at(OffsetDateTime::now_utc())
    }

    /// Creates an independent fake clock initialized at `utc`.
    #[cfg(any(test, feature = "__internal_mocking"))]
    #[cfg_attr(
        not(all(
            feature = "unstable_change_feed_processor",
            feature = "__internal_mocking"
        )),
        allow(dead_code)
    )]
    pub fn new_test_at(utc: OffsetDateTime) -> Self {
        Self(ClockKind::Fake(Arc::new(FakeClock {
            state: Mutex::new(FakeClockState {
                now: Instant::now(),
                utc,
                next_id: 0,
                sleepers: Vec::new(),
            }),
        })))
    }

    /// Moves both monotonic and UTC time forward and wakes elapsed monotonic sleeps.
    ///
    /// Panics for a real clock or if the resulting instant cannot be represented.
    #[cfg(any(test, feature = "__internal_mocking"))]
    #[cfg_attr(
        not(any(test, feature = "unstable_change_feed_processor")),
        allow(dead_code)
    )]
    pub fn advance(&self, duration: Duration) {
        if let Ok(utc_delta) = time::Duration::try_from(duration) {
            self.adjust_utc(utc_delta);
        }
        self.advance_monotonic(duration);
    }

    /// Moves monotonic time forward only and wakes elapsed monotonic sleeps.
    ///
    /// Panics for a real clock or if the resulting instant cannot be represented.
    #[cfg(any(test, feature = "__internal_mocking"))]
    #[cfg_attr(
        not(any(test, feature = "unstable_change_feed_processor")),
        allow(dead_code)
    )]
    pub fn advance_monotonic(&self, duration: Duration) {
        let wakers: Vec<Waker> = {
            let mut state = self.fake().state.lock().expect("fake clock mutex");
            state.now += duration;
            state
                .sleepers
                .iter_mut()
                .filter_map(|sleeper| sleeper.waker.take())
                .collect()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    /// Adjusts UTC time only without advancing monotonic time or waking timers.
    ///
    /// Panics for a real clock.
    #[cfg(any(test, feature = "__internal_mocking"))]
    #[cfg_attr(
        not(any(test, feature = "unstable_change_feed_processor")),
        allow(dead_code)
    )]
    pub fn adjust_utc(&self, duration: time::Duration) {
        let mut state = self.fake().state.lock().expect("fake clock mutex");
        state.utc += duration;
    }

    /// Returns the number of registered fake-clock sleeps. Panics for a real clock.
    #[cfg(any(test, feature = "__internal_mocking"))]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn pending_sleep_count(&self) -> usize {
        self.fake()
            .state
            .lock()
            .expect("fake clock mutex")
            .sleepers
            .len()
    }

    /// Counts registered, live timers due after the specified monotonic interval.
    #[cfg(any(test, feature = "__internal_mocking"))]
    #[cfg_attr(
        not(all(
            feature = "unstable_change_feed_processor",
            feature = "__internal_mocking"
        )),
        allow(dead_code)
    )]
    pub fn timers_due_in(&self, duration: Duration) -> usize {
        let state = self.fake().state.lock().expect("fake clock mutex");
        state
            .sleepers
            .iter()
            .filter(|sleeper| sleeper.deadline == state.now + duration)
            .count()
    }

    /// Returns whether any registered, live timer is due within `max_delay`.
    #[cfg(any(test, feature = "__internal_mocking"))]
    #[cfg_attr(
        not(all(
            feature = "unstable_change_feed_processor",
            feature = "__internal_mocking"
        )),
        allow(dead_code)
    )]
    pub fn has_timer_within(&self, max_delay: Duration) -> bool {
        let state = self.fake().state.lock().expect("fake clock mutex");
        state
            .sleepers
            .iter()
            .any(|sleeper| sleeper.deadline.saturating_duration_since(state.now) <= max_delay)
    }

    /// Borrows the fake clock state, rejecting test controls on a real clock.
    #[cfg(any(test, feature = "__internal_mocking"))]
    fn fake(&self) -> &FakeClock {
        match &self.0 {
            ClockKind::Real => panic!("test controls require a fake clock"),
            ClockKind::Fake(inner) => inner,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Clock, Duration};
    use futures::task::{self, ArcWake};
    use std::{
        future::Future,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        task::Context,
    };

    #[derive(Default)]
    struct WakeSignal(AtomicBool);

    impl ArcWake for WakeSignal {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn clones_share_time_but_new_clocks_are_independent() {
        let clock = Clock::new_test();
        let clone = clock.clone();
        let independent = Clock::new_test();
        let start = clock.now();
        let other_start = independent.now();

        clone.advance(Duration::from_secs(5));

        assert_eq!(clock.now(), start + Duration::from_secs(5));
        assert_eq!(clone.now(), clock.now());
        assert_eq!(independent.now(), other_start);
    }

    #[test]
    fn advancing_wakes_sleepers_and_releases_only_elapsed_deadlines() {
        let clock = Clock::new_test();
        let clone = clock.clone();
        let signal = Arc::new(WakeSignal::default());
        let waker = task::waker(signal.clone());
        let mut context = Context::from_waker(&waker);
        let mut first = Box::pin(clock.sleep(Duration::from_secs(1)));
        let mut second = Box::pin(clone.sleep(Duration::from_secs(2)));
        assert!(first.as_mut().poll(&mut context).is_pending());
        assert!(second.as_mut().poll(&mut context).is_pending());
        assert_eq!(clock.pending_sleep_count(), 2);

        clock.advance(Duration::from_millis(999));
        assert!(signal.0.swap(false, Ordering::SeqCst));
        assert!(first.as_mut().poll(&mut context).is_pending());
        assert!(second.as_mut().poll(&mut context).is_pending());

        clone.advance(Duration::from_millis(1));
        assert!(signal.0.swap(false, Ordering::SeqCst));
        assert!(first.as_mut().poll(&mut context).is_ready());
        assert!(second.as_mut().poll(&mut context).is_pending());
        assert_eq!(clock.pending_sleep_count(), 1);

        clock.advance(Duration::from_secs(1));
        assert!(signal.0.load(Ordering::SeqCst));
        assert!(second.as_mut().poll(&mut context).is_ready());
        assert_eq!(clock.pending_sleep_count(), 0);
    }

    #[tokio::test]
    async fn sleeps_start_when_polled_and_cancellation_removes_registration() {
        let clock = Clock::new_test();
        {
            let mut sleep = Box::pin(clock.sleep(Duration::from_secs(1)));
            clock.advance(Duration::from_secs(2));
            assert_eq!(clock.pending_sleep_count(), 0);
            assert!(futures::poll!(sleep.as_mut()).is_pending());
            assert_eq!(clock.pending_sleep_count(), 1);
        }
        assert_eq!(clock.pending_sleep_count(), 0);
        clock.advance(Duration::from_secs(1));
        clock.sleep(Duration::ZERO).await;
        clock.sleep(Duration::MAX).await;
        assert_eq!(clock.pending_sleep_count(), 0);
    }

    #[test]
    #[should_panic(expected = "test controls require a fake clock")]
    fn real_clock_rejects_advancement() {
        Clock::default().advance(Duration::ZERO);
    }

    #[test]
    #[should_panic(expected = "test controls require a fake clock")]
    fn real_clock_rejects_sleep_inspection() {
        Clock::default().pending_sleep_count();
    }
}
