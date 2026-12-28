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

use crate::config::{
    PACING_BUFFER_REFRESHES, PACING_CADENCE_FRAMES, PACING_DRAW_TIME, PACING_FASTER,
    PACING_HOLD_FRAMES, PACING_MAX_GAP, PACING_MAX_HOLD, PACING_MAX_QUEUED, PACING_PHASE_WEIGHT,
    PACING_SLOWEST, PACING_SPARE_FASTER, PACING_WHOLE_SLACK,
};

/// Decides which kept guest frame goes on screen at which display refresh. Times are seconds on
/// the display clock.
pub struct Pacer<T> {
    /// Frames that came and are not drawn yet, oldest first, with when each came.
    queued: VecDeque<(f64, T)>,
    last_arrival: Option<f64>,
    /// The display's refresh period.
    period: f64,
    /// The next refresh, once announced, and whether a frame is drawn for it already.
    slot: Option<(f64, bool)>,
    /// Where in the refresh period frames come, as a running mean of unit vectors.
    phase: (f64, f64),
    /// Recent waits between the guest's frames.
    gaps: VecDeque<f64>,
    /// How many frames have come, and which of them was drawn last.
    arrived: u64,
    drawn: u64,
    /// The refresh the next frame is due at, while frames keep their cadence, and the frame
    /// length in refreshes that cadence was set with.
    next_due: Option<(f64, u32)>,
    /// The refresh the last frame was drawn for.
    last_shown: Option<f64>,
}

impl<T> Default for Pacer<T> {
    fn default() -> Self {
        Self {
            // Both queues have fixed bounds; reserve them before frames start arriving.
            queued: VecDeque::with_capacity(PACING_MAX_QUEUED),
            last_arrival: None,
            period: 0.0,
            slot: None,
            phase: (0.0, 0.0),
            gaps: VecDeque::with_capacity(PACING_CADENCE_FRAMES),
            arrived: 0,
            drawn: 0,
            next_due: None,
            last_shown: None,
        }
    }
}

impl<T> Pacer<T> {
    /// Guest frame `frame` came at `at`: it is to be drawn now, for refresh `.1`, if returned.
    pub fn frame_arrived(&mut self, at: f64, frame: T) -> Option<(T, f64)> {
        let settled = self
            .last_arrival
            .is_some_and(|last| at - last <= PACING_MAX_GAP.as_secs_f64());
        if let Some((refresh, _)) = self.slot.filter(|_| settled && self.period > 0.0) {
            let period = self.period;
            let angle = std::f64::consts::TAU * (at - refresh).rem_euclid(period) / period;
            let w = PACING_PHASE_WEIGHT;
            let (sin, cos) = angle.sin_cos();
            self.phase.0 += w * (cos - self.phase.0);
            self.phase.1 += w * (sin - self.phase.1);
        }
        if let Some(gap) = self.last_arrival.map(|last| at - last).filter(|_| settled) {
            if self.gaps.len() == PACING_CADENCE_FRAMES {
                self.gaps.pop_front();
            }
            self.gaps.push_back(gap);
        }
        self.last_arrival = Some(at);
        // Behind by more than the queue holds: the oldest is skipped, so delay never builds up.
        if self.queued.len() == PACING_MAX_QUEUED {
            self.queued.pop_front();
        }
        self.arrived += 1;
        self.queued.push_back((at, frame));
        self.release(at)
    }

    /// The next display refresh is at `at`, every `period`, announced at `now`: the frame to draw
    /// for it now, if one is due.
    pub fn refresh(&mut self, at: f64, period: f64, now: f64) -> Option<(T, f64)> {
        if period <= 0.0 {
            return None;
        }
        self.period = period;
        self.slot = Some((at, false));
        self.release(now)
    }

    /// Takes the oldest frame if the announced refresh is free, the frame is due for it, and there
    /// is still time to draw it.
    fn release(&mut self, now: f64) -> Option<(T, f64)> {
        let (refresh, taken) = self.slot?;
        let &(arrived, _) = self.queued.front()?;
        let in_time = refresh - now >= PACING_DRAW_TIME.as_secs_f64();
        if taken || !in_time {
            return None;
        }
        let half = self.period / 2.0;
        // Both cadence decisions use the same samples; compute the median once, not twice.
        let usual = self.usual_gap();
        let length = self.frame_length(usual);
        let hold = length.round() as u32;
        let whole = (length - f64::from(hold)).abs() <= PACING_WHOLE_SLACK;
        // Most refreshes one frame stays when it is placed by when it came.
        let most = if whole { hold } else { length.ceil() as u32 };
        let due = match self.next_due {
            // Keeping cadence: the frame goes up at its refresh, even if it came late.
            Some((due, held)) if whole && refresh < due + half && held == hold => {
                refresh >= due - half
            }
            // Its refresh went by with no frame, none was set, or the guest's frame rate changed
            // (a loading screen at 30 fps, say): placed by when it came, which also brings the
            // buffer back.
            // At most one refresh more than the frame length is waited for that, though: with a
            // frame ready, every further empty refresh would be one more visible hitch.
            _ => {
                let waited = self.last_shown.map_or(0.0, |last| refresh - last);
                refresh >= arrived + self.delay()
                    || waited >= f64::from(most + 1) * self.period - half
            }
        };
        if !due {
            return None;
        }
        self.slot = Some((refresh, true));
        self.last_shown = Some(refresh);
        self.next_due = whole.then_some((refresh + f64::from(hold) * self.period, hold));
        self.skip_to_pace(usual);
        self.drawn = self.arrived - (self.queued.len() as u64 - 1);
        self.queued.pop_front().map(|(_, frame)| (frame, refresh))
    }

    /// With a guest faster than the display, brings the frame to draw to the front: as many after
    /// the last one as the guest draws in a refresh, so that movement stays even wherever in the
    /// refresh frames come, and not older than it has to be.
    fn skip_to_pace(&mut self, usual: Option<f64>) {
        let faster = |gap: &f64| *gap > 0.0 && *gap <= PACING_FASTER * self.period;
        let Some(gap) = usual.filter(faster) else {
            return;
        };
        let wanted = self.drawn + (self.period / gap).round() as u64;
        while self.queued.len() > 1 {
            let front = self.arrived - (self.queued.len() as u64 - 1);
            if front >= wanted && self.queued.len() <= PACING_SPARE_FASTER + 1 {
                return;
            }
            self.queued.pop_front();
        }
    }

    /// The usual wait between the guest's last few frames.
    fn usual_gap(&self) -> Option<f64> {
        if self.gaps.is_empty() {
            return None;
        }
        let recent = self.gaps.len().saturating_sub(PACING_HOLD_FRAMES);
        // Pacing runs for every guest frame: keep the samples on the stack, not in a Vec.
        let mut gaps = [0.0; PACING_CADENCE_FRAMES];
        let mut len = 0;
        for &gap in self.gaps.iter().skip(recent) {
            gaps[len] = gap;
            len += 1;
        }
        // Only the median is needed; selecting it avoids sorting every sample.
        let median = len / 2;
        gaps[..len].select_nth_unstable_by(median, f64::total_cmp);
        Some(gaps[median])
    }

    /// The guest's usual frame time in refreshes, from its last few frames: 1 to `PACING_MAX_HOLD`.
    fn frame_length(&self, usual: Option<f64>) -> f64 {
        let rhythm = |gap: &f64| *gap <= PACING_SLOWEST.as_secs_f64();
        let Some(usual) = usual.filter(rhythm) else {
            return 1.0;
        };
        (usual / self.period).clamp(1.0, f64::from(PACING_MAX_HOLD))
    }

    /// How long after it came a frame is drawn at the earliest (`D` above): at least the time a
    /// drawing takes, and half a period from where frames come.
    fn delay(&self) -> f64 {
        let earliest = PACING_DRAW_TIME.as_secs_f64();
        let period = self.period;
        // Plus whole refreshes of buffer: a frame that much late still makes its refresh.
        let buffer = f64::from(PACING_BUFFER_REFRESHES) * period;
        let (x, y) = self.phase;
        // The phase is a bounded mean of unit vectors, so squared magnitude avoids a square root.
        if period <= 0.0 || x * x + y * y < 0.25 {
            // No settled phase (frames come at all points of the period).
            return earliest + buffer;
        }
        let phase = y.atan2(x).rem_euclid(std::f64::consts::TAU) / std::f64::consts::TAU * period;
        earliest + (period / 2.0 - phase - earliest).rem_euclid(period) + buffer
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
        fn CVDisplayLinkSetCurrentCGDisplay(link: *mut c_void, display: u32) -> i32;
        fn CVDisplayLinkStart(link: *mut c_void) -> i32;
        fn CVDisplayLinkStop(link: *mut c_void) -> i32;
        fn CVDisplayLinkRelease(link: *mut c_void);
    }

    type Notify = Arc<dyn Fn(Notice) + Send + Sync>;

    /// Tells the window of every display refresh, as `Notice::Refresh`, until dropped.
    pub struct DisplayClock {
        link: *mut c_void,
        notify: *mut Notify,
        /// The display it follows, once one was named.
        display: Option<u32>,
    }

    // SAFETY: the link is only started and stopped from the thread that owns this value; the
    // display link's own thread only reads `notify`, which outlives it.
    unsafe impl Send for DisplayClock {}

    impl DisplayClock {
        pub fn start(notify: Notify) -> Option<Self> {
            let mut link = std::ptr::null_mut();
            // SAFETY: makes a display link for the displays now active, or fails.
            let created = unsafe { CVDisplayLinkCreateWithActiveCGDisplays(&mut link) };
            if created != 0 || link.is_null() {
                if !link.is_null() {
                    // SAFETY: a non-null link was returned even on failure; release that object.
                    unsafe { CVDisplayLinkRelease(link) };
                }
                return None;
            }
            let notify = Box::into_raw(Box::new(notify));
            // SAFETY: `notify` stays valid until the link is stopped in `drop`.
            let started = unsafe {
                CVDisplayLinkSetOutputCallback(link, refreshed, notify.cast()) == 0
                    && CVDisplayLinkStart(link) == 0
            };
            let clock = Self {
                link,
                notify,
                display: None,
            };
            started.then_some(clock)
        }

        /// Follows `display`, the one the window is on: each has a refresh of its own.
        pub fn follow(&mut self, display: u32) {
            if self.display != Some(display) {
                self.display = Some(display);
                // SAFETY: the link lives as long as `self`. A display that is gone is refused, and
                // the link stays on the one it had.
                unsafe { CVDisplayLinkSetCurrentCGDisplay(self.link, display) };
            }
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

    /// Plays guest frames arriving at `arrival(n)` against a display refreshing every `period`,
    /// each refresh announced 7 ms ahead; returns the refresh numbers frames were drawn for, with
    /// the frame numbers, once settled.
    fn play(period: f64, frames: usize, arrival: impl Fn(usize) -> f64) -> Vec<(i64, usize)> {
        play_ahead(period, frames, arrival, |_| 0.007)
    }

    /// As `play`, refresh `n` announced `ahead(n)` before it.
    fn play_ahead(
        period: f64,
        frames: usize,
        arrival: impl Fn(usize) -> f64,
        ahead: impl Fn(i64) -> f64,
    ) -> Vec<(i64, usize)> {
        let mut pacer = Pacer::default();
        let mut shown = Vec::new();
        let mut frame = 0usize;
        let mut refresh = 0i64;
        while frame < frames {
            let notice = refresh as f64 * period - ahead(refresh);
            if arrival(frame) <= notice {
                if let Some((n, at)) = pacer.frame_arrived(arrival(frame), frame) {
                    shown.push(((at / period).round() as i64, n));
                }
                frame += 1;
            } else {
                let at = refresh as f64 * period;
                if let Some((n, at)) = pacer.refresh(at, period, notice) {
                    shown.push(((at / period).round() as i64, n));
                }
                refresh += 1;
            }
        }
        shown.split_off(100)
    }

    fn steady(shown: &[(i64, usize)], step: i64) -> bool {
        shown
            .windows(2)
            .all(|w| w[1].0 - w[0].0 == step && w[1].1 == w[0].1 + 1)
    }

    fn steady_frames(shown: &[(i64, usize)]) -> bool {
        shown.windows(2).all(|w| w[1].1 == w[0].1 + 1)
    }

    const WOBBLE: [f64; 8] = [0.0, 1.0, 0.3, 0.8, 0.1, 0.95, 0.2, 0.6];

    #[test]
    fn usual_gap_ignores_old_samples_and_uses_the_median() {
        let mut pacer = Pacer::<()>::default();
        assert_eq!(pacer.usual_gap(), None);
        for gap in [1000.0, 1000.0, 8.0, 1.0, 7.0, 2.0, 6.0, 3.0, 5.0, 4.0] {
            pacer.gaps.push_back(gap);
        }
        assert_eq!(pacer.usual_gap(), Some(5.0));
    }

    #[test]
    fn usual_gap_matches_sorted_median_at_every_cadence_length() {
        for len in 0..=PACING_CADENCE_FRAMES {
            let mut pacer = Pacer::<()>::default();
            let values: Vec<f64> = (0..len).map(|n| ((n * 17 % 23) as f64) / 7.0).collect();
            pacer.gaps.extend(values.iter().copied());
            let recent = len.saturating_sub(PACING_HOLD_FRAMES);
            let mut expected = values[recent..].to_vec();
            expected.sort_by(f64::total_cmp);
            assert_eq!(
                pacer.usual_gap(),
                expected.get(expected.len() / 2).copied(),
                "{len} samples"
            );
        }
    }

    #[test]
    fn uneven_60_fps_frames_land_one_per_refresh_at_60_hz_whatever_their_phase() {
        for tenth in 0..20 {
            let offset = f64::from(tenth) / 20.0 / 60.0;
            let shown = play(1.0 / 60.0, 2000, |n| {
                n as f64 / 60.0 + offset + 0.0017 * WOBBLE[n % WOBBLE.len()]
            });
            assert!(steady(&shown, 1), "offset {offset}: {:?}", &shown[..20]);
        }
    }

    #[test]
    fn uneven_60_fps_frames_land_every_second_refresh_at_120_hz() {
        for tenth in 0..20 {
            let offset = f64::from(tenth) / 20.0 / 60.0;
            let shown = play(1.0 / 120.0, 2000, |n| {
                n as f64 / 60.0 + offset + 0.0017 * WOBBLE[n % WOBBLE.len()]
            });
            assert!(steady(&shown, 2), "offset {offset}: {:?}", &shown[..20]);
        }
    }

    /// Every frame drawn, in order, each `low` or `high` refreshes after the one before.
    fn every_frame_within(shown: &[(i64, usize)], low: i64, high: i64) -> bool {
        steady_frames(shown)
            && shown
                .windows(2)
                .all(|w| (low..=high).contains(&(w[1].0 - w[0].0)))
    }

    #[test]
    fn uneven_60_fps_frames_all_show_on_displays_that_are_not_a_multiple_of_60() {
        for (hz, low, high) in [(90.0, 1, 2), (144.0, 2, 3)] {
            frames_all_show(60.0, hz, low, high);
        }
    }

    /// Plays uneven frames at `fps` on a `hz` display at twenty phases and checks that every frame
    /// shows, `low` to `high` refreshes after the one before.
    fn frames_all_show(fps: f64, hz: f64, low: i64, high: i64) {
        for tenth in 0..20 {
            let offset = f64::from(tenth) / 20.0 / fps;
            let shown = play(1.0 / hz, 2000, |n| {
                n as f64 / fps + offset + 0.0017 * WOBBLE[n % WOBBLE.len()]
            });
            assert!(
                every_frame_within(&shown, low, high),
                "{fps} fps at {hz} Hz, offset {offset}: {:?}",
                &shown[..20]
            );
        }
    }

    #[test]
    fn games_past_60_fps_show_every_frame_on_a_120_hz_display() {
        // With Android's 60 fps game cap off (`setup`), games run at 90 or 120.
        frames_all_show(120.0, 120.0, 1, 1);
        frames_all_show(90.0, 120.0, 1, 2);
    }

    #[test]
    fn a_guest_slower_than_the_display_still_shows_every_frame() {
        // Around where a frame length stops counting as whole refreshes (0.25 off), both sides.
        for fps in [40.0, 45.0, 48.0, 50.0] {
            frames_all_show(fps, 60.0, 1, 2);
        }
        for fps in [50.0, 53.0, 55.0] {
            frames_all_show(fps, 120.0, 2, 3);
        }
    }

    #[test]
    fn a_frame_almost_a_refresh_late_still_lands_on_time() {
        for tenth in 0..20 {
            let offset = f64::from(tenth) / 20.0 / 60.0;
            let shown = play(1.0 / 60.0, 1000, |n| {
                let late = if n % 200 == 150 { 0.015 } else { 0.0 };
                n as f64 / 60.0 + offset + 0.0017 * WOBBLE[n % WOBBLE.len()] + late
            });
            let bad: Vec<_> = shown
                .windows(2)
                .filter(|w| w[1].0 - w[0].0 != 1 || w[1].1 != w[0].1 + 1)
                .take(4)
                .collect();
            assert!(bad.is_empty(), "offset {offset}: {bad:?}");
        }
    }

    #[test]
    fn refreshes_announced_now_one_now_one_and_a_half_refreshes_ahead_miss_nothing() {
        // The display link announced refreshes about 24 ms ahead, switching for a while to
        // about 16 ms ahead now and then.
        let ahead = |n: i64| if (n / 37) % 3 == 1 { 0.0157 } else { 0.024 };
        for tenth in 0..20 {
            let offset = f64::from(tenth) / 20.0 / 60.0;
            let shown = play_ahead(
                1.0 / 60.0,
                2000,
                |n| n as f64 / 60.0 + offset + 0.0017 * WOBBLE[n % WOBBLE.len()],
                ahead,
            );
            let bad: Vec<_> = shown
                .windows(2)
                .filter(|w| w[1].0 - w[0].0 != 1 || w[1].1 != w[0].1 + 1)
                .take(4)
                .collect();
            assert!(bad.is_empty(), "offset {offset}: {bad:?}");
        }
    }

    #[test]
    fn frames_keep_a_refresh_of_buffer_with_refreshes_announced_far_ahead() {
        let period = 1.0 / 60.0;
        for tenth in 0..20 {
            let offset = f64::from(tenth) / 20.0 / 60.0;
            let arrival = |n: usize| n as f64 / 60.0 + offset + 0.0017 * WOBBLE[n % WOBBLE.len()];
            let shown = play_ahead(period, 2000, arrival, |_| 0.024);
            let tight = shown
                .iter()
                .map(|&(refresh, n)| refresh as f64 * period - arrival(n))
                .fold(f64::MAX, f64::min);
            assert!(
                tight >= period,
                "offset {offset}: a frame went up {tight} after it came"
            );
        }
    }

    #[test]
    fn after_30_fps_the_buffer_comes_back_at_60_fps() {
        let period = 1.0 / 60.0;
        // A loading screen at 30 fps, then play at 60.
        let arrival = |n: usize| {
            if n < 300 {
                n as f64 / 30.0 + 0.004
            } else {
                10.0 + (n - 300) as f64 / 60.0 + 0.004 + 0.0017 * WOBBLE[n % WOBBLE.len()]
            }
        };
        let shown = play_ahead(period, 1500, arrival, |_| 0.024);
        let late: Vec<_> = shown
            .iter()
            .filter(|&&(_, n)| n > 400)
            .map(|&(refresh, n)| refresh as f64 * period - arrival(n))
            .filter(|&latency| latency < period)
            .take(3)
            .collect();
        assert!(
            late.is_empty(),
            "frames with less than a refresh of buffer: {late:?}"
        );
    }

    #[test]
    fn a_frame_the_game_skipped_costs_one_refresh_and_no_more() {
        // Game frames 150, 250 and 251 of every 300 never come: each may leave a refresh empty,
        // never more.
        let kept: Vec<usize> = (0..3000)
            .filter(|k| ![150, 250, 251].contains(&(k % 300)))
            .collect();
        for ahead in [0.007, 0.012, 0.02] {
            for tenth in 0..20 {
                let offset = f64::from(tenth) / 20.0 / 60.0;
                let shown = play_ahead(
                    1.0 / 60.0,
                    kept.len(),
                    |i| kept[i] as f64 / 60.0 + offset + 0.0017 * WOBBLE[kept[i] % WOBBLE.len()],
                    |_| ahead,
                );
                // The 1% low counts the time screens are held: refreshes left empty add up.
                let (first, last) = (shown[0], shown[shown.len() - 1]);
                let empty = last.0 - first.0 - (last.1 - first.1) as i64;
                let skipped = (kept[last.1] - kept[first.1] - (last.1 - first.1)) as i64;
                assert!(
                    steady_frames(&shown),
                    "ahead {ahead} offset {offset}: a frame lost"
                );
                assert!(
                    empty <= skipped,
                    "ahead {ahead} offset {offset}: {empty} empty, {skipped} skipped"
                );
            }
        }
    }

    #[test]
    fn frames_arriving_around_a_far_ahead_notice_keep_their_refresh() {
        // Refreshes announced about 1.5 refreshes ahead, frames landing within a millisecond of
        // the announcements, either side.
        let jitter = [
            0.0, 0.0006, -0.0004, 0.0009, -0.0008, 0.0003, -0.0001, 0.0007,
        ];
        for tenth in 0..20 {
            let lead = 0.024 + 0.0002 * f64::from(tenth);
            let shown = play_ahead(
                1.0 / 60.0,
                3000,
                |n| (n as f64 + 2.0) / 60.0 - lead + jitter[n % jitter.len()],
                |r| lead + 0.0005 * jitter[r as usize % jitter.len()] / 0.0009,
            );
            assert!(steady(&shown, 1), "lead {lead}: {:?}", &shown[..20]);
        }
    }

    #[test]
    fn a_guest_twice_as_fast_as_the_display_shows_fresh_frames_at_an_even_pace() {
        let period = 1.0 / 60.0;
        for tenth in 0..20 {
            let offset = f64::from(tenth) / 20.0 / 120.0;
            let arrival = |n: usize| n as f64 / 120.0 + offset + 0.0008 * WOBBLE[n % WOBBLE.len()];
            let shown = play_ahead(period, 4000, arrival, |_| 0.024);
            let one_a_refresh = shown.windows(2).all(|w| w[1].0 - w[0].0 == 1);
            let uneven = shown.windows(2).filter(|w| w[1].1 - w[0].1 != 2).count();
            let oldest = shown
                .iter()
                .map(|&(refresh, n)| refresh as f64 * period - arrival(n))
                .fold(0.0, f64::max);
            assert!(one_a_refresh && uneven == 0, "offset {offset}: {uneven}");
            assert!(oldest < 2.5 * period, "offset {offset}: {oldest}");
        }
    }

    #[test]
    fn single_pictures_go_up_without_waiting_for_a_rhythm() {
        // Taps in a menu: each gives a picture or two, a tenth of a second or so apart.
        const GAPS: [f64; 8] = [0.117, 0.048, 0.100, 0.066, 0.110, 0.083, 0.125, 0.091];
        let mut at = 0.0;
        let arrivals: Vec<f64> = (0..400)
            .map(|n| {
                at += GAPS[n % GAPS.len()];
                at
            })
            .collect();
        for period in [1.0 / 60.0, 1.0 / 120.0] {
            let slowest = play(period, arrivals.len(), |n| arrivals[n])
                .iter()
                .map(|&(refresh, n)| refresh as f64 * period - arrivals[n])
                .fold(0.0, f64::max);
            // The next refresh, or the one after if there is no time left to draw for it.
            assert!(slowest <= 2.0 * period, "{slowest} at {period}");
        }
    }

    #[test]
    fn after_a_stall_frames_go_back_to_one_per_refresh() {
        let shown = play(1.0 / 60.0, 600, |n| {
            n as f64 / 60.0 + 0.004 + if n >= 300 { 0.05 } else { 0.0 }
        });
        let after: Vec<_> = shown.into_iter().filter(|&(_, n)| n >= 330).collect();
        assert!(steady(&after, 1), "{after:?}");
    }
}
