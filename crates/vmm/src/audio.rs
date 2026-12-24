//! The host's sound output, and its microphone.
//!
//! The guest's sound card hands its sound to a `Speaker`. The first time there is any, the speaker
//! opens the host's default output; from then on it feeds a small ring of samples that the host's
//! audio thread drains. The ring being full is what makes the guest wait, so the guest plays at the
//! pace of the host's real sound hardware. While the output will not open, the sound is dropped at
//! that pace and the output is tried again now and then, on a thread of its own.
//!
//! A `Microphone` is the other way round, and only exists if the user turned it on: the host's
//! default input is open only while the guest records, is always opened on a thread of its own (the
//! host may ask the user first), and the guest hears silence until it is there. What it hears is
//! kept only in the ring on its way to the guest.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use devices::virtio::snd::{
    AudioSink, AudioSource, CHANNELS, Format, SAMPLE_RATE, Silence, playing_time,
};

use crate::config::{
    AUDIO_REOPEN_INTERVAL, AUDIO_RING_FRAMES, AUDIO_RING_LOW, AUDIO_RING_POLL, AUDIO_STALL_MARGIN,
    MIC_BACKLOG, MIC_RING,
};
use crate::copy;
use crate::pause::PAUSE;

const BYTES_PER_SAMPLE: usize = 2;
/// One past the largest sample value, for scaling samples to the range -1.0 to 1.0.
const SAMPLE_SCALE: f32 = 32_768.0;

/// The thread that owns the host output, and the flag that tells it to let go. Dropped with the
/// last `Speaker`, it stops the stream: a stopped machine must not leave silence playing on the
/// host until the process exits.
struct Owned {
    failed: Arc<AtomicBool>,
    owner: thread::Thread,
}

impl Drop for Owned {
    fn drop(&mut self) {
        self.failed.store(true, Ordering::SeqCst);
        // The owner may already be parked; the unpark token covers it either way.
        self.owner.unpark();
    }
}

enum Output {
    /// No sound has been played yet.
    Unopened,
    /// Fed through the ring; the flag is set once the output fails (its device went away), and the
    /// next sound opens the output afresh.
    Open(rtrb::Producer<i16>, Arc<Owned>),
    /// The host has no usable sound output; the sound is dropped at the pace it would have played.
    Silent {
        silence: Silence,
        retry_at: Instant,
        /// Where the answer of a try under way arrives.
        trying: Option<mpsc::Receiver<Opened>>,
    },
}

/// An output just opened: the feeding end of its ring and its thread; or why there is none.
type Opened = Result<(rtrb::Producer<i16>, Arc<Owned>), String>;
/// Opens an output (`start`, but for tests).
type Opener = fn() -> Opened;

/// Where the guest's sound goes on this host. Cheap to clone; every clone feeds the same output.
#[derive(Clone)]
pub struct Speaker(Arc<Mutex<Output>>, Opener);

impl Default for Speaker {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Output::Unopened)), start)
    }
}

/// Opens the host's default output for stereo sound at the guest's rate, fed from `samples`. On a
/// stream error, sets `failed` and wakes `owner`, the thread holding the stream.
fn open(
    mut samples: rtrb::Consumer<i16>,
    failed: Arc<AtomicBool>,
    owner: thread::Thread,
) -> Result<cpal::Stream, String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or(copy::AUDIO_NO_DEVICE)?;
    let config = cpal::StreamConfig {
        channels: CHANNELS.into(),
        sample_rate: SAMPLE_RATE,
        buffer_size: cpal::BufferSize::Default,
    };
    let fill = move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
        for slot in out {
            // A ring that has run dry plays as silence, not as a stall.
            *slot = samples
                .pop()
                .map_or(0.0, |sample| f32::from(sample) / SAMPLE_SCALE);
        }
    };
    let stream = device
        .build_output_stream(config, fill, on_error(failed, owner), None)
        .map_err(|err| err.to_string())?;
    stream.play().map_err(|err| err.to_string())?;
    Ok(stream)
}

fn on_error(
    failed: Arc<AtomicBool>,
    owner: thread::Thread,
) -> impl FnMut(cpal::Error) + Send + 'static {
    move |err: cpal::Error| {
        log::warn!("{}", copy::audio_failed(&err));
        // Only a device that is gone is opened again; an underrun or a route the stream followed
        // by itself leaves it running.
        let gone = matches!(
            err.kind(),
            cpal::ErrorKind::DeviceNotAvailable
                | cpal::ErrorKind::StreamInvalidated
                | cpal::ErrorKind::HostUnavailable
        );
        if gone {
            failed.store(true, Ordering::SeqCst);
            owner.unpark();
        }
    }
}

/// Starts the thread that owns the host's output stream and returns the feeding end of its ring.
fn start() -> Opened {
    let (feed, drain) = rtrb::RingBuffer::new(AUDIO_RING_FRAMES * usize::from(CHANNELS));
    let owned = own(copy::AUDIO_THREAD, move |failed, owner| {
        open(drain, failed, owner)
    })?;
    Ok((feed, owned))
}

/// Starts a thread that opens a stream and holds it (a stream cannot change threads).
fn own(
    name: &str,
    open: impl FnOnce(Arc<AtomicBool>, thread::Thread) -> Result<cpal::Stream, String> + Send + 'static,
) -> Result<Arc<Owned>, String> {
    let failed = Arc::new(AtomicBool::new(false));
    let (opened, result) = mpsc::channel::<Result<thread::Thread, String>>();
    let own = {
        let failed = Arc::clone(&failed);
        move || match open(Arc::clone(&failed), thread::current()) {
            Ok(stream) => {
                let _ = opened.send(Ok(thread::current()));
                // The stream runs for as long as it exists: until it fails, or the last holder
                // of its `Owned` lets it go. It is stopped while the guest is paused, which also
                // closes the microphone.
                PAUSE.watch();
                let mut playing = true;
                while !failed.load(Ordering::SeqCst) {
                    if PAUSE.paused() == playing {
                        playing = !playing;
                        let done = if playing {
                            stream.play().map_err(|err| err.to_string())
                        } else {
                            stream.pause().map_err(|err| err.to_string())
                        };
                        if let Err(why) = done {
                            log::warn!("{}", copy::audio_failed(&why));
                        }
                    }
                    thread::park();
                }
                PAUSE.unwatch();
                drop(stream);
            }
            Err(why) => {
                let _ = opened.send(Err(why));
            }
        }
    };
    thread::Builder::new()
        .name(name.into())
        .spawn(own)
        .map_err(|err| err.to_string())?;
    let owner = result.recv().map_err(|err| err.to_string())??;
    Ok(Arc::new(Owned { failed, owner }))
}

/// Puts `frames` into the ring, waiting for room. If the ring does not drain (the output has gone
/// away), what is left is dropped once the sound would have been over anyway.
fn feed(ring: &mut rtrb::Producer<i16>, frames: &[u8]) {
    let lasts = playing_time(frames);
    let give_up = Instant::now() + lasts + AUDIO_STALL_MARGIN;
    let (samples, _) = frames.as_chunks::<BYTES_PER_SAMPLE>();
    for sample in samples {
        let sample = i16::from_le_bytes(*sample);
        while ring.push(sample).is_err() {
            if Instant::now() >= give_up {
                return;
            }
            thread::sleep(AUDIO_RING_POLL);
        }
    }
}

/// Fills `ring` with silence up to `AUDIO_RING_LOW`.
fn top_up(ring: &mut rtrb::Producer<i16>) {
    let held = |ring: &rtrb::Producer<i16>| ring.buffer().capacity() - ring.slots();
    while held(ring) < AUDIO_RING_LOW * usize::from(CHANNELS) && ring.push(0).is_ok() {}
}

/// Calls `opener` on a thread of its own: opening can take long, and the guest's sound must not
/// wait for it. An output nobody is left to take is dropped, which stops it.
fn try_again<T: Send + 'static>(
    opener: impl FnOnce() -> T + Send + 'static,
) -> Option<mpsc::Receiver<T>> {
    let (answer, trying) = mpsc::channel();
    thread::Builder::new()
        .name(copy::AUDIO_OPENING_THREAD.into())
        .spawn(move || {
            let _ = answer.send(opener());
        })
        .ok()
        .map(|_| trying)
}

fn silent(silence: Silence) -> Output {
    Output::Silent {
        silence,
        retry_at: Instant::now() + AUDIO_REOPEN_INTERVAL,
        trying: None,
    }
}

fn opened((ring, owned): (rtrb::Producer<i16>, Arc<Owned>)) -> Output {
    log::info!("{}", copy::AUDIO_OPENED);
    Output::Open(ring, owned)
}

/// A sink that takes nothing while the guest is paused. Taken then, the guest's whole buffer would
/// come back while it stands still, and its driver stops for good (`CATCH_UP` in
/// `devices::virtio::snd`).
pub struct Pausing<T: ?Sized>(pub Box<T>);

impl AudioSink for Pausing<dyn AudioSink> {
    fn start(&mut self) {
        self.0.start();
    }

    fn play(&mut self, frames: &[u8]) {
        PAUSE.wait();
        self.0.play(frames);
        // Paused meanwhile: these are not handed back either.
        PAUSE.wait();
    }
}

/// A microphone gives nothing while the guest is paused either: its recording buffers would all
/// come back full at once when it goes on, which Android takes as lost sound.
impl AudioSource for Pausing<dyn AudioSource> {
    fn start(&mut self, format: Format) {
        self.0.start(format);
    }

    fn stop(&mut self) {
        self.0.stop();
    }

    fn read(&mut self, frames: &mut [u8]) {
        PAUSE.wait();
        self.0.read(frames);
        PAUSE.wait();
    }
}

impl AudioSink for Speaker {
    fn start(&mut self) {
        match &mut *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            Output::Open(ring, _) => top_up(ring),
            Output::Silent { silence, .. } => silence.start(),
            Output::Unopened => {}
        }
    }

    fn play(&mut self, frames: &[u8]) {
        let mut output = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(&*output, Output::Open(_, owned) if owned.failed.load(Ordering::SeqCst)) {
            *output = Output::Unopened;
        }
        if matches!(*output, Output::Unopened) {
            *output = match (self.1)() {
                Ok(open) => opened(open),
                Err(why) => {
                    log::warn!("{}", copy::audio_failed(&why));
                    silent(Silence::default())
                }
            };
        }
        if let Output::Silent {
            silence,
            retry_at,
            trying,
        } = &mut *output
        {
            match trying.as_ref().map(mpsc::Receiver::try_recv) {
                Some(Ok(Ok(open))) => *output = opened(open),
                // Not said again: the first failure was.
                Some(Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected)) => {
                    *output = silent(std::mem::take(silence));
                }
                Some(Err(mpsc::TryRecvError::Empty)) => {}
                None if Instant::now() >= *retry_at => *trying = try_again(self.1),
                None => {}
            }
        }
        match &mut *output {
            Output::Open(ring, _) => {
                if ring.slots() == ring.buffer().capacity() {
                    top_up(ring);
                }
                feed(ring, frames);
            }
            Output::Silent { silence, .. } => silence.play(frames),
            Output::Unopened => {}
        }
    }
}

/// Turns the host's microphone frames into the guest's: its rate (by straight lines between
/// samples) and its channel count.
struct Convert {
    /// Host frames per guest frame.
    step: f64,
    /// Where the next guest frame lies between `last` and the frame after it.
    at: f64,
    last: [f32; 2],
    mono: bool,
}

impl Convert {
    fn new(host_rate: u32, guest: Format) -> Self {
        Self {
            step: f64::from(host_rate) / f64::from(guest.rate),
            at: 0.0,
            last: [0.0; 2],
            mono: guest.channels == 1,
        }
    }

    // shortcut: no low-pass filter before going down in rate, so high sounds alias; add one if
    // voices sound harsh at 8 or 16 kHz.
    fn push(&mut self, next: [f32; 2], out: &mut rtrb::Producer<i16>) {
        while self.at < 1.0 {
            let at = self.at as f32;
            let [left, right] =
                [0, 1].map(|side| self.last[side] + (next[side] - self.last[side]) * at);
            let sample = |value: f32| (value * SAMPLE_SCALE) as i16;
            // Whole frames only; a full ring drops the newest.
            if self.mono {
                let _ = out.push(sample((left + right) / 2.0));
            } else if out.slots() >= 2 {
                let _ = out.push(sample(left));
                let _ = out.push(sample(right));
            }
            self.at += self.step;
        }
        self.at -= 1.0;
        self.last = next;
    }
}

/// An input just opened: the draining end of its ring, in the guest's format, and its thread.
type Listening = Result<(rtrb::Consumer<i16>, Arc<Owned>), String>;
/// Opens an input (`listen`, but for tests: nothing else may touch a real microphone). The flag
/// goes false when the guest stops recording: an input not yet started then must never be.
type MicOpener = fn(Format, Arc<AtomicBool>) -> Listening;

/// How many samples of `format` last `time`.
fn samples_in(format: Format, time: Duration) -> usize {
    (time.as_millis() as usize * format.rate as usize / 1000) * usize::from(format.channels)
}

fn input_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut convert: Convert,
    mut ring: rtrb::Producer<i16>,
    failed: Arc<AtomicBool>,
    owner: thread::Thread,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let take = move |heard: &[T], _: &cpal::InputCallbackInfo| {
        for frame in heard.chunks_exact(channels) {
            let left = f32::from_sample(frame[0]);
            let right = frame.get(1).map_or(left, |&right| f32::from_sample(right));
            convert.push([left, right], &mut ring);
        }
    };
    device
        .build_input_stream(config, take, on_error(failed, owner), None)
        .map_err(|err| err.to_string())
}

/// Opens the host's default input as the host has it, and converts to `format`.
fn listen(format: Format, wanted: Arc<AtomicBool>) -> Listening {
    let (ring, drain) = rtrb::RingBuffer::new(samples_in(format, MIC_RING));
    let owned = own(copy::MIC_THREAD, move |failed, owner| {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or(copy::MIC_NO_DEVICE)?;
        let supported = device
            .default_input_config()
            .map_err(|err| err.to_string())?;
        let config = supported.config();
        let convert = Convert::new(config.sample_rate, format);
        let build = match supported.sample_format() {
            cpal::SampleFormat::F32 => input_stream::<f32>,
            cpal::SampleFormat::I32 => input_stream::<i32>,
            cpal::SampleFormat::I16 => input_stream::<i16>,
            cpal::SampleFormat::U16 => input_stream::<u16>,
            other => return Err(copy::mic_format(&other)),
        };
        let stream = build(&device, config, convert, ring, failed, owner)?;
        // Opening can take as long as the permission question; the guest may be gone by now.
        if !wanted.load(Ordering::SeqCst) {
            return Err(String::new());
        }
        stream.play().map_err(|err| err.to_string())?;
        Ok(stream)
    })?;
    Ok((drain, owned))
}

#[derive(Default)]
enum Input {
    /// The guest is not recording.
    #[default]
    Closed,
    /// An opening that was given up is still under way; the next one starts when it is over.
    Waiting,
    Opening(mpsc::Receiver<Listening>),
    Open(rtrb::Consumer<i16>, Arc<Owned>),
    /// It would not open; the guest hears silence until the next try.
    Refused(Instant),
}

/// The host's microphone, as the guest's recordings see it.
pub struct Microphone {
    input: Input,
    format: Format,
    opener: MicOpener,
    /// The latest opening's flag, false once the guest stopped recording.
    wanted: Arc<AtomicBool>,
    /// Alive while an opening is under way: there is never more than one.
    opening: Weak<()>,
    /// Whether this recording's failure to open has been logged.
    complained: bool,
}

impl Default for Microphone {
    fn default() -> Self {
        Self {
            input: Input::Closed,
            format: Format::default(),
            opener: listen,
            wanted: Arc::default(),
            opening: Weak::new(),
            complained: false,
        }
    }
}

impl Microphone {
    fn open(&mut self) {
        if self.opening.strong_count() > 0 {
            self.input = Input::Waiting;
            return;
        }
        let (opener, format) = (self.opener, self.format);
        let under_way = Arc::new(());
        self.opening = Arc::downgrade(&under_way);
        self.wanted = Arc::new(AtomicBool::new(true));
        let wanted = Arc::clone(&self.wanted);
        self.input = match try_again(move || {
            let _under_way = under_way;
            opener(format, wanted)
        }) {
            Some(opening) => Input::Opening(opening),
            None => Input::Refused(Instant::now() + AUDIO_REOPEN_INTERVAL),
        };
    }

    /// Takes in the answer of an opening under way, and starts another when one is due.
    fn look(&mut self) {
        match &self.input {
            Input::Opening(opening) => match opening.try_recv() {
                Ok(Ok((ring, owned))) => {
                    log::info!("{}", copy::MIC_OPENED);
                    self.input = Input::Open(ring, owned);
                }
                Ok(Err(why)) => {
                    if !std::mem::replace(&mut self.complained, true) {
                        log::warn!("{}", copy::mic_failed(&why));
                    }
                    self.input = Input::Refused(Instant::now() + AUDIO_REOPEN_INTERVAL);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.input = Input::Refused(Instant::now() + AUDIO_REOPEN_INTERVAL);
                }
                Err(mpsc::TryRecvError::Empty) => {}
            },
            Input::Open(_, owned) if owned.failed.load(Ordering::SeqCst) => self.open(),
            Input::Refused(retry_at) if Instant::now() >= *retry_at => self.open(),
            Input::Waiting => self.open(),
            Input::Closed | Input::Open(..) | Input::Refused(_) => {}
        }
    }
}

impl AudioSource for Microphone {
    fn start(&mut self, format: Format) {
        self.format = format;
        self.complained = false;
        self.open();
    }

    fn stop(&mut self) {
        // Lets go of the stream, or of the answer of an opening, which then closes itself; one
        // not yet started is told not to.
        self.wanted.store(false, Ordering::SeqCst);
        self.input = Input::Closed;
    }

    fn read(&mut self, frames: &mut [u8]) {
        self.look();
        frames.fill(0);
        let Input::Open(ring, _) = &mut self.input else {
            return;
        };
        let channels = usize::from(self.format.channels);
        let wanted = frames.len() / BYTES_PER_SAMPLE;
        // A guest that takes sound more slowly than it arrives hears the newest, not ever older.
        let excess = ring
            .slots()
            .saturating_sub(wanted + samples_in(self.format, MIC_BACKLOG));
        for _ in 0..excess - excess % channels {
            let _ = ring.pop();
        }
        let ready = ring.slots().min(wanted);
        let (slots, _) = frames.as_chunks_mut::<BYTES_PER_SAMPLE>();
        for slot in &mut slots[..ready - ready % channels] {
            *slot = ring.pop().unwrap_or(0).to_le_bytes();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use super::*;

    fn frames(samples: &[i16]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    #[test]
    fn samples_reach_the_ring_in_order_and_a_stray_byte_is_ignored() {
        let (mut feed_end, mut drain) = rtrb::RingBuffer::new(8);
        let mut sound = frames(&[1, -2, 300, -32768]);
        sound.push(0x7f);
        feed(&mut feed_end, &sound);
        let heard: Vec<i16> = std::iter::from_fn(|| drain.pop().ok()).collect();
        assert_eq!(heard, [1, -2, 300, -32768]);
    }

    #[test]
    fn sound_that_starts_finds_some_silence_ahead_of_it_and_never_more_than_that() {
        let (mut feed, drain) = rtrb::RingBuffer::new(AUDIO_RING_FRAMES * usize::from(CHANNELS));
        let low = AUDIO_RING_LOW * usize::from(CHANNELS);
        top_up(&mut feed);
        assert_eq!(drain.slots(), low);
        feed.push(1).unwrap();
        top_up(&mut feed);
        assert_eq!(drain.slots(), low + 1);
    }

    #[test]
    fn a_ring_that_never_drains_costs_about_the_sounds_length_then_drops_it() {
        let (mut feed_end, _drain) = rtrb::RingBuffer::new(2);
        let before = Instant::now();
        feed(&mut feed_end, &frames(&[1, 2, 3, 4, 5, 6]));
        let took = before.elapsed();
        assert!(took >= AUDIO_STALL_MARGIN, "{took:?}");
        assert!(took < AUDIO_STALL_MARGIN * 4, "{took:?}");
    }

    #[test]
    fn a_speaker_nobody_plays_through_opens_nothing() {
        let speaker = Speaker::default();
        assert!(matches!(*speaker.0.lock().unwrap(), Output::Unopened));
    }

    const MONO_16K: Format = Format {
        rate: 16_000,
        channels: 1,
    };

    #[test]
    fn the_microphones_sound_is_brought_to_the_guests_rate_and_channels() {
        let heard = |guest: Format, host_rate: u32| {
            let (mut ring, mut drain) = rtrb::RingBuffer::new(1 << 16);
            let mut convert = Convert::new(host_rate, guest);
            for _ in 0..4800 {
                convert.push([0.5, -0.25], &mut ring);
            }
            std::iter::from_fn(|| drain.pop().ok()).collect::<Vec<_>>()
        };
        // A tenth of a second stays a tenth of a second; mono mixes the two sides.
        let mono = heard(MONO_16K, 48_000);
        assert_eq!(mono.len(), 1600);
        assert_eq!(mono[1..], [4096; 1599]);
        let up = heard(Format::default(), 24_000);
        assert_eq!(up.len(), 4800 * 2 * 2);
        assert_eq!(up[up.len() - 2..], [16_384, -8192]);
    }

    /// A stand-in for the host's microphone: slow to open, then a ring that is already filled.
    fn fake_microphone(format: Format, _: Arc<AtomicBool>) -> Listening {
        thread::sleep(Duration::from_millis(100));
        let (mut ring, drain) = rtrb::RingBuffer::new(samples_in(format, MIC_RING));
        let mut value = 0;
        while ring.push(value).is_ok() {
            value += 1;
        }
        std::mem::forget(ring);
        let owned = Owned {
            failed: Arc::default(),
            owner: thread::current(),
        };
        Ok((drain, Arc::new(owned)))
    }

    #[test]
    fn the_microphone_is_silent_until_open_never_waits_and_is_let_go_on_stop() {
        let mut microphone = Microphone {
            opener: fake_microphone,
            ..Microphone::default()
        };
        assert!(matches!(microphone.input, Input::Closed));
        let mut frames = [0xff; 640];
        microphone.read(&mut frames);
        assert!(matches!(microphone.input, Input::Closed), "opened unasked");

        microphone.start(MONO_16K);
        let before = Instant::now();
        microphone.read(&mut frames);
        assert!(before.elapsed() < Duration::from_millis(50), "waited");
        assert_eq!(frames, [0; 640]);
        while !matches!(microphone.input, Input::Open(..)) {
            assert!(before.elapsed() < Duration::from_secs(5), "never opened");
            thread::sleep(Duration::from_millis(5));
            microphone.read(&mut frames);
        }
        // The full ring's old sound was skipped: what is left to hear is the backlog, at most.
        let Input::Open(ring, _) = &microphone.input else {
            unreachable!()
        };
        assert_eq!(ring.slots(), samples_in(MONO_16K, MIC_BACKLOG));
        let first = i16::from_le_bytes([frames[0], frames[1]]);
        let skipped = samples_in(MONO_16K, MIC_RING - MIC_BACKLOG) - frames.len() / 2;
        assert_eq!(first as usize, skipped);
        microphone.stop();
        assert!(matches!(microphone.input, Input::Closed));
    }

    #[test]
    fn a_microphone_that_would_not_open_is_silence_and_is_tried_again_later() {
        let mut microphone = Microphone {
            opener: |_, _| Err("refused".to_owned()),
            ..Microphone::default()
        };
        microphone.start(MONO_16K);
        let began = Instant::now();
        let mut frames = [0xff; 64];
        while !matches!(microphone.input, Input::Refused(_)) {
            assert!(began.elapsed() < Duration::from_secs(5));
            microphone.read(&mut frames);
        }
        assert_eq!(frames, [0; 64]);
        microphone.read(&mut frames);
        assert!(matches!(microphone.input, Input::Refused(_)), "hurried");
    }

    #[test]
    fn a_microphone_still_opening_when_the_guest_stops_is_never_started_and_is_the_only_one() {
        static OPENINGS: AtomicUsize = AtomicUsize::new(0);
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        static ANSWERED: AtomicBool = AtomicBool::new(false);
        /// Waits as for the permission question, then does what `listen` does with the flag.
        fn slow(format: Format, wanted: Arc<AtomicBool>) -> Listening {
            OPENINGS.fetch_add(1, Ordering::SeqCst);
            while !ANSWERED.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            if !wanted.load(Ordering::SeqCst) {
                return Err(String::new());
            }
            STARTED.fetch_add(1, Ordering::SeqCst);
            fake_microphone(format, wanted)
        }
        let mut microphone = Microphone {
            opener: slow,
            ..Microphone::default()
        };
        let mut frames = [0; 64];
        for _ in 0..3 {
            microphone.start(MONO_16K);
            microphone.read(&mut frames);
            microphone.stop();
        }
        ANSWERED.store(true, Ordering::SeqCst);
        let began = Instant::now();
        while microphone.opening.strong_count() > 0 {
            assert!(began.elapsed() < Duration::from_secs(5));
            thread::yield_now();
        }
        assert_eq!(OPENINGS.load(Ordering::SeqCst), 1);
        assert_eq!(STARTED.load(Ordering::SeqCst), 0);
        microphone.start(MONO_16K);
        while !matches!(microphone.input, Input::Open(..)) {
            assert!(began.elapsed() < Duration::from_secs(5), "never opened");
            microphone.read(&mut frames);
        }
        assert_eq!(STARTED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_output_that_would_not_open_is_tried_again_without_hurrying_the_sound() {
        static TRIES: AtomicUsize = AtomicUsize::new(0);
        /// Far longer than a period, so that a wait for it would show.
        const SLOW: Duration = Duration::from_millis(500);
        fn opener() -> Opened {
            // The first open and the first retry fail.
            if TRIES.fetch_add(1, Ordering::SeqCst) < 2 {
                return Err("no output".to_owned());
            }
            thread::sleep(SLOW);
            let (feed, drain) = rtrb::RingBuffer::new(1 << 16);
            std::mem::forget(drain);
            let owned = Owned {
                failed: Arc::default(),
                owner: thread::current(),
            };
            Ok((feed, Arc::new(owned)))
        }
        let mut speaker = Speaker(Arc::new(Mutex::new(Output::Unopened)), opener);
        // 10 ms of sound.
        let sound = frames(&[0; 960]);
        let lasts = playing_time(&sound);
        let mut play = || {
            let before = Instant::now();
            speaker.play(&sound);
            before.elapsed()
        };
        let first = Instant::now();
        let mut played = 0;
        // Not tried again before its time.
        while first.elapsed() < AUDIO_REOPEN_INTERVAL / 2 {
            assert!(play() < SLOW / 2);
            played += 1;
        }
        assert_eq!(TRIES.load(Ordering::SeqCst), 1);
        assert!(first.elapsed() >= lasts * (played - 1), "sound was hurried");
        // A retry that fails leaves the next one an interval away, not a period.
        let waiting = || match &*speaker.0.lock().unwrap() {
            Output::Silent { trying, .. } => trying.is_some(),
            _ => false,
        };
        while TRIES.load(Ordering::SeqCst) < 2 || waiting() {
            assert!(first.elapsed() < AUDIO_REOPEN_INTERVAL * 2, "not tried");
            speaker.clone().play(&sound);
        }
        for _ in 0..10 {
            speaker.clone().play(&sound);
        }
        assert_eq!(TRIES.load(Ordering::SeqCst), 2);
        let open = || matches!(*speaker.0.lock().unwrap(), Output::Open(..));
        while !open() {
            assert!(first.elapsed() < AUDIO_REOPEN_INTERVAL * 3, "never opened");
            let before = Instant::now();
            speaker.clone().play(&sound);
            assert!(before.elapsed() < SLOW / 2, "waited for the opener");
        }
        assert_eq!(TRIES.load(Ordering::SeqCst), 3);
    }
}
