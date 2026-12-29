//! Recordings of the game with its sound, encoded by the Mac (macOS only).
//!
//! One thread of its own takes the newest frame the guest has shown and a copy of the sound it
//! plays, and hands both to an `AVAssetWriter` that returns fragmented MP4 a second at a time, each
//! second starting at a key frame. A recording is those seconds appended to a file as they come, so
//! a crash leaves a file that plays up to the last one. The replay buffer is the last of them kept
//! in memory, and a saved clip is the same header with those after it. The guest is never asked for
//! anything, and neither the frame path nor the sound path ever waits for the encoder.
//!
//! Only the guest's output is ever handed to this module: it has no way to the microphone.

mod mp4;
mod writer;

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use devices::virtio::gpu::{BYTES_PER_PIXEL, Frame};
use devices::virtio::snd::{AudioSink, CHANNELS, SAMPLE_RATE};

use crate::config;
use crate::copy;
use crate::frames::{Screen, Watcher, channel_order};
use crate::pause::{PAUSE, Pause};
use crate::shared::lock;
use writer::{Segment, Writer};

type Answer = Sender<Result<(), String>>;

enum Message {
    /// The guest showed a frame.
    Frame,
    /// Sound the guest played, and when it handed it over.
    Audio(Vec<u8>, Instant),
    Record(PathBuf, Answer),
    Stop(Answer),
    Replay(bool, Answer),
    Clip(PathBuf, Answer),
    Quit,
}

#[derive(Default)]
struct Flags {
    /// Recording or replay is on: frames and sound are wanted.
    feeding: AtomicBool,
    recording: AtomicBool,
    replay: AtomicBool,
    /// Sound messages not yet taken.
    queued: AtomicUsize,
}

type Listener = Box<dyn Fn(String) + Send>;

/// The front of the recording thread. Everything it does while nothing is on is read a flag.
pub struct Recorder {
    send: Sender<Message>,
    flags: Arc<Flags>,
    /// Told when a recording ends by itself.
    problem: Arc<Mutex<Option<Listener>>>,
    /// The file of the latest recording.
    path: Mutex<PathBuf>,
    pause: &'static Pause,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Recorder {
    /// Records `screen`. With `remember`, replay is on if that file exists, and turning it on or
    /// off keeps the file in step, so it stays that way for the instance.
    pub fn new(screen: &Arc<Screen>, remember: Option<PathBuf>) -> std::io::Result<Arc<Self>> {
        Self::pausing_with(screen, remember, &PAUSE)
    }

    fn pausing_with(
        screen: &Arc<Screen>,
        remember: Option<PathBuf>,
        pause: &'static Pause,
    ) -> std::io::Result<Arc<Self>> {
        let (send, receive) = mpsc::channel();
        let flags = Arc::new(Flags::default());
        let replay = remember.as_ref().is_some_and(|path| path.exists());
        flags.replay.store(replay, Ordering::SeqCst);
        flags.feeding.store(replay, Ordering::SeqCst);
        screen.watch(Watcher::Recorder, replay);
        let problem = Arc::new(Mutex::new(None));
        let (screen_seen, told, telling) =
            (Arc::clone(screen), Arc::clone(&flags), Arc::clone(&problem));
        let thread = thread::Builder::new()
            .name(config::RECORD_THREAD.into())
            .spawn(move || {
                // Made here: the encoder's objects never leave this thread.
                Worker {
                    screen: screen_seen,
                    flags: told,
                    problem: telling,
                    remember,
                    encoder: None,
                    header: None,
                    scales: Vec::new(),
                    recording: None,
                    ring: Ring::default(),
                    clips: Vec::new(),
                    resize: None,
                    pause,
                }
                .run(&receive);
            })?;
        let (feeding, frames) = (Arc::clone(&flags), send.clone());
        screen.on_record(move || {
            if feeding.feeding.load(Ordering::Relaxed) {
                let _ = frames.send(Message::Frame);
            }
        });
        Ok(Arc::new(Self {
            send,
            flags,
            problem,
            path: Mutex::default(),
            pause,
            thread: Mutex::new(Some(thread)),
        }))
    }

    pub fn recording(&self) -> bool {
        self.flags.recording.load(Ordering::SeqCst)
    }

    pub fn replay(&self) -> bool {
        self.flags.replay.load(Ordering::SeqCst)
    }

    pub fn on_problem(&self, listener: impl Fn(String) + Send + 'static) {
        *lock(&self.problem) = Some(Box::new(listener));
    }

    fn ask(&self, message: impl FnOnce(Answer) -> Message) -> Result<(), String> {
        let (answer, answered) = mpsc::channel();
        let gone = |_| copy::RECORD_STOPPED_WORKING.to_owned();
        self.send
            .send(message(answer))
            .map_err(|_| copy::RECORD_STOPPED_WORKING.to_owned())?;
        answered
            .recv_timeout(config::RECORD_ANSWER_TIMEOUT)
            .map_err(gone)?
    }

    /// Starts recording into `path`.
    pub fn record(&self, path: &Path) -> Result<(), String> {
        self.ask(|answer| Message::Record(path.to_owned(), answer))?;
        path.clone_into(&mut lock(&self.path));
        Ok(())
    }

    /// The file of the recording under way, or of the last one.
    pub fn path(&self) -> PathBuf {
        lock(&self.path).clone()
    }

    /// Ends the recording; returns once the file is closed.
    pub fn stop(&self) -> Result<(), String> {
        self.ask(Message::Stop)
    }

    pub fn set_replay(&self, on: bool) -> Result<(), String> {
        self.ask(|answer| Message::Replay(on, answer))
    }

    /// Saves what the replay buffer holds into `path`.
    pub fn save_clip(&self, path: &Path) -> Result<(), String> {
        self.ask(|answer| Message::Clip(path.to_owned(), answer))
    }

    /// Closes what is open, for the program's end.
    pub fn shutdown(&self) {
        let _ = self.send.send(Message::Quit);
        if let Some(thread) = lock(&self.thread).take() {
            let _ = thread.join();
        }
    }

    /// `sink`, with a copy of all it plays kept for the recorder, whether or not `sink` is heard.
    pub fn tap(self: &Arc<Self>, sink: Box<dyn AudioSink>) -> Box<dyn AudioSink> {
        Box::new(Tap {
            sink,
            recorder: Arc::clone(self),
        })
    }
}

struct Tap {
    sink: Box<dyn AudioSink>,
    recorder: Arc<Recorder>,
}

impl AudioSink for Tap {
    fn start(&mut self) {
        self.sink.start();
    }

    fn play(&mut self, frames: &[u8]) {
        let flags = &self.recorder.flags;
        if flags.feeding.load(Ordering::Relaxed)
            && flags.queued.load(Ordering::Relaxed) < config::RECORD_AUDIO_QUEUE
        {
            flags.queued.fetch_add(1, Ordering::Relaxed);
            let _ = self
                .recorder
                .send
                .send(Message::Audio(frames.to_vec(), self.recorder.pause.now()));
        }
        self.sink.play(frames);
    }
}

const BYTES_PER_AUDIO_FRAME: usize = CHANNELS as usize * size_of::<i16>();

/// Where a piece of sound goes: how much silence to write before it, and whether to keep it at
/// all. `next` is where the track ends, `want` where the clock says this piece belongs, both in
/// samples. Small differences are let be, so that the sound stays unbroken.
fn place(next: u64, want: u64, gap: u64) -> (u64, bool) {
    if want > next + gap {
        (want - next, true)
    } else {
        (0, next <= want + gap)
    }
}

/// The last seconds, as the writer cut them.
struct Ring {
    seconds: VecDeque<Arc<Vec<u8>>>,
    bytes: usize,
}

impl Default for Ring {
    fn default() -> Self {
        Self {
            seconds: VecDeque::with_capacity(config::RECORD_REPLAY_SECONDS),
            bytes: 0,
        }
    }
}

impl Ring {
    fn push(&mut self, second: Arc<Vec<u8>>, most: usize, most_bytes: usize) {
        self.bytes += second.len();
        self.seconds.push_back(second);
        while self.seconds.len() > most || self.bytes > most_bytes {
            let Some(old) = self.seconds.pop_front() else {
                break;
            };
            self.bytes -= old.len();
        }
    }

    fn clear(&mut self) {
        self.seconds.clear();
        self.bytes = 0;
    }
}

/// A file that only ever holds whole pieces: a write that fails (the disk is full) is taken back.
struct Output {
    file: File,
    length: u64,
    /// The first fragment is at time zero, whenever in the encoder's run it was cut.
    scales: Vec<mp4::Timescale>,
    from: Option<f64>,
}

impl Output {
    fn create(path: &Path) -> std::io::Result<Self> {
        File::create(path).map(Self::new)
    }

    fn new(file: File) -> Self {
        Self {
            file,
            length: 0,
            scales: Vec::new(),
            from: None,
        }
    }

    fn append(&mut self, piece: &[u8]) -> std::io::Result<()> {
        let mut moved = std::borrow::Cow::Borrowed(piece);
        if let Some(start) = mp4::start(piece, &self.scales) {
            let from = *self.from.get_or_insert(start);
            if from > 0.0 {
                mp4::move_back(moved.to_mut(), &self.scales, from);
            }
        } else if self.scales.is_empty() {
            self.scales = mp4::timescales(piece);
        }
        if let Err(err) = self.file.write_all(&moved) {
            let _ = self.file.set_len(self.length);
            return Err(err);
        }
        self.length += piece.len() as u64;
        Ok(())
    }
}

struct Recording {
    path: PathBuf,
    /// Which file of this recording: a new shape starts the next.
    part: u32,
    out: Output,
    /// Who waits for the end, and the moment of the encoder's time the file must reach.
    stopping: Option<(f64, Answer)>,
}

/// `path` for the given part of a recording: itself, then `name-2.mp4` and so on.
fn part_path(path: &Path, part: u32) -> PathBuf {
    if part < 2 {
        return path.to_owned();
    }
    let mut name = path.file_stem().unwrap_or_default().to_owned();
    name.push(format!("-{part}"));
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    path.with_file_name(name)
}

/// Begins the part after `part`, under the first number that no earlier recording took.
fn next_part(path: &Path, mut part: u32) -> std::io::Result<(u32, Output)> {
    loop {
        part += 1;
        match File::create_new(part_path(path, part)) {
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            made => return made.map(|file| (part, Output::new(file))),
        }
    }
}

struct Encoder {
    writer: Writer,
    size: (u32, u32),
    /// By the clock that stands still with the guest, as are all moments here: the time it is
    /// paused is left out of the video.
    start: Instant,
    /// How far the pieces received reach, in seconds since `start`.
    reached: f64,
    /// When the last picture was appended.
    pictured: Instant,
    /// The end of the sound track, in samples.
    sound: u64,
    /// Zeroed scratch space, reused for each chunk of silence.
    quiet: Vec<u8>,
    /// Reused storage for pieces taken from `writer`.
    segments: Vec<Segment>,
}

impl Encoder {
    fn samples(&self, at: Instant) -> u64 {
        let elapsed = at.saturating_duration_since(self.start);
        (elapsed.as_secs_f64() * f64::from(SAMPLE_RATE)) as u64
    }

    fn silence(&mut self, mut samples: u64) {
        while samples > 0 {
            let now = samples.min(u64::from(SAMPLE_RATE / 10));
            self.quiet.resize(now as usize * BYTES_PER_AUDIO_FRAME, 0);
            self.writer.sound(&self.quiet, self.sound);
            self.sound += now;
            samples -= now;
        }
    }

    fn hear(&mut self, frames: &[u8], handed: Instant) {
        let gap = samples_in(config::RECORD_AUDIO_SLACK);
        let want = self.samples(handed + config::RECORD_AUDIO_LEAD);
        let (quiet, keep) = place(self.sound, want, gap);
        self.silence(quiet);
        if keep {
            self.writer.sound(frames, self.sound);
            self.sound += (frames.len() / BYTES_PER_AUDIO_FRAME) as u64;
        }
    }

    /// Fills the track while the guest says nothing, staying a little behind so that sound on its
    /// way still finds its place.
    fn keep_up(&mut self, now: Instant) {
        let gap = samples_in(config::RECORD_AUDIO_SLACK);
        let want = self.samples(now);
        if want > self.sound + 2 * gap {
            self.silence(want - gap - self.sound);
        }
    }
}

fn samples_in(time: std::time::Duration) -> u64 {
    (time.as_secs_f64() * f64::from(SAMPLE_RATE)) as u64
}

/// The part of the panel a recording shows: upright, without the bars of a reshaped window, with
/// even sides, as the encoder needs them.
fn picture_rect(panel: (u32, u32), turns: u8, logical: Option<(u32, u32)>) -> (u32, u32, u32, u32) {
    let upright = crate::orientation::upright_size(panel, turns);
    let rect = match logical {
        Some(natural) => {
            let shown = crate::orientation::upright_size(natural, turns);
            crate::fill::shown_rect(upright, shown)
        }
        None => (0, 0, upright.0, upright.1),
    };
    (rect.0, rect.1, rect.2 & !1, rect.3 & !1)
}

/// Writes `rect` of the upright picture into `to`, rows `stride` bytes apart, as BGRA.
fn convert(frame: &Frame<'_>, turns: u8, rect: (u32, u32, u32, u32), to: &mut [u8], stride: usize) {
    let (width, height, pixels) = crate::orientation::upright(frame, turns);
    let from_stride = width as usize * BYTES_PER_PIXEL;
    if pixels.len() != from_stride * height as usize {
        return;
    }
    let [red, green, blue] = channel_order(frame.format);
    let (x, row) = (
        rect.0 as usize * BYTES_PER_PIXEL,
        rect.2 as usize * BYTES_PER_PIXEL,
    );
    let rows = pixels
        .chunks_exact(from_stride)
        .skip(rect.1 as usize)
        .take(rect.3 as usize);
    for (from, into) in rows.zip(to.chunks_exact_mut(stride)) {
        let (from, into) = (&from[x..x + row], &mut into[..row]);
        if [red, green, blue] == [2, 1, 0] {
            into.copy_from_slice(from);
            continue;
        }
        let pixels = from.as_chunks::<BYTES_PER_PIXEL>().0;
        for (from, into) in pixels.iter().zip(into.as_chunks_mut::<BYTES_PER_PIXEL>().0) {
            *into = [from[blue], from[green], from[red], u8::MAX];
        }
    }
}

struct Worker {
    screen: Arc<Screen>,
    flags: Arc<Flags>,
    problem: Arc<Mutex<Option<Listener>>>,
    remember: Option<PathBuf>,
    encoder: Option<Encoder>,
    /// The MP4 header of the pieces in `ring`, once the writer has given it.
    header: Option<Arc<Vec<u8>>>,
    /// Track clocks parsed from that header, reused for every fragment.
    scales: Vec<mp4::Timescale>,
    recording: Option<Recording>,
    ring: Ring,
    /// Clips waiting for the second under way, with the moment the pieces must reach.
    clips: Vec<(f64, PathBuf, Answer)>,
    /// A new picture size, and since when it has been that.
    resize: Option<((u32, u32), Instant)>,
    pause: &'static Pause,
}

impl Worker {
    fn run(mut self, receive: &Receiver<Message>) {
        // The frameworks leave objects behind for a pool to free, and this thread has no other.
        while objc2::rc::autoreleasepool(|_| self.turn(receive)) {}
        self.finish();
    }

    /// Takes one message, or wakes by itself; false to end.
    fn turn(&mut self, receive: &Receiver<Message>) -> bool {
        let message = if self.flags.feeding.load(Ordering::SeqCst) {
            receive.recv_timeout(config::RECORD_TICK)
        } else {
            receive.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match message {
            Ok(Message::Frame) | Err(RecvTimeoutError::Timeout) => {}
            Ok(Message::Audio(frames, handed)) => {
                self.flags.queued.fetch_sub(1, Ordering::Relaxed);
                if let Some(encoder) = &mut self.encoder {
                    encoder.hear(&frames, handed);
                }
            }
            Ok(Message::Record(path, answer)) => {
                let _ = answer.send(self.record(path));
            }
            Ok(Message::Stop(answer)) => self.stop(answer),
            Ok(Message::Replay(on, answer)) => {
                let _ = answer.send(self.set_replay(on));
            }
            Ok(Message::Clip(path, answer)) => {
                if self.flags.replay.load(Ordering::SeqCst) {
                    let until = self.so_far();
                    self.clips.push((until, path, answer));
                } else {
                    let _ = answer.send(Err(copy::RECORD_NO_REPLAY.to_owned()));
                }
            }
            Ok(Message::Quit) | Err(RecvTimeoutError::Disconnected) => return false,
        }
        self.feed();
        self.collect();
        if self.pause.paused() {
            self.settle_paused();
        }
        true
    }

    /// Nothing more comes while the guest is paused, so whoever waits gets what there is. The
    /// last second is still in the encoder: it is ended for it, unless a recording goes on.
    fn settle_paused(&mut self) {
        let stopping = self.recording.as_ref().map(|r| r.stopping.is_some());
        if stopping == Some(false) {
            self.settle(f64::INFINITY);
        } else if stopping == Some(true) || !self.clips.is_empty() {
            self.finish();
        }
    }

    /// Whether frames and sound are for the encoder now.
    fn feeding(&self, on: bool) {
        self.flags.feeding.store(on, Ordering::SeqCst);
        self.screen.watch(Watcher::Recorder, on);
    }

    /// Now, in the encoder's time: pieces that reach it hold all that has happened.
    fn so_far(&self) -> f64 {
        match &self.encoder {
            Some(encoder) => (self.pause.now() - encoder.start).as_secs_f64(),
            None => 0.0,
        }
    }

    fn record(&mut self, path: PathBuf) -> Result<(), String> {
        if self.recording.is_some() {
            return Err(copy::RECORD_ALREADY.to_owned());
        }
        self.screen.fresh();
        if self.screen.hold_latest().is_none() {
            return Err(copy::RECORD_NOTHING_SHOWN.to_owned());
        }
        let mut out = Output::create(&path).map_err(|err| copy::file(&path, &err))?;
        if let (Some(_), Some(header)) = (&self.encoder, &self.header) {
            out.append(header).map_err(|err| copy::file(&path, &err))?;
        }
        self.recording = Some(Recording {
            path,
            part: 1,
            out,
            stopping: None,
        });
        self.flags.recording.store(true, Ordering::SeqCst);
        self.feeding(true);
        Ok(())
    }

    fn stop(&mut self, answer: Answer) {
        let until = self.so_far();
        match &mut self.recording {
            Some(recording) if recording.stopping.is_none() => {
                recording.stopping = Some((until, answer));
            }
            _ => {
                let _ = answer.send(Err(copy::RECORD_NOT_RECORDING.to_owned()));
                return;
            }
        }
        // With nothing else wanting the encoder, ending it gives the last of the file at once.
        if !self.flags.replay.load(Ordering::SeqCst) {
            self.finish();
        }
    }

    fn set_replay(&mut self, on: bool) -> Result<(), String> {
        self.flags.replay.store(on, Ordering::SeqCst);
        if on {
            self.feeding(true);
        } else {
            self.ring.clear();
            if self.recording.is_none() {
                self.finish();
            }
        }
        let Some(path) = &self.remember else {
            return Ok(());
        };
        let kept = if on {
            std::fs::write(path, [])
        } else {
            std::fs::remove_file(path).or_else(|err| match err.kind() {
                std::io::ErrorKind::NotFound => Ok(()),
                _ => Err(err),
            })
        };
        kept.map_err(|err| copy::file(path, &err))
    }

    /// Gives the writer the newest frame, or the last one again if the screen has stood still.
    fn feed(&mut self) {
        if !self.flags.feeding.load(Ordering::SeqCst) || self.pause.paused() {
            return;
        }
        let now = self.pause.now();
        let Some(held) = self.screen.hold_latest() else {
            return;
        };
        let turns = self.screen.turns();
        let logical = self.screen.logical();
        let rect = held.with(|frame, _| picture_rect((frame.width, frame.height), turns, logical));
        let size = (rect.2, rect.3);
        if size.0 == 0 || size.1 == 0 {
            return;
        }
        if self.encoder.as_ref().is_some_and(|e| e.size != size) {
            // A window being dragged passes through many sizes: wait for one to stay.
            match self.resize {
                Some((seen, since)) if seen == size => {
                    if since.elapsed() >= config::RECORD_RESIZE_SETTLE {
                        self.reshape();
                    }
                }
                _ => self.resize = Some((size, Instant::now())),
            }
        } else {
            self.resize = None;
        }
        if self.encoder.is_none() {
            match Writer::new(size) {
                Ok(writer) => {
                    // Its time begins at zero again, so older pieces do not go with its own.
                    self.ring.clear();
                    self.header = None;
                    self.scales.clear();
                    self.encoder = Some(Encoder {
                        writer,
                        size,
                        start: now,
                        reached: 0.0,
                        // Due at once.
                        pictured: now - config::RECORD_STILL_FRAME,
                        sound: 0,
                        quiet: Vec::new(),
                        segments: Vec::new(),
                    });
                }
                Err(why) => return self.give_up(&why),
            }
        }
        let Some(encoder) = &mut self.encoder else {
            return;
        };
        // Sound still waiting here has its own place, which silence must not take.
        if self.flags.queued.load(Ordering::Relaxed) == 0 {
            encoder.keep_up(now);
        }
        let since = now - encoder.pictured;
        let fresh = encoder.size == size
            && since >= config::RECORD_FRAME_SPACING
            && encoder.writer.newer(held.serial());
        let at = now - encoder.start;
        if fresh {
            held.with(|frame, _| {
                encoder.writer.picture(held.serial(), at, |to, stride| {
                    convert(frame, turns, rect, to, stride);
                });
            });
            encoder.pictured = now;
        } else if since >= config::RECORD_STILL_FRAME {
            encoder.writer.picture_again(at);
            encoder.pictured = now;
        }
        if let Some(why) = encoder.writer.failed() {
            self.give_up(&why);
        }
    }

    /// Writes and keeps the seconds the writer has finished.
    fn collect(&mut self) {
        let Some(encoder) = &mut self.encoder else {
            return self.settle(f64::INFINITY);
        };
        let mut failed = None;
        encoder.writer.take_into(&mut encoder.segments);
        for segment in encoder.segments.drain(..) {
            let (bytes, header) = match segment {
                Segment::Header(bytes) => (bytes, true),
                Segment::Second(bytes) => (bytes, false),
            };
            if !header {
                // A piece runs for about `RECORD_PIECE` from where it says it begins.
                if let Some(start) = mp4::start(&bytes, &self.scales) {
                    encoder.reached = start + config::RECORD_PIECE.as_secs_f64();
                }
            }
            let replay = !header && self.flags.replay.load(Ordering::SeqCst);
            if let Some(recording) = &mut self.recording
                && failed.is_none()
                && (header || recording.out.length > 0)
                && let Err(err) = recording.out.append(&bytes)
            {
                failed = Some(copy::record_write_failed(
                    &part_path(&recording.path, recording.part),
                    &err,
                ));
            }
            if header {
                self.scales = mp4::timescales(&bytes);
                self.header = Some(Arc::new(bytes));
            } else if replay {
                self.ring.push(
                    Arc::new(bytes),
                    config::RECORD_REPLAY_SECONDS,
                    config::RECORD_REPLAY_MAX_BYTES,
                );
            }
        }
        let reached = encoder.reached;
        if let Some(why) = failed {
            self.end_recording(Some(why));
        }
        self.settle(reached);
    }

    /// Answers whoever waited for the pieces to reach a moment, now that they reach `reached`.
    fn settle(&mut self, reached: f64) {
        if self
            .recording
            .as_ref()
            .and_then(|r| r.stopping.as_ref())
            .is_some_and(|(until, _)| *until <= reached)
        {
            self.end_recording(None);
        }
        let due: Vec<_> = self
            .clips
            .extract_if(.., |(until, ..)| *until <= reached)
            .collect();
        for (_, path, answer) in due {
            let _ = answer.send(self.save(&path));
        }
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let (Some(header), false) = (&self.header, self.ring.seconds.is_empty()) else {
            return Err(copy::RECORD_NOTHING_YET.to_owned());
        };
        // Written beside the target and moved over it once whole.
        let partial = crate::instance::partial(path);
        let written = Output::create(&partial)
            .and_then(|mut out| {
                out.append(header)?;
                self.ring
                    .seconds
                    .iter()
                    .try_for_each(|piece| out.append(piece))
            })
            .and_then(|()| std::fs::rename(&partial, path));
        written.map_err(|err| {
            let _ = std::fs::remove_file(&partial);
            copy::clip_write_failed(path, &err)
        })
    }

    /// Ends the recording; `why` when it ends by itself.
    fn end_recording(&mut self, why: Option<String>) {
        let Some(recording) = self.recording.take() else {
            return;
        };
        self.flags.recording.store(false, Ordering::SeqCst);
        // Stopped before a picture came: no empty file is left, and none is called saved.
        let empty = recording.out.from.is_none();
        if empty {
            let _ = std::fs::remove_file(part_path(&recording.path, recording.part));
        }
        let nothing = (empty && recording.part == 1).then(|| copy::RECORD_NOTHING.to_owned());
        match (recording.stopping, why.or(nothing)) {
            (Some((_, answer)), why) => {
                let _ = answer.send(why.map_or(Ok(()), Err));
            }
            (None, Some(why)) => self.tell(why),
            (None, None) => {}
        }
        if !self.flags.replay.load(Ordering::SeqCst) {
            self.feeding(false);
            // Its own seconds are no longer wanted.
            self.encoder = None;
        }
    }

    fn tell(&self, why: String) {
        log::warn!("{why}");
        if let Some(listener) = lock(&self.problem).as_ref() {
            listener(why);
        }
    }

    /// The encoder failed: nothing more can be recorded.
    fn give_up(&mut self, why: &str) {
        let why = copy::record_failed(why);
        self.encoder = None;
        self.ring.clear();
        self.flags.replay.store(false, Ordering::SeqCst);
        self.feeding(false);
        for (_, _, answer) in self.clips.drain(..) {
            let _ = answer.send(Err(why.clone()));
        }
        self.tell(why.clone());
        self.end_recording(Some(why));
    }

    /// Ends the writer and keeps all it still had, then closes whatever was waiting on it.
    fn finish(&mut self) {
        if let Some(encoder) = &mut self.encoder {
            encoder.writer.finish();
        }
        self.collect();
        self.encoder = None;
        self.settle(f64::INFINITY);
        if !self.flags.replay.load(Ordering::SeqCst) {
            self.end_recording(None);
            self.feeding(false);
        }
    }

    /// The picture changed shape: the file under way is closed and the next one begun, and the
    /// replay buffer starts again, since one video cannot change size.
    fn reshape(&mut self) {
        self.resize = None;
        if let Some(encoder) = &mut self.encoder {
            encoder.writer.finish();
        }
        self.collect();
        self.encoder = None;
        self.settle(f64::INFINITY);
        self.ring.clear();
        if let Some(recording) = &mut self.recording {
            match next_part(&recording.path, recording.part) {
                Ok((part, out)) => (recording.part, recording.out) = (part, out),
                Err(err) => {
                    let why = copy::record_write_failed(&recording.path, &err);
                    self.end_recording(Some(why));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
