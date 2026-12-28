//! virtio-snd with one playback stream (stereo, 16-bit, 48 kHz) and, if asked for, one capture
//! stream (the microphone): 16-bit, mono or stereo, at the usual rates from 8 to 48 kHz.
//!
//! The guest sends its sound a period at a time and waits for each period to come back before it
//! counts it as played. The device hands a period back only once the host's sound output has taken
//! it, so the guest keeps time with what is actually heard.

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use virtio_bindings::virtio_ids::VIRTIO_ID_SOUND;
use virtio_queue::{DescriptorChain, Queue, QueueT};
use vm_memory::GuestMemoryMmap;

use super::{Activate, DeviceError, VirtioDevice, VirtioInterrupt};
use crate::copy;

/// Frames per second of the stream, and bytes in a frame (two channels of two bytes).
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u8 = 2;
pub const BYTES_PER_FRAME: usize = 4;

// Request codes, as the specification numbers them.
const R_JACK_INFO: u32 = 1;
const R_PCM_INFO: u32 = 0x0100;
const R_PCM_SET_PARAMS: u32 = 0x0101;
const R_PCM_PREPARE: u32 = 0x0102;
const R_PCM_RELEASE: u32 = 0x0103;
const R_PCM_START: u32 = 0x0104;
const R_PCM_STOP: u32 = 0x0105;
const R_CHMAP_INFO: u32 = 0x0200;
const S_OK: u32 = 0x8000;
const S_BAD_MSG: u32 = 0x8001;
const S_NOT_SUPP: u32 = 0x8002;

/// Bit numbers of the one sample format and rate the stream has, in the bitmaps of a stream's
/// description, and their values in a "set parameters" request.
const FORMAT_S16: u8 = 5;
const RATE_48000: u8 = 7;
/// The rates the capture stream has, at the specification's numbers for them. Android opens the
/// microphone at the rate an app asks for, and a rate that is missing here never records.
const CAPTURE_RATES: [(u8, u32); 7] = [
    (1, 8_000),
    (2, 11_025),
    (3, 16_000),
    (4, 22_050),
    (5, 32_000),
    (6, 44_100),
    (RATE_48000, SAMPLE_RATE),
];
const DIRECTION_OUTPUT: u8 = 0;
const DIRECTION_INPUT: u8 = 1;
const CHANNEL_FRONT_LEFT: u8 = 3;
const CHANNEL_FRONT_RIGHT: u8 = 4;

/// A stream's description: function group (u32), features (u32), formats (u64), rates (u64),
/// direction, fewest and most channels, padding.
const PCM_INFO_LEN: usize = 32;
/// A channel map's description: function group (u32), direction, channel count, 18 positions.
const CHMAP_INFO_LEN: usize = 24;
const CHMAP_POSITIONS_AT: usize = 6;
/// The longest request: "set parameters".
const REQUEST_MAX: usize = 24;
/// A playback buffer ends with a status the device fills in: a result (u32) and a latency (u32).
const XFER_STATUS_LEN: usize = 8;
/// How far a recording may fall behind and still catch up, rather than count it as a pause and
/// start its clock again: a few periods' worth.
const SILENCE_PAUSE: Duration = Duration::from_millis(100);
/// The same for sound nobody hears. Less than a period: made up at the guest's cost, more than that
/// empties its buffer (four periods) faster than Android fills it, and each dropout led to the next.
const SILENCE_BEHIND: Duration = Duration::from_millis(20);
/// The longest wait for the guest to take a buffer handed back before the next one is, and how
/// often that is looked at. Without it a guest held up for a whole buffer's length finds all of it
/// handed back, and stops for good (see `CATCH_UP`).
const TAKEN_WAIT: Duration = Duration::from_millis(200);
const TAKEN_POLL: Duration = Duration::from_millis(1);
/// The shortest wait between handing back two buffers when behind, as a divisor of the buffer's
/// length: two makes up lost time at twice the pace. Handed back all at once, they move the
/// guest's place in its buffer by exactly one whole buffer, which its driver reads as not having
/// moved: it then waits for good, and the sound is gone until the stream is opened again.
const CATCH_UP: u32 = 2;
/// How long a capture buffer with no room for sound is held: handed straight back, a guest that
/// keeps queueing them would spin the recording thread.
const CAPTURE_EMPTY_WAIT: Duration = Duration::from_millis(10);
/// The most sound taken from one playback buffer: more than a second of it.
const PERIOD_MAX: usize = 256 << 10;

/// Playback streams; a device with a microphone has a capture stream after them.
const STREAMS: u32 = 1;
const MIC_STREAM: u32 = STREAMS;
const CHMAPS: u32 = 1;
/// Configuration space: number of jacks, streams and channel maps (u32 each).
const CONFIG_LEN: usize = 12;
const QUEUE_SIZES: [u16; 4] = [64, 64, 64, 64];
const CONTROL_QUEUE: usize = 0;
const TX_QUEUE: usize = 2;
const RX_QUEUE: usize = 3;

/// Where the guest's sound goes.
pub trait AudioSink: Send {
    /// The guest starts its sound, for the first time or after a dropout. It has filled its buffer
    /// and goes on filling it no faster than the sound lasts, so what follows must not be taken
    /// faster either to make up for the time before.
    fn start(&mut self);
    /// Plays stereo 16-bit little-endian frames at `SAMPLE_RATE`. Returns once the sink has taken
    /// them, which should take about as long as they last: that wait is what paces the guest.
    fn play(&mut self, frames: &[u8]);
}

/// The sound a recording is made of: 16-bit little-endian frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub rate: u32,
    pub channels: u8,
}

impl Format {
    pub fn bytes_per_frame(self) -> usize {
        usize::from(self.channels) * size_of::<i16>()
    }
}

impl Default for Format {
    fn default() -> Self {
        Self {
            rate: SAMPLE_RATE,
            channels: CHANNELS,
        }
    }
}

/// Where the guest's recordings come from.
pub trait AudioSource: Send {
    /// The guest began recording. Must not wait for the source to be ready.
    fn start(&mut self, format: Format);
    /// The guest stopped recording: let the source go.
    fn stop(&mut self);
    /// Fills `frames` with sound in the format it was started with, without waiting: what the
    /// source does not have is silence.
    fn read(&mut self, frames: &mut [u8]);
}

/// A sink nobody hears, which still takes as long over the sound as playing it would.
pub struct Silence {
    /// When the sound taken so far will have finished.
    played_until: Instant,
}

impl Default for Silence {
    fn default() -> Self {
        Self {
            played_until: Instant::now(),
        }
    }
}

/// How long `frames` (stereo 16-bit samples at `SAMPLE_RATE`) take to play.
pub fn playing_time(frames: &[u8]) -> Duration {
    Duration::from_secs((frames.len() / BYTES_PER_FRAME) as u64) / SAMPLE_RATE
}

impl Silence {
    /// Takes sound that `lasts` this long, at `now`; returns how long to wait before the next.
    fn take(&mut self, now: Instant, lasts: Duration) -> Duration {
        // After a pause the clock starts again from now, not from where it stopped. Running a
        // little behind is not a pause: each sleep overshoots by a few milliseconds, and starting
        // from now every time added that to every period (21.3 ms periods took 24.6 ms, sound ran
        // 15% slow and Android dropped what did not fit). That is made up from the next sleep.
        if now > self.played_until + SILENCE_BEHIND {
            self.played_until = now;
        }
        self.played_until += lasts;
        self.played_until.saturating_duration_since(now)
    }
}

impl AudioSink for Silence {
    fn start(&mut self) {
        self.played_until = Instant::now();
    }

    fn play(&mut self, frames: &[u8]) {
        thread::sleep(self.take(Instant::now(), playing_time(frames)));
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    let mut raw = [0u8; 4];
    if let Some(found) = bytes.get(at..at + 4) {
        raw.copy_from_slice(found);
    }
    u32::from_le_bytes(raw)
}

/// The descriptions of `count` items starting at `start`, each made by `describe` and cut or padded
/// to the size the driver asked for. `None` if the driver asks for items the device does not have.
fn descriptions(
    request: &[u8],
    have: u32,
    full_len: usize,
    describe: impl Fn(u32) -> Vec<u8>,
) -> Option<Vec<u8>> {
    let (start, count, size) = (word(request, 4), word(request, 8), word(request, 12));
    if start.checked_add(count)? > have || size as usize > full_len {
        return None;
    }
    let mut all = Vec::new();
    for index in start..start + count {
        let mut one = describe(index);
        one.resize(size as usize, 0);
        all.extend(one);
    }
    Some(all)
}

fn pcm_info(stream: u32) -> Vec<u8> {
    let (direction, rates, fewest) = if stream == MIC_STREAM {
        let rates = CAPTURE_RATES
            .iter()
            .fold(0u64, |all, (bit, _)| all | 1 << bit);
        (DIRECTION_INPUT, rates, 1)
    } else {
        (DIRECTION_OUTPUT, 1 << RATE_48000, CHANNELS)
    };
    let mut info = vec![0u8; PCM_INFO_LEN];
    info[8..16].copy_from_slice(&(1u64 << FORMAT_S16).to_le_bytes());
    info[16..24].copy_from_slice(&rates.to_le_bytes());
    info[24] = direction;
    info[25] = fewest;
    info[26] = CHANNELS;
    info
}

fn chmap_info(_: u32) -> Vec<u8> {
    let mut info = vec![0u8; CHMAP_INFO_LEN];
    info[4] = DIRECTION_OUTPUT;
    info[5] = CHANNELS;
    info[CHMAP_POSITIONS_AT] = CHANNEL_FRONT_LEFT;
    info[CHMAP_POSITIONS_AT + 1] = CHANNEL_FRONT_RIGHT;
    info
}

/// The format "set parameters" asks of the capture stream, if the stream has it.
fn capture_format(request: &[u8]) -> Option<Format> {
    let &[channels, format, rate] = request.get(20..23)? else {
        return None;
    };
    let &(_, rate) = CAPTURE_RATES.iter().find(|(bit, _)| *bit == rate)?;
    (format == FORMAT_S16 && (1..=CHANNELS).contains(&channels))
        .then_some(Format { rate, channels })
}

/// What the capture thread is told.
#[derive(Debug, PartialEq)]
enum Capture {
    /// The guest queued buffers.
    Queue,
    Format(Format),
    Start,
    Stop,
    Release,
    Quit,
}

/// `Stream::control` for a device with a microphone: the capture stream's requests are passed on
/// to its thread, the rest are answered as without one.
fn control_with_mic(output: &mut Stream, mic: &Sender<Capture>, request: &[u8]) -> Vec<u8> {
    let code = word(request, 0);
    if code == R_PCM_INFO {
        let streams = STREAMS + 1;
        let (status, body) = match descriptions(request, streams, PCM_INFO_LEN, pcm_info) {
            Some(body) => (S_OK, body),
            None => (S_BAD_MSG, Vec::new()),
        };
        return [status.to_le_bytes().to_vec(), body].concat();
    }
    let per_stream = (R_PCM_SET_PARAMS..=R_PCM_STOP).contains(&code);
    if !per_stream || word(request, 4) != MIC_STREAM {
        return output.control(request);
    }
    let mut status = S_OK;
    let command = match code {
        R_PCM_SET_PARAMS => {
            let format = capture_format(request);
            if format.is_none() {
                status = S_NOT_SUPP;
            }
            format.map(Capture::Format)
        }
        R_PCM_START => Some(Capture::Start),
        R_PCM_STOP => Some(Capture::Stop),
        R_PCM_RELEASE => Some(Capture::Release),
        _ => None,
    };
    if let Some(command) = command {
        let _ = mic.send(command);
    }
    status.to_le_bytes().to_vec()
}

/// The playback stream, as the driver has set it up.
#[derive(Default)]
struct Stream {
    /// Between "start" and "stop": sound that arrives is played.
    running: bool,
    /// Between "prepare" and "release". Sound that arrives while prepared but not running is
    /// kept until "start": the driver fills its buffer before starting, and handing that back
    /// unplayed left nothing in flight once the stream started, so no period ever came back and
    /// every write timed out (Android's sound service, "Error writing into ALSA: -1", ten times a
    /// second, nothing heard). Released, it is handed back unplayed, as the driver waits for.
    prepared: bool,
    /// Started, and nothing played since.
    fresh: bool,
    /// When the last buffer played was handed back.
    handed_back: Option<Instant>,
    /// Reused storage for the current playback period.
    sound: Vec<u8>,
}

impl Stream {
    fn holds_sound(&self) -> bool {
        self.prepared && !self.running
    }
}

impl Stream {
    /// The answer to one control request: a status, then whatever the request asked for.
    fn control(&mut self, request: &[u8]) -> Vec<u8> {
        let stream_is_ours = word(request, 4) < STREAMS;
        let (status, body) = match word(request, 0) {
            // There are no jacks; asking about none of them is fine.
            R_JACK_INFO => match descriptions(request, 0, 0, |_| Vec::new()) {
                Some(body) => (S_OK, body),
                None => (S_BAD_MSG, Vec::new()),
            },
            R_PCM_INFO => match descriptions(request, STREAMS, PCM_INFO_LEN, pcm_info) {
                Some(body) => (S_OK, body),
                None => (S_BAD_MSG, Vec::new()),
            },
            R_CHMAP_INFO => match descriptions(request, CHMAPS, CHMAP_INFO_LEN, chmap_info) {
                Some(body) => (S_OK, body),
                None => (S_BAD_MSG, Vec::new()),
            },
            _ if !stream_is_ours => (S_BAD_MSG, Vec::new()),
            R_PCM_SET_PARAMS => {
                // Buffer and period sizes (words 2 and 3) are the driver's business; the device
                // takes periods as they come. Channels, format and rate follow the feature word.
                let wanted = request.get(20..23);
                let supported = wanted == Some(&[CHANNELS, FORMAT_S16, RATE_48000]);
                (if supported { S_OK } else { S_NOT_SUPP }, Vec::new())
            }
            R_PCM_PREPARE => {
                self.prepared = true;
                (S_OK, Vec::new())
            }
            R_PCM_START => {
                self.running = true;
                self.fresh = true;
                (S_OK, Vec::new())
            }
            R_PCM_STOP => {
                self.running = false;
                (S_OK, Vec::new())
            }
            R_PCM_RELEASE => {
                self.running = false;
                self.prepared = false;
                (S_OK, Vec::new())
            }
            _ => (S_NOT_SUPP, Vec::new()),
        };
        let mut response = status.to_le_bytes().to_vec();
        response.extend(body);
        response
    }
}

/// Answers every pending control request. Returns whether anything was used.
fn drain_control(
    queue: &mut Queue,
    mem: &GuestMemoryMmap,
    stream: &mut Stream,
    mic: Option<&Sender<Capture>>,
) -> Result<bool, virtio_queue::Error> {
    let mut used_any = false;
    while let Some(chain) = queue.pop_descriptor_chain(mem) {
        let head = chain.head_index();
        let mut request = Vec::new();
        let read = chain.clone().reader(mem).ok().and_then(|reader| {
            reader
                .take(REQUEST_MAX as u64)
                .read_to_end(&mut request)
                .ok()
        });
        // A chain with no request in it, or with no room for an answer, is returned unused.
        let written = read
            .and_then(|_| {
                let response = match mic {
                    Some(mic) => control_with_mic(stream, mic, &request),
                    None => stream.control(&request),
                };
                let mut writer = chain.writer(mem).ok()?;
                writer.write_all(&response).ok()?;
                Some(writer.bytes_written())
            })
            .unwrap_or(0);
        queue.add_used(mem, head, written as u32)?;
        used_any = true;
    }
    Ok(used_any)
}

/// Takes one playback buffer, plays it if the stream is running, and hands it back. Leaves it
/// queued while the stream holds sound (prepared, not yet started). Returns whether one was taken.
fn play_one(
    queue: &mut Queue,
    mem: &GuestMemoryMmap,
    stream: &mut Stream,
    sink: &mut dyn AudioSink,
) -> Result<bool, virtio_queue::Error> {
    if stream.holds_sound() {
        return Ok(false);
    }
    let Some(chain) = queue.pop_descriptor_chain(mem) else {
        return Ok(false);
    };
    let head = chain.head_index();
    let mut header = [0u8; 4];
    stream.sound.clear();
    let read = chain.clone().reader(mem).ok().and_then(|mut reader| {
        reader.read_exact(&mut header).ok()?;
        reader
            .take(PERIOD_MAX as u64)
            .read_to_end(&mut stream.sound)
            .ok()
    });
    let ours = read.is_some() && u32::from_le_bytes(header) < STREAMS;
    if ours && stream.running {
        // Whole frames only; a stray byte at the end would shift every later sample.
        let len = stream.sound.len();
        let frames = &stream.sound[..len - len % BYTES_PER_FRAME];
        if std::mem::take(&mut stream.fresh) {
            sink.start();
        }
        sink.play(frames);
        // A sink that ran dry while this computer was busy takes several at once.
        if let Some(last) = stream.handed_back {
            let due = last + playing_time(frames) / CATCH_UP;
            thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        stream.handed_back = Some(Instant::now());
    }
    let status = if ours { S_OK } else { S_BAD_MSG };
    let mut answer = [0u8; XFER_STATUS_LEN];
    answer[..4].copy_from_slice(&status.to_le_bytes());
    let written = chain
        .writer(mem)
        .ok()
        .and_then(|mut writer| writer.write_all(&answer).ok())
        .map_or(0, |()| XFER_STATUS_LEN);
    queue.add_used(mem, head, written as u32)?;
    Ok(true)
}

/// Fills one capture buffer from `source` (or leaves it empty, if `source` is `None`) and hands
/// it back with its status.
fn give(
    queue: &mut Queue,
    mem: &GuestMemoryMmap,
    chain: DescriptorChain<&GuestMemoryMmap>,
    source: Option<(&mut dyn AudioSource, Format)>,
) -> Result<(), virtio_queue::Error> {
    let head = chain.head_index();
    let mut header = [0u8; 4];
    let ours = chain
        .clone()
        .reader(mem)
        .ok()
        .and_then(|mut reader| reader.read_exact(&mut header).ok())
        .is_some()
        && u32::from_le_bytes(header) == MIC_STREAM;
    let written = chain.writer(mem).ok().and_then(|mut writer| {
        // The sound comes first; the status is the last bytes of the buffer.
        let room = writer.available_bytes().checked_sub(XFER_STATUS_LEN)?;
        let mut status = writer.split_at(room).ok()?;
        let mut sent = 0;
        if let Some((source, format)) = source.filter(|_| ours) {
            let mut sound = vec![0; capture_len(room, format)];
            source.read(&mut sound);
            writer.write_all(&sound).ok()?;
            sent = sound.len();
        }
        let mut answer = [0u8; XFER_STATUS_LEN];
        let code = if ours { S_OK } else { S_BAD_MSG };
        answer[..4].copy_from_slice(&code.to_le_bytes());
        status.write_all(&answer).ok()?;
        Some(sent + XFER_STATUS_LEN)
    });
    queue.add_used(mem, head, written.unwrap_or(0) as u32)
}

/// How much sound goes into a capture buffer with `room` for it: whole frames, within bounds.
fn capture_len(room: usize, format: Format) -> usize {
    let room = room.min(PERIOD_MAX);
    room - room % format.bytes_per_frame()
}

/// The recording's clock after a buffer that `lasts` this long, and when to hand that buffer back.
/// The clock runs on from the last buffer, so that late sleeps and a guest slow to queue do not
/// slow the recording. What is behind is made up at twice the pace at most: handing several
/// buffers back at once filled the guest's whole buffer, which Android takes as an overrun and
/// records nothing from. After a real pause the clock starts again from `now`.
fn next_full(clock: Instant, now: Instant, lasts: Duration) -> (Instant, Instant) {
    let mut next = clock + lasts;
    if now > next + SILENCE_PAUSE {
        next = now + lasts;
    }
    (next, next.max(now + lasts / CATCH_UP))
}

/// The capture thread: while the guest records, hands each of its buffers back full once the
/// sound in it would have been recorded. It has a thread of its own so that playing and recording
/// do not wait for each other.
fn record(
    mut source: Box<dyn AudioSource>,
    mut queue: Queue,
    mem: GuestMemoryMmap,
    irq: std::sync::Arc<VirtioInterrupt>,
    commands: Receiver<Capture>,
) -> Box<dyn AudioSource> {
    let mut format = Format::default();
    // The recording's clock, while the guest records.
    let mut clock: Option<Instant> = None;
    // The buffer being recorded into, and when it will be full.
    let mut filling = None;
    loop {
        if filling.is_none()
            && let Some(clock) = &mut clock
            && let Some(chain) = queue.pop_descriptor_chain(&mem)
        {
            let room = chain
                .clone()
                .writer(&mem)
                .map_or(0, |writer| writer.available_bytes());
            let len = capture_len(room.saturating_sub(XFER_STATUS_LEN), format);
            let frames = len / format.bytes_per_frame();
            let lasts = match frames {
                0 => CAPTURE_EMPTY_WAIT * CATCH_UP,
                _ => Duration::from_secs(frames as u64) / format.rate,
            };
            let now = Instant::now();
            let (next, full_at) = next_full(*clock, now, lasts);
            *clock = next;
            filling = Some((chain, full_at));
        }
        // A stopped recording's buffer waits for "release", not for its time.
        let command = match &filling {
            Some((_, full_at)) if clock.is_some() => {
                commands.recv_timeout(full_at.saturating_duration_since(Instant::now()))
            }
            _ => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let used = match command {
            Ok(Capture::Queue) => continue,
            Ok(Capture::Format(wanted)) => {
                format = wanted;
                continue;
            }
            Ok(Capture::Start) => {
                if clock.is_none() {
                    source.start(format);
                    clock = Some(Instant::now());
                }
                continue;
            }
            Ok(Capture::Stop) => {
                if clock.take().is_some() {
                    source.stop();
                }
                // The buffer in hand is kept: the driver takes them all back with "release".
                continue;
            }
            Ok(Capture::Release) => {
                if clock.take().is_some() {
                    source.stop();
                }
                let mut give_back = |chain| give(&mut queue, &mem, chain, None);
                filling
                    .take()
                    .map_or(Ok(()), |(chain, _)| give_back(chain))
                    .and_then(|()| {
                        while let Some(chain) = queue.pop_descriptor_chain(&mem) {
                            give(&mut queue, &mem, chain, None)?;
                        }
                        Ok(())
                    })
            }
            Err(RecvTimeoutError::Timeout) => match filling.take() {
                Some((chain, _)) => give(&mut queue, &mem, chain, Some((source.as_mut(), format))),
                None => continue,
            },
            Ok(Capture::Quit) | Err(RecvTimeoutError::Disconnected) => break,
        };
        match used {
            Ok(()) => irq.signal_used(),
            Err(err) => log::warn!("{}", copy::virtio_queue_error(&err)),
        }
    }
    if clock.is_some() {
        source.stop();
    }
    source
}

enum Wake {
    Queue,
    Stop,
}

fn serve(
    mut sink: Box<dyn AudioSink>,
    mut queues: Vec<Queue>,
    mem: GuestMemoryMmap,
    irq: std::sync::Arc<VirtioInterrupt>,
    wake: Receiver<Wake>,
    mic: Option<Sender<Capture>>,
) -> Box<dyn AudioSink> {
    let mut stream = Stream::default();
    while let Ok(Wake::Queue) = wake.recv() {
        // Control requests are looked at again after every period, so that "stop" does not have
        // to wait behind all the sound already queued.
        loop {
            // A reset waits for this thread: stop between periods, not after the whole queue.
            if matches!(wake.try_recv(), Ok(Wake::Stop)) {
                return sink;
            }
            let step = drain_control(&mut queues[CONTROL_QUEUE], &mem, &mut stream, mic.as_ref())
                .and_then(|answered| {
                    let played = play_one(&mut queues[TX_QUEUE], &mem, &mut stream, sink.as_mut())?;
                    Ok((answered, played))
                });
            match step {
                Ok((answered, played)) => {
                    if answered || played {
                        irq.signal_used();
                    }
                    if !played {
                        break;
                    }
                    irq.wait_taken(TAKEN_WAIT, TAKEN_POLL);
                }
                Err(err) => {
                    log::warn!("{}", copy::virtio_queue_error(&err));
                    break;
                }
            }
        }
    }
    sink
}

type Worker = (Sender<Wake>, JoinHandle<Box<dyn AudioSink>>);
type Recorder = (Sender<Capture>, JoinHandle<Box<dyn AudioSource>>);

pub struct Sound {
    /// The sink, while no worker has it.
    sink: Option<Box<dyn AudioSink>>,
    worker: Option<Worker>,
    /// The microphone, while no recorder has it; `None` with no recorder means the card has no
    /// capture stream.
    source: Option<Box<dyn AudioSource>>,
    recorder: Option<Recorder>,
}

impl Sound {
    pub fn new(sink: Box<dyn AudioSink>) -> Self {
        Self {
            sink: Some(sink),
            worker: None,
            source: None,
            recorder: None,
        }
    }

    /// Gives the card a capture stream, recorded from `source`.
    pub fn with_microphone(mut self, source: Box<dyn AudioSource>) -> Self {
        self.source = Some(source);
        self
    }

    fn streams(&self) -> u32 {
        STREAMS + u32::from(self.source.is_some() || self.recorder.is_some())
    }
}

impl VirtioDevice for Sound {
    fn device_type(&self) -> u32 {
        VIRTIO_ID_SOUND
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &QUEUE_SIZES
    }

    fn features(&self) -> u64 {
        0
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0u8; CONFIG_LEN];
        config[4..8].copy_from_slice(&self.streams().to_le_bytes());
        config[8..12].copy_from_slice(&CHMAPS.to_le_bytes());
        for (at, byte) in (offset..).zip(data.iter_mut()) {
            *byte = usize::try_from(at)
                .ok()
                .and_then(|at| config.get(at))
                .copied()
                .unwrap_or(0);
        }
    }

    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}

    fn activate(&mut self, ctx: Activate) -> Result<(), DeviceError> {
        if ctx.queues.len() != QUEUE_SIZES.len() {
            return Err(DeviceError::MissingQueue);
        }
        let Some(sink) = self.sink.take() else {
            return Err(DeviceError::AlreadyActive);
        };
        let (wake, wakes) = mpsc::channel();
        let mut queues = ctx.queues;
        let mic = match self.source.take() {
            Some(source) => {
                // The recorder gets the capture queue; the playback thread keeps a spare in its
                // place so that the others stay where they were.
                let spare =
                    Queue::new(QUEUE_SIZES[RX_QUEUE]).map_err(|_| DeviceError::MissingQueue)?;
                let queue = std::mem::replace(&mut queues[RX_QUEUE], spare);
                let (tell, commands) = mpsc::channel();
                let (mem, irq) = (ctx.mem.clone(), ctx.irq.clone());
                let thread = thread::Builder::new()
                    .name(copy::MIC_WORKER_NAME.into())
                    .spawn(move || record(source, queue, mem, irq, commands))?;
                self.recorder = Some((tell.clone(), thread));
                Some(tell)
            }
            None => None,
        };
        let thread = thread::Builder::new()
            .name(copy::SOUND_WORKER_NAME.into())
            .spawn(move || serve(sink, queues, ctx.mem, ctx.irq, wakes, mic))?;
        self.worker = Some((wake, thread));
        Ok(())
    }

    fn queue_notify(&mut self, queue: u16) {
        if usize::from(queue) == RX_QUEUE
            && let Some((tell, _)) = &self.recorder
        {
            let _ = tell.send(Capture::Queue);
        }
        if let Some((wake, _)) = &self.worker {
            let _ = wake.send(Wake::Queue);
        }
    }

    fn reset(&mut self) {
        if let Some((tell, thread)) = self.recorder.take() {
            let _ = tell.send(Capture::Quit);
            match thread.join() {
                Ok(source) => self.source = Some(source),
                Err(_) => log::error!("{}", copy::SOUND_WORKER_GONE),
            }
        }
        if let Some((wake, thread)) = self.worker.take() {
            let _ = wake.send(Wake::Stop);
            match thread.join() {
                Ok(sink) => self.sink = Some(sink),
                Err(_) => log::error!("{}", copy::SOUND_WORKER_GONE),
            }
        }
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use virtio_bindings::virtio_ring::VRING_DESC_F_WRITE;
    use virtio_queue::desc::RawDescriptor;
    use virtio_queue::desc::split::Descriptor;
    use virtio_queue::mock::MockSplitQueue;
    use vm_memory::{Address, Bytes, GuestAddress};

    use super::*;

    const MEM_SIZE: usize = 2 << 20;
    const REQUEST_AT: u64 = 0x10_0000;
    const RESPONSE_AT: u64 = 0x11_0000;
    const QUEUE_LEN: u16 = 16;
    const NEXT: u16 = 1;

    /// A sink that records what it was asked to play.
    #[derive(Clone, Default)]
    struct Heard(Arc<Mutex<Vec<u8>>>);

    impl AudioSink for Heard {
        fn start(&mut self) {}

        fn play(&mut self, frames: &[u8]) {
            self.0.lock().unwrap().extend_from_slice(frames);
        }
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    fn set_params(stream: u32, channels: u8, format: u8, rate: u8) -> Vec<u8> {
        let mut request = words(&[R_PCM_SET_PARAMS, stream, 19_200, 1920, 0]);
        request.extend([channels, format, rate, 0]);
        request
    }

    fn status(response: &[u8]) -> u32 {
        word(response, 0)
    }

    #[test]
    fn stream_description_offers_exactly_stereo_s16_at_48k() {
        let mut stream = Stream::default();
        let response = stream.control(&words(&[R_PCM_INFO, 0, 1, PCM_INFO_LEN as u32]));
        assert_eq!(status(&response), S_OK);
        let info = &response[4..];
        assert_eq!(info.len(), PCM_INFO_LEN);
        assert_eq!(u64::from_le_bytes(info[8..16].try_into().unwrap()), 1 << 5);
        assert_eq!(u64::from_le_bytes(info[16..24].try_into().unwrap()), 1 << 7);
        assert_eq!(info[24..27], [DIRECTION_OUTPUT, 2, 2]);

        let response = stream.control(&words(&[R_CHMAP_INFO, 0, 1, CHMAP_INFO_LEN as u32]));
        assert_eq!(status(&response), S_OK);
        assert_eq!(response[4 + 4..4 + 8], [DIRECTION_OUTPUT, 2, 3, 4]);

        // No jacks: asking for none is fine, asking for one is not.
        assert_eq!(
            status(&stream.control(&words(&[R_JACK_INFO, 0, 0, 0]))),
            S_OK
        );
        assert_eq!(
            status(&stream.control(&words(&[R_JACK_INFO, 0, 1, 24]))),
            S_BAD_MSG
        );
        // A second stream does not exist, and an item cannot be larger than it is.
        assert_eq!(
            status(&stream.control(&words(&[R_PCM_INFO, 1, 1, PCM_INFO_LEN as u32]))),
            S_BAD_MSG
        );
        assert_eq!(
            status(&stream.control(&words(&[R_PCM_INFO, 0, 1, 4096]))),
            S_BAD_MSG
        );
        assert_eq!(
            status(&stream.control(&words(&[R_PCM_INFO, u32::MAX, 2, 32]))),
            S_BAD_MSG
        );
    }

    #[test]
    fn only_the_offered_parameters_are_accepted_and_start_and_stop_switch_playing() {
        let mut stream = Stream::default();
        let ok = set_params(0, CHANNELS, FORMAT_S16, RATE_48000);
        assert_eq!(status(&stream.control(&ok)), S_OK);
        const RATE_44100: u8 = 6;
        let other_rate = set_params(0, CHANNELS, FORMAT_S16, RATE_44100);
        assert_eq!(status(&stream.control(&other_rate)), S_NOT_SUPP);
        assert_eq!(
            status(&stream.control(&set_params(0, 1, FORMAT_S16, RATE_48000))),
            S_NOT_SUPP
        );
        assert_eq!(
            status(&stream.control(&set_params(3, CHANNELS, FORMAT_S16, RATE_48000))),
            S_BAD_MSG
        );
        assert_eq!(status(&stream.control(&ok[..10])), S_NOT_SUPP);

        assert!(!stream.running);
        assert!(!stream.holds_sound());
        assert_eq!(status(&stream.control(&words(&[R_PCM_PREPARE, 0]))), S_OK);
        assert!(stream.holds_sound());
        assert_eq!(status(&stream.control(&words(&[R_PCM_START, 0]))), S_OK);
        assert!(stream.running);
        assert!(!stream.holds_sound());
        assert_eq!(status(&stream.control(&words(&[R_PCM_STOP, 0]))), S_OK);
        assert!(!stream.running);
        assert!(stream.holds_sound());
        assert_eq!(status(&stream.control(&words(&[R_PCM_RELEASE, 0]))), S_OK);
        assert!(!stream.holds_sound());
        assert_eq!(
            status(&stream.control(&words(&[R_PCM_START, 1]))),
            S_BAD_MSG
        );
        assert_eq!(status(&stream.control(&words(&[0x7777, 0]))), S_NOT_SUPP);
        assert_eq!(status(&stream.control(&[])), S_NOT_SUPP);
    }

    #[test]
    fn sound_is_played_only_while_the_stream_runs_kept_until_it_starts_and_every_buffer_comes_back()
    {
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap();
        let mock = MockSplitQueue::create(&mem, GuestAddress(0), QUEUE_LEN);
        let write = VRING_DESC_F_WRITE as u16;
        // One buffer: stream number and nine bytes of sound (two frames and a stray byte), then
        // room for the status.
        let mut buffer = words(&[0]);
        buffer.extend([1, 2, 3, 4, 5, 6, 7, 8, 9]);
        mem.write_slice(&buffer, GuestAddress(REQUEST_AT)).unwrap();
        let chain = |index: u16| {
            [
                RawDescriptor::from(Descriptor::new(
                    REQUEST_AT,
                    buffer.len() as u32,
                    NEXT,
                    index + 1,
                )),
                RawDescriptor::from(Descriptor::new(
                    RESPONSE_AT,
                    XFER_STATUS_LEN as u32,
                    write,
                    0,
                )),
            ]
        };
        mock.add_desc_chains(&chain(0), 0).unwrap();
        mock.add_desc_chains(&chain(2), 2).unwrap();
        mock.add_desc_chains(&chain(4), 4).unwrap();
        let mut queue: Queue = mock.create_queue().unwrap();
        let heard = Heard::default();
        let mut sink = heard.clone();
        let used = || -> u16 { mem.read_obj(mock.used_addr().unchecked_add(2)).unwrap() };

        // Released: the buffer comes back at once, unplayed.
        let mut stream = Stream::default();
        assert!(play_one(&mut queue, &mem, &mut stream, &mut sink).unwrap());
        assert!(heard.0.lock().unwrap().is_empty());

        // Prepared, not started: the driver's prefill is kept, not handed back.
        stream.prepared = true;
        assert!(!play_one(&mut queue, &mem, &mut stream, &mut sink).unwrap());
        assert_eq!(used(), 1);

        // Started: the kept buffer plays.
        stream.running = true;
        assert!(play_one(&mut queue, &mem, &mut stream, &mut sink).unwrap());
        assert_eq!(*heard.0.lock().unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(play_one(&mut queue, &mem, &mut stream, &mut sink).unwrap());
        assert!(!play_one(&mut queue, &mem, &mut stream, &mut sink).unwrap());
        assert_eq!(used(), 3);
        let answered: u32 = mem.read_obj(GuestAddress(RESPONSE_AT)).unwrap();
        assert_eq!(answered, S_OK);
    }

    #[test]
    fn buffers_come_back_apart_even_from_a_sink_that_takes_them_at_once() {
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap();
        let mock = MockSplitQueue::create(&mem, GuestAddress(0), QUEUE_LEN);
        // Stream 0, then ten milliseconds of sound.
        let sound = SAMPLE_RATE as usize / 100 * BYTES_PER_FRAME;
        let lasts = Duration::from_millis(10);
        for index in [0u16, 2, 4] {
            let chain = [
                RawDescriptor::from(Descriptor::new(
                    REQUEST_AT,
                    (size_of::<u32>() + sound) as u32,
                    NEXT,
                    index + 1,
                )),
                RawDescriptor::from(Descriptor::new(
                    RESPONSE_AT,
                    XFER_STATUS_LEN as u32,
                    VRING_DESC_F_WRITE as u16,
                    0,
                )),
            ];
            mock.add_desc_chains(&chain, index).unwrap();
        }
        mem.write_slice(&words(&[0]), GuestAddress(REQUEST_AT))
            .unwrap();
        let mut queue: Queue = mock.create_queue().unwrap();
        let mut stream = Stream {
            running: true,
            prepared: true,
            ..Stream::default()
        };
        let began = Instant::now();
        for _ in 0..3 {
            assert!(play_one(&mut queue, &mem, &mut stream, &mut Heard::default()).unwrap());
        }
        assert!(began.elapsed() >= lasts / CATCH_UP * 2);
    }

    #[test]
    fn control_queue_answers_in_the_guests_buffer() {
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap();
        let mock = MockSplitQueue::create(&mem, GuestAddress(0), QUEUE_LEN);
        let request = words(&[R_PCM_INFO, 0, 1, PCM_INFO_LEN as u32]);
        mem.write_slice(&request, GuestAddress(REQUEST_AT)).unwrap();
        let write = VRING_DESC_F_WRITE as u16;
        let response_len = (4 + PCM_INFO_LEN) as u32;
        mock.add_desc_chains(
            &[
                RawDescriptor::from(Descriptor::new(REQUEST_AT, request.len() as u32, NEXT, 1)),
                RawDescriptor::from(Descriptor::new(RESPONSE_AT, response_len, write, 0)),
            ],
            0,
        )
        .unwrap();
        let mut queue: Queue = mock.create_queue().unwrap();
        let mut stream = Stream::default();
        assert!(drain_control(&mut queue, &mem, &mut stream, None).unwrap());
        let status: u32 = mem.read_obj(GuestAddress(RESPONSE_AT)).unwrap();
        assert_eq!(status, S_OK);
        let used_len: u32 = mem.read_obj(mock.used_addr().unchecked_add(8)).unwrap();
        assert_eq!(used_len, response_len);
    }

    #[test]
    fn silence_takes_as_long_as_the_sound_would() {
        let mut silence = Silence::default();
        let tenth_of_a_second = vec![0u8; SAMPLE_RATE as usize / 10 * BYTES_PER_FRAME];
        let before = Instant::now();
        silence.play(&tenth_of_a_second);
        let took = before.elapsed();
        assert!(took >= Duration::from_millis(95), "{took:?}");
    }

    #[test]
    fn silence_keeps_time_over_many_short_periods_and_starts_afresh_after_a_pause() {
        // On a clock of the test's own: a busy machine's sleeps say nothing about the sums.
        let period = playing_time(&vec![0u8; 1024 * BYTES_PER_FRAME]);
        let oversleep = Duration::from_millis(3);
        let start = Instant::now();
        let mut silence = Silence {
            played_until: start,
        };
        let mut now = start;
        for _ in 0..50 {
            now += silence.take(now, period) + oversleep;
        }
        assert_eq!(now - start, period * 50 + oversleep);
        // The time nothing played is not caught up on.
        now += SILENCE_PAUSE * 2;
        assert_eq!(silence.take(now, period), period);
        // Nor is a short dropout, once the guest starts its sound again.
        let mut silence = Silence {
            played_until: Instant::now() - SILENCE_BEHIND,
        };
        silence.start();
        assert!(silence.played_until + SILENCE_BEHIND > Instant::now());
    }

    /// A source that fills with sevens and says what it was asked to do.
    struct Sevens(Sender<String>);

    impl AudioSource for Sevens {
        fn start(&mut self, format: Format) {
            let _ = self
                .0
                .send(format!("start {} {}", format.rate, format.channels));
        }
        fn stop(&mut self) {
            let _ = self.0.send("stop".into());
        }
        fn read(&mut self, frames: &mut [u8]) {
            frames.fill(7);
        }
    }

    struct NoLine;

    impl crate::virtio::InterruptLine for NoLine {
        fn set(&self, _level: bool) {}
    }

    #[test]
    fn with_a_microphone_there_is_a_capture_stream_that_takes_the_usual_formats() {
        let (told, _) = mpsc::channel();
        let device =
            Sound::new(Box::new(Silence::default())).with_microphone(Box::new(Sevens(told)));
        let mut config = [0; CONFIG_LEN];
        device.read_config(0, &mut config);
        assert_eq!(config, [0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0]);

        let mut output = Stream::default();
        let (mic, commands) = mpsc::channel();
        let mut ask = |request: &[u8]| control_with_mic(&mut output, &mic, request);
        let response = ask(&words(&[R_PCM_INFO, 0, 2, PCM_INFO_LEN as u32]));
        assert_eq!(status(&response), S_OK);
        let (playback, capture) = response[4..].split_at(PCM_INFO_LEN);
        assert_eq!(playback, pcm_info(0));
        assert_eq!(capture[24..27], [DIRECTION_INPUT, 1, 2]);

        const RATE_16000: u8 = 3;
        const RATE_96000: u8 = 10;
        let params = set_params(MIC_STREAM, 1, FORMAT_S16, RATE_16000);
        assert_eq!(status(&ask(&params)), S_OK);
        for bad in [
            set_params(MIC_STREAM, 3, FORMAT_S16, RATE_16000),
            set_params(MIC_STREAM, 1, FORMAT_S16, RATE_96000),
        ] {
            assert_eq!(status(&ask(&bad)), S_NOT_SUPP);
        }
        for code in [R_PCM_PREPARE, R_PCM_START, R_PCM_STOP, R_PCM_RELEASE] {
            assert_eq!(status(&ask(&words(&[code, MIC_STREAM]))), S_OK);
        }
        // The playback stream is answered as without a microphone, and tells the recorder nothing.
        assert_eq!(status(&ask(&words(&[R_PCM_START, 0]))), S_OK);
        assert!(output.running);
        let format = Format {
            rate: 16_000,
            channels: 1,
        };
        assert_eq!(
            commands.try_iter().collect::<Vec<_>>(),
            [
                Capture::Format(format),
                Capture::Start,
                Capture::Stop,
                Capture::Release
            ]
        );
    }

    #[test]
    fn the_source_is_open_only_while_recording_and_every_capture_buffer_comes_back() {
        const SOUND: u32 = 64;
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap();
        let mock = MockSplitQueue::create(&mem, GuestAddress(0), QUEUE_LEN);
        let write = VRING_DESC_F_WRITE as u16;
        mem.write_slice(&words(&[MIC_STREAM]), GuestAddress(REQUEST_AT))
            .unwrap();
        for index in [0, 2] {
            let answer_at = RESPONSE_AT + u64::from(index) * 0x1000;
            let chain = [
                RawDescriptor::from(Descriptor::new(REQUEST_AT, 4, NEXT, index + 1)),
                RawDescriptor::from(Descriptor::new(
                    answer_at,
                    SOUND + XFER_STATUS_LEN as u32,
                    write,
                    0,
                )),
            ];
            mock.add_desc_chains(&chain, index).unwrap();
        }
        let queue: Queue = mock.create_queue().unwrap();
        let used = || -> u16 { mem.read_obj(mock.used_addr().unchecked_add(2)).unwrap() };
        let (told, heard) = mpsc::channel();
        let (tell, commands) = mpsc::channel();
        let thread = thread::spawn({
            let mem = mem.clone();
            let irq = VirtioInterrupt::new(Arc::new(NoLine));
            move || drop(record(Box::new(Sevens(told)), queue, mem, irq, commands))
        });
        let next = || heard.recv_timeout(Duration::from_secs(5)).unwrap();

        tell.send(Capture::Queue).unwrap();
        tell.send(Capture::Start).unwrap();
        assert_eq!(next(), "start 48000 2");
        let began = Instant::now();
        while used() < 2 {
            assert!(began.elapsed() < Duration::from_secs(5), "not recorded");
            thread::sleep(Duration::from_millis(1));
        }
        let mut answer = [0; SOUND as usize + XFER_STATUS_LEN];
        mem.read_slice(&mut answer, GuestAddress(RESPONSE_AT))
            .unwrap();
        assert_eq!(answer[..SOUND as usize], [7; SOUND as usize]);
        assert_eq!(word(&answer, SOUND as usize), S_OK);
        assert!(heard.try_recv().is_err());
        tell.send(Capture::Stop).unwrap();
        assert_eq!(next(), "stop");
        tell.send(Capture::Quit).unwrap();
        thread.join().unwrap();
        assert!(heard.try_recv().is_err(), "stopped twice");
    }

    #[test]
    fn a_capture_buffer_with_no_room_for_sound_is_not_handed_straight_back() {
        let mem = GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), MEM_SIZE)]).unwrap();
        let mock = MockSplitQueue::create(&mem, GuestAddress(0), QUEUE_LEN);
        mem.write_slice(&words(&[MIC_STREAM]), GuestAddress(REQUEST_AT))
            .unwrap();
        let chain = [
            RawDescriptor::from(Descriptor::new(REQUEST_AT, 4, NEXT, 1)),
            RawDescriptor::from(Descriptor::new(
                RESPONSE_AT,
                XFER_STATUS_LEN as u32,
                VRING_DESC_F_WRITE as u16,
                0,
            )),
        ];
        mock.add_desc_chains(&chain, 0).unwrap();
        let queue: Queue = mock.create_queue().unwrap();
        let (told, _heard) = mpsc::channel();
        let (tell, commands) = mpsc::channel();
        let thread = thread::spawn({
            let mem = mem.clone();
            let irq = VirtioInterrupt::new(Arc::new(NoLine));
            move || drop(record(Box::new(Sevens(told)), queue, mem, irq, commands))
        });
        let used = || -> u16 { mem.read_obj(mock.used_addr().unchecked_add(2)).unwrap() };
        let began = Instant::now();
        tell.send(Capture::Start).unwrap();
        while used() < 1 {
            assert!(began.elapsed() < Duration::from_secs(5), "kept");
            thread::yield_now();
        }
        assert!(
            began.elapsed() >= CAPTURE_EMPTY_WAIT,
            "handed straight back"
        );
        tell.send(Capture::Quit).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn the_recordings_clock_makes_up_lost_time_without_handing_everything_back_at_once() {
        let lasts = Duration::from_millis(20);
        let start = Instant::now();
        // On time, or a little late in being asked: the clock runs on.
        assert_eq!(
            next_full(start, start, lasts),
            (start + lasts, start + lasts)
        );
        // Behind: the buffer comes sooner than usual, but not at once.
        let late = start + lasts * 3;
        assert_eq!(
            next_full(start, late, lasts),
            (start + lasts, late + lasts / 2)
        );
        // After a pause the clock starts again.
        let later = start + SILENCE_PAUSE * 2;
        assert_eq!(
            next_full(start, later, lasts),
            (later + lasts, later + lasts)
        );
    }

    #[test]
    fn config_space_reports_one_stream_and_one_channel_map() {
        let device = Sound::new(Box::new(Silence::default()));
        let mut config = [0xffu8; CONFIG_LEN];
        device.read_config(0, &mut config);
        assert_eq!(config, [0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(device.queue_max_sizes().len(), 4);
    }
}
