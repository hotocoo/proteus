//! Frame pacing: each guest frame goes on screen at a display refresh chosen so that the guest's
//! uneven timing never moves it to a different refresh.
//!
//! The guest's frames come unevenly, 15 to 19 ms apart at 60 fps, because its timers fire late
//! under the hypervisor. Drawn the moment they came, frames that arrived close to a refresh were
//! shown at that refresh or the next one by chance: on screen, 16.7 ms steps mixed with 33 ms
//! holds and skipped frames. Here each frame is kept (its buffer held) and drawn for the first
//! refresh at least `D` after it came, with `D` set so that the frames' arrival times sit half a
//! refresh away from that cut-off: the wobble then never changes which refresh a frame lands on.
//! Frames are drawn in order, one per refresh. Drawn frames are timed at their refresh, so a
//! refresh with no frame to draw shows as a longer gap: what the toolbar counts is what the
//! screen got.

use std::collections::VecDeque;

use crate::config::{PACING_MAX_GAP, PACING_MAX_QUEUED, PACING_PHASE_WEIGHT};

/// Decides, refresh by refresh, which kept guest frame goes on screen. Times are seconds on the
/// display clock.
pub struct Pacer<T> {
    /// Frames that came and are not drawn yet, oldest first, with when each came.
    queued: VecDeque<(f64, T)>,
    last_arrival: Option<f64>,
    /// The display's refresh grid: one refresh time, and the period.
    grid: Option<(f64, f64)>,
    /// Where in the refresh period frames come, as a running mean of unit vectors.
    phase: (f64, f64),
    /// How far ahead of now refreshes are announced (the earliest a frame can still make).
    ahead: f64,
}

impl<T> Default for Pacer<T> {
    fn default() -> Self {
        Self {
            queued: VecDeque::new(),
            last_arrival: None,
            grid: None,
            phase: (0.0, 0.0),
            ahead: 0.0,
        }
    }
}

impl<T> Pacer<T> {
    /// Guest frame `frame` came at `at`.
    pub fn frame_arrived(&mut self, at: f64, frame: T) {
        let settled = self
            .last_arrival
            .is_some_and(|last| at - last <= PACING_MAX_GAP.as_secs_f64());
        if let Some((tick, period)) = self.grid.filter(|_| settled) {
            let angle = std::f64::consts::TAU * (at - tick).rem_euclid(period) / period;
            let w = PACING_PHASE_WEIGHT;
            self.phase.0 += w * (angle.cos() - self.phase.0);
            self.phase.1 += w * (angle.sin() - self.phase.1);
        }
        self.last_arrival = Some(at);
        // Behind by more than the queue holds: the oldest is skipped, so delay never builds up.
        if self.queued.len() == PACING_MAX_QUEUED {
            self.queued.pop_front();
        }
        self.queued.push_back((at, frame));
    }

    /// The display refreshes at `at`, every `period`, announced at `now`: the frame to draw for it,
    /// if one is due.
    pub fn refresh(&mut self, at: f64, period: f64, now: f64) -> Option<T> {
        if period <= 0.0 {
            return None;
        }
        self.grid = Some((at, period));
        // The lead refreshes are announced with, kept at its recent worst so frames make it.
        let lead = (at - now).clamp(0.0, period * 2.0);
        self.ahead = if lead > self.ahead {
            lead
        } else {
            self.ahead + PACING_PHASE_WEIGHT * (lead - self.ahead)
        };
        let delay = self.delay(period);
        let &(arrived, _) = self.queued.front()?;
        if at < arrived + delay {
            return None;
        }
        self.queued.pop_front().map(|(_, frame)| frame)
    }

    /// How long after it came a frame is drawn at the earliest (`D` above): at least the lead
    /// refreshes are announced with, and half a period from where frames come.
    fn delay(&self, period: f64) -> f64 {
        let earliest = self.ahead;
        let (x, y) = self.phase;
        if x.hypot(y) < 0.5 {
            // No settled phase (frames come at all points of the period): draw as they come.
            return earliest;
        }
        let phase = y.atan2(x).rem_euclid(std::f64::consts::TAU) / std::f64::consts::TAU * period;
        earliest + (period / 2.0 - phase - earliest).rem_euclid(period)
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use mac::{DisplayClock, media_time};

/// Elsewhere there is no display clock, so no pacer is made.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub fn media_time() -> f64 {
    0.0
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod mac {
    use std::ffi::c_void;
    use std::sync::{Arc, OnceLock};

    use crate::window::Notice;

    #[link(name = "QuartzCore", kind = "framework")]
    unsafe extern "C" {
        fn CACurrentMediaTime() -> f64;
    }

    /// The display clock's time now, in seconds.
    pub fn media_time() -> f64 {
        // SAFETY: reads the host clock.
        unsafe { CACurrentMediaTime() }
    }

    #[repr(C)]
    struct TimeStamp {
        version: u32,
        video_time_scale: i32,
        video_time: i64,
        host_time: u64,
        rate_scalar: f64,
        video_refresh_period: i64,
        smpte_time: [u8; 24],
        flags: u64,
        reserved: u64,
    }

    type Callback = unsafe extern "C" fn(
        link: *mut c_void,
        now: *const TimeStamp,
        output: *const TimeStamp,
        flags_in: u64,
        flags_out: *mut u64,
        context: *mut c_void,
    ) -> i32;

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVDisplayLinkCreateWithActiveCGDisplays(link: *mut *mut c_void) -> i32;
        fn CVDisplayLinkSetOutputCallback(link: *mut c_void, cb: Callback, ctx: *mut c_void)
        -> i32;
        fn CVDisplayLinkStart(link: *mut c_void) -> i32;
        fn CVDisplayLinkStop(link: *mut c_void) -> i32;
        fn CVDisplayLinkRelease(link: *mut c_void);
    }

    type Notify = Arc<dyn Fn(Notice) + Send + Sync>;

    /// Tells the window of every display refresh, as `Notice::Refresh`, until dropped.
    pub struct DisplayClock {
        link: *mut c_void,
        notify: *mut Notify,
    }

    // SAFETY: the link is only started and stopped from the thread that owns this value; the
    // display link's own thread only reads `notify`, which outlives it.
    unsafe impl Send for DisplayClock {}

    impl DisplayClock {
        pub fn start(notify: Notify) -> Option<Self> {
            let mut link = std::ptr::null_mut();
            // SAFETY: makes a display link for the displays now active, or fails.
            if unsafe { CVDisplayLinkCreateWithActiveCGDisplays(&mut link) } != 0 || link.is_null()
            {
                return None;
            }
            let notify = Box::into_raw(Box::new(notify));
            // SAFETY: `notify` stays valid until the link is stopped in `drop`.
            let started = unsafe {
                CVDisplayLinkSetOutputCallback(link, refreshed, notify.cast()) == 0
                    && CVDisplayLinkStart(link) == 0
            };
            let clock = Self { link, notify };
            started.then_some(clock)
        }
    }

    impl Drop for DisplayClock {
        fn drop(&mut self) {
            // SAFETY: stopping waits out a callback in progress; then nothing reads `notify`.
            unsafe {
                CVDisplayLinkStop(self.link);
                CVDisplayLinkRelease(self.link);
                drop(Box::from_raw(self.notify));
            }
        }
    }

    unsafe extern "C" fn refreshed(
        _link: *mut c_void,
        _now: *const TimeStamp,
        output: *const TimeStamp,
        _flags_in: u64,
        _flags_out: *mut u64,
        context: *mut c_void,
    ) -> i32 {
        static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();
        let (numer, denom) = *TIMEBASE.get_or_init(|| {
            #[repr(C)]
            struct Info {
                numer: u32,
                denom: u32,
            }
            unsafe extern "C" {
                fn mach_timebase_info(info: *mut Info) -> i32;
            }
            let mut info = Info { numer: 1, denom: 1 };
            // SAFETY: fills the struct it is given.
            unsafe { mach_timebase_info(&mut info) };
            (info.numer, info.denom.max(1))
        });
        // SAFETY: the display link passes a valid time stamp and the context `start` gave it.
        let (output, notify) = unsafe { (&*output, &*context.cast::<Notify>()) };
        let at = output.host_time as f64 * f64::from(numer) / f64::from(denom) / 1e9;
        let period = if output.video_time_scale > 0 {
            output.video_refresh_period as f64 / f64::from(output.video_time_scale)
        } else {
            0.0
        };
        notify(Notice::Refresh { at, period });
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs guest frames `frame_time` apart, each up to `wobble` late (a fixed pattern), against
    /// a display refreshing every `period`, refreshes announced 7 ms ahead; returns, once the
    /// pacer settled, the gaps between drawn frames in refreshes, and whether they came in order.
    fn run(frame_time: f64, period: f64, offset: f64, wobble: f64) -> (Vec<i64>, bool) {
        let ahead = 0.007;
        let pattern = [0.0, 1.0, 0.3, 0.8, 0.1, 0.95, 0.2, 0.6];
        let mut pacer = Pacer::default();
        let mut shown = Vec::new();
        let mut frame = 0usize;
        for refresh in 0..2400i64 {
            let at = refresh as f64 * period;
            let now = at - ahead;
            // Frames that came by `now` are known when this refresh is announced.
            loop {
                let arrival =
                    frame as f64 * frame_time + offset + wobble * pattern[frame % pattern.len()];
                if arrival > now {
                    break;
                }
                pacer.frame_arrived(arrival, frame);
                frame += 1;
            }
            if let Some(drawn) = pacer.refresh(at, period, now) {
                shown.push((refresh, drawn));
            }
        }
        let settled = &shown[100..];
        let gaps = settled.windows(2).map(|w| w[1].0 - w[0].0).collect();
        let in_order = settled.windows(2).all(|w| w[1].1 == w[0].1 + 1);
        (gaps, in_order)
    }

    #[test]
    fn uneven_60_fps_frames_land_one_per_refresh_at_60_hz_whatever_their_phase() {
        for tenth in 0..10 {
            let offset = f64::from(tenth) / 10.0 / 60.0;
            let (gaps, in_order) = run(1.0 / 60.0, 1.0 / 60.0, offset, 0.0017);
            assert!(
                in_order && gaps.iter().all(|&gap| gap == 1),
                "{offset}: {gaps:?}"
            );
        }
    }

    #[test]
    fn uneven_60_fps_frames_land_every_second_refresh_at_120_hz() {
        for tenth in 0..10 {
            let offset = f64::from(tenth) / 10.0 / 60.0;
            let (gaps, in_order) = run(1.0 / 60.0, 1.0 / 120.0, offset, 0.0017);
            assert!(
                in_order && gaps.iter().all(|&gap| gap == 2),
                "{offset}: {gaps:?}"
            );
        }
    }

    #[test]
    fn after_a_stall_frames_go_back_to_one_per_refresh() {
        let period = 1.0 / 60.0;
        let mut pacer = Pacer::default();
        let mut drawn = Vec::new();
        let mut frame = 0i64;
        for refresh in 0..600i64 {
            let at = refresh as f64 * period;
            let now = at - 0.007;
            loop {
                // The guest stalls for 50 ms at frame 300, then carries on.
                let stall = if frame >= 300 { 0.05 } else { 0.0 };
                let arrival = frame as f64 * period + 0.004 + stall;
                if arrival > now {
                    break;
                }
                pacer.frame_arrived(arrival, frame);
                frame += 1;
            }
            if let Some(frame) = pacer.refresh(at, period, now) {
                drawn.push((refresh, frame));
            }
        }
        let after = drawn.iter().skip_while(|(_, frame)| *frame < 330);
        let refreshes: Vec<i64> = after.map(|(refresh, _)| *refresh).collect();
        assert!(
            refreshes.windows(2).all(|w| w[1] - w[0] == 1),
            "{refreshes:?}"
        );
    }
}
