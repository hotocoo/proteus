//! Freezing the guest and letting it go on. A process runs one machine, so this is process-wide:
//! the vCPU threads park here, and so does every host thread that polls the guest.
//!
//! The guest's clocks stand still meanwhile: the VM holds those it keeps (`Vm::hold_clock`), and
//! each vCPU hides the time skipped from its counter before it enters the guest again. Android's
//! clock is set afterwards, by `Controller::resume`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use crate::config::{PAUSE_TIMEOUT, STOP_KICK_INTERVAL};
use crate::shared::lock;

/// Makes every vCPU leave the guest.
type Kick = Arc<dyn Fn() + Send + Sync>;
/// Holds the machine's clocks (true) or lets them go on; false if the guest cannot be paused.
type Clock = Arc<dyn Fn(bool) -> bool + Send + Sync>;

#[derive(Default)]
struct State {
    /// vCPU threads in their run loop, and how many of those are parked.
    inside: u32,
    parked: u32,
    /// The host's tick count when the last vCPU parked.
    frozen_at: Option<u64>,
    /// Ticks the guest has not seen, over all pauses.
    skipped: u64,
    /// The same in time: since when this pause lasts, and how long the ones before it did.
    since: Option<Instant>,
    rested: Duration,
    kick: Option<Kick>,
    clock: Option<Clock>,
    /// Pauses begun.
    count: u64,
    /// Threads that hold something to stop while paused: unparked at each change.
    watchers: Vec<Thread>,
}

#[derive(Default)]
pub struct Pause {
    wanted: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
    /// One pause at a time.
    pausing: Mutex<()>,
}

/// Counts a vCPU thread in for as long as it is held.
pub struct Inside<'a>(&'a Pause);

impl Drop for Inside<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).inside -= 1;
        self.0.changed.notify_all();
    }
}

impl Pause {
    pub fn paused(&self) -> bool {
        self.wanted.load(Ordering::SeqCst)
    }

    pub fn count(&self) -> u64 {
        lock(&self.state).count
    }

    /// Has the calling thread unparked whenever the guest is paused or resumed.
    pub fn watch(&self) {
        lock(&self.state).watchers.push(thread::current());
    }

    /// Ends the calling thread's `watch`.
    pub fn unwatch(&self) {
        let me = thread::current().id();
        lock(&self.state).watchers.retain(|one| one.id() != me);
    }

    /// Ticks to hide from the guest's counter.
    pub fn skipped(&self) -> u64 {
        lock(&self.state).skipped
    }

    /// Now, on a clock that stands still while the guest does.
    pub fn now(&self) -> Instant {
        let state = lock(&self.state);
        let now = Instant::now();
        let rested = state.rested + state.since.map_or(Duration::ZERO, |since| now - since);
        now.checked_sub(rested).unwrap_or(now)
    }

    /// The machine that runs now, or `None` as it ends.
    pub fn machine(&self, kick: Option<Kick>) {
        let mut state = lock(&self.state);
        if kick.is_none() {
            state.clock = None;
        }
        state.kick = kick;
    }

    /// The clocks of the machine that runs now.
    pub fn clock(&self, clock: Option<Clock>) {
        lock(&self.state).clock = clock;
    }

    pub fn enter(&self) -> Inside<'_> {
        lock(&self.state).inside += 1;
        Inside(self)
    }

    /// What a vCPU thread does between two entries into the guest: waits out a pause.
    pub fn park(&self) {
        if !self.paused() {
            return;
        }
        let mut state = lock(&self.state);
        state.parked += 1;
        self.changed.notify_all();
        state = self.wait_while_wanted(state);
        state.parked -= 1;
    }

    /// Blocks while the guest is paused; for threads that would poll it.
    pub fn wait(&self) {
        if self.paused() {
            drop(self.wait_while_wanted(lock(&self.state)));
        }
    }

    fn wait_while_wanted<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed
            .wait_while(state, |_| self.paused())
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Freezes the guest, and returns once no vCPU is in it. False if there is no machine, or a
    /// vCPU did not come out in time; the guest then goes on.
    pub fn pause(&self, ticks: impl Fn() -> u64) -> bool {
        let _one = lock(&self.pausing);
        let mut state = lock(&self.state);
        let Some(kick) = state.kick.clone() else {
            return false;
        };
        if self.paused() {
            return true;
        }
        self.wanted.store(true, Ordering::SeqCst);
        state.count += 1;
        state.watchers.iter().for_each(Thread::unpark);
        let give_up = Instant::now() + PAUSE_TIMEOUT;
        // A kick only reaches a vCPU that is in the guest at that moment, so it is repeated.
        while self.paused() && state.parked < state.inside && Instant::now() < give_up {
            drop(state);
            kick();
            state = self
                .changed
                .wait_timeout(lock(&self.state), STOP_KICK_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if !self.paused()
            || state.parked < state.inside
            || state.clock.as_ref().is_some_and(|hold| !hold(true))
        {
            drop(state);
            self.resume(ticks);
            return false;
        }
        // Read only now: a later reading than any the guest has made, so its counter cannot
        // step back.
        state.frozen_at = Some(ticks());
        state.since = Some(Instant::now());
        true
    }

    /// Lets the guest go on. True if it was paused.
    pub fn resume(&self, ticks: impl Fn() -> u64) -> bool {
        let mut state = lock(&self.state);
        if let Some(since) = state.frozen_at.take() {
            state.skipped += ticks().saturating_sub(since);
            // Before any vCPU is let go.
            if let Some(clock) = &state.clock {
                clock(false);
            }
        }
        if let Some(since) = state.since.take() {
            state.rested += since.elapsed();
        }
        let was = self.wanted.swap(false, Ordering::SeqCst);
        state.watchers.iter().for_each(Thread::unpark);
        drop(state);
        self.changed.notify_all();
        was
    }
}

/// This process's.
pub static PAUSE: std::sync::LazyLock<Pause> = std::sync::LazyLock::new(Pause::default);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn a_watching_thread_is_woken_by_pausing_and_by_resuming() {
        let pause = Pause::default();
        pause.machine(Some(Arc::new(|| {})));
        pause.watch();
        let woken = || {
            let began = Instant::now();
            thread::park_timeout(PAUSE_TIMEOUT);
            began.elapsed() < PAUSE_TIMEOUT
        };
        assert!(pause.pause(|| 0));
        assert!(woken(), "by the pause");
        assert!(pause.resume(|| 0));
        assert!(woken(), "by the resume");
    }

    #[test]
    fn its_clock_stands_still_while_paused() {
        let pause = Pause::default();
        pause.machine(Some(Arc::new(|| {})));
        let nap = Duration::from_millis(20);
        let began = pause.now();
        assert!(pause.pause(|| 0));
        let paused = pause.now();
        thread::sleep(nap);
        assert_eq!(pause.now(), paused);
        assert!(pause.resume(|| 0));
        thread::sleep(nap);
        assert!(pause.now() >= paused + nap && paused >= began);
        assert!(Instant::now() - pause.now() >= nap, "behind by the pause");
    }

    #[test]
    fn holds_the_clocks_once_per_pause_and_a_refusal_leaves_the_guest_running() {
        let pause = Pause::default();
        pause.machine(Some(Arc::new(|| {})));
        let held = Arc::new(Mutex::new(Vec::new()));
        let can = Arc::new(AtomicBool::new(false));
        let (seen, may) = (Arc::clone(&held), Arc::clone(&can));
        pause.clock(Some(Arc::new(move |hold| {
            lock(&seen).push(hold);
            may.load(Ordering::SeqCst)
        })));
        assert!(!pause.pause(|| 0), "refused");
        assert!(!pause.paused() && !pause.resume(|| 0));
        assert_eq!(*lock(&held), [true], "nothing to let go");
        can.store(true, Ordering::SeqCst);
        assert!(pause.pause(|| 0) && pause.pause(|| 0));
        assert!(pause.resume(|| 0));
        assert!(!pause.resume(|| 0));
        assert_eq!(*lock(&held), [true, true, false]);
        // The next machine brings its own.
        pause.machine(None);
        pause.machine(Some(Arc::new(|| {})));
        assert!(pause.pause(|| 0));
        assert_eq!(lock(&held).len(), 3);
    }

    #[test]
    fn parks_every_vcpu_and_skips_only_the_time_they_were_parked() {
        let pause = Pause::default();
        let now = AtomicU64::new(100);
        let ticks = || now.load(Ordering::SeqCst);
        assert!(!pause.pause(ticks), "no machine to pause");
        let done = AtomicBool::new(false);
        let entered = AtomicU64::new(0);
        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let _inside = pause.enter();
                    entered.fetch_add(1, Ordering::SeqCst);
                    while !done.load(Ordering::SeqCst) {
                        pause.park();
                        thread::yield_now();
                    }
                });
            }
            while entered.load(Ordering::SeqCst) < 2 {
                thread::yield_now();
            }
            pause.machine(Some(Arc::new(|| {})));
            for _ in 0..100 {
                assert!(pause.pause(ticks));
                assert!(pause.paused());
                now.fetch_add(5, Ordering::SeqCst);
                assert!(pause.resume(ticks));
                now.fetch_add(7, Ordering::SeqCst);
            }
            done.store(true, Ordering::SeqCst);
        });
        assert_eq!(pause.skipped(), 500);
        assert!(!pause.resume(ticks), "it was not paused");
    }
}
