//! Saves what the guest shows on its display as a PNG file, refreshed while the guest runs.
//!
//! This is how a display can be looked at before there is a window: point `--frame-dump` at a file and
//! open it. The PNG is written without compression, which needs no library and is fast.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use devices::disk::gpt::crc32;
use devices::virtio::gpu::{BYTES_PER_PIXEL, Frame, FrameSink, FrameSlot};

use crate::config::{FRAME_DUMP_INTERVAL, FRESH_FRAME_WAIT};
use crate::copy;
use crate::shared::{SharedBuffer, SharedPool, lock};

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
/// Eight bits per channel, colour type 2 (RGB), default compression and filter methods, no interlace.
const IHDR_TAIL: [u8; 5] = [8, 2, 0, 0, 0];
const RGB_BYTES: usize = 3;
/// Every row starts with a filter byte; zero means the row is stored as it is.
const FILTER_NONE: u8 = 0;
/// zlib header for "deflate, 32 KiB window, no preset dictionary, fastest".
const ZLIB_HEADER: [u8; 2] = [0x78, 0x01];
/// A stored deflate block holds at most this many bytes.
const STORED_BLOCK_MAX: usize = 0xffff;
const ADLER_MODULUS: u32 = 65_521;

// `VIRTIO_GPU_FORMAT_*` values, grouped by the byte order of their channels.
pub(crate) const FORMATS_BGRX: [u32; 2] = [1, 2];
const FORMATS_XRGB: [u32; 2] = [3, 4];
const FORMATS_XBGR: [u32; 2] = [68, 121];
/// virgl's R8G8B8A8 and R8G8B8X8: red first.
pub(crate) const FORMATS_RGBX: [u32; 2] = [67, 134];

/// Positions of red, green and blue within one four-byte pixel of the given format.
pub(crate) fn channel_order(format: u32) -> [usize; RGB_BYTES] {
    if FORMATS_BGRX.contains(&format) {
        [2, 1, 0]
    } else if FORMATS_XRGB.contains(&format) {
        [1, 2, 3]
    } else if FORMATS_XBGR.contains(&format) {
        [3, 2, 1]
    } else {
        // R8G8B8A8, R8G8B8X8, and the fallback for a format this build does not know.
        [0, 1, 2]
    }
}

fn adler32(bytes: &[u8]) -> u32 {
    let (a, b) = bytes.iter().fold((1u32, 0u32), |(a, b), byte| {
        let a = (a + u32::from(*byte)) % ADLER_MODULUS;
        (a, (b + a) % ADLER_MODULUS)
    });
    b << 16 | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend((data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend(kind);
    out.extend(data);
    let checksum = crc32(&out[start..]);
    out.extend(checksum.to_be_bytes());
}

/// Encodes a frame as an uncompressed RGB PNG. `None` if the frame's size and pixel count disagree.
pub fn png(frame: &Frame<'_>) -> Option<Vec<u8>> {
    let (width, height) = (frame.width as usize, frame.height as usize);
    if width == 0 || frame.pixels.len() != width * height * BYTES_PER_PIXEL {
        return None;
    }
    let order = channel_order(frame.format);
    let mut raw = Vec::with_capacity(height * (1 + width * RGB_BYTES));
    for row in frame.pixels.chunks_exact(width * BYTES_PER_PIXEL) {
        raw.push(FILTER_NONE);
        for pixel in row.as_chunks::<BYTES_PER_PIXEL>().0 {
            raw.extend(order.map(|channel| pixel[channel]));
        }
    }

    let mut zlib = ZLIB_HEADER.to_vec();
    let mut blocks = raw.chunks(STORED_BLOCK_MAX).peekable();
    while let Some(block) = blocks.next() {
        let len = block.len() as u16;
        zlib.push(u8::from(blocks.peek().is_none()));
        zlib.extend(len.to_le_bytes());
        zlib.extend((!len).to_le_bytes());
        zlib.extend(block);
    }
    zlib.extend(adler32(&raw).to_be_bytes());

    let mut header = Vec::new();
    header.extend(frame.width.to_be_bytes());
    header.extend(frame.height.to_be_bytes());
    header.extend(IHDR_TAIL);

    let mut out = PNG_SIGNATURE.to_vec();
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    Some(out)
}

/// Who looks at every frame. While none of them does, frames stay in the renderer.
#[derive(Clone, Copy)]
pub enum Watcher {
    Window = 1,
    Recorder = 2,
    Dump = 4,
}

#[derive(Default)]
struct Demand {
    /// The `Watcher`s looking now, one bit each.
    watching: u8,
    /// One frame is asked for, by `Screen::fresh`.
    asked: bool,
    /// The guest has shown a frame since `latest` that was not read back.
    stale: bool,
    /// Tells the display that frames are wanted.
    wake: Option<Box<dyn Fn() + Send + Sync>>,
}

/// The newest frame the guest has shown, kept so that it can be saved at any time.
#[derive(Default)]
pub struct Screen {
    latest: Mutex<Latest>,
    /// A frame buffer no reader holds any more, refilled by the next frame instead of a new one.
    spare: Mutex<Vec<u8>>,
    /// The frame before the newest. Handed back one frame later than the newest is replaced, by
    /// when the window has nearly always finished uploading it, so that buffers are reused.
    /// `None` only while `keep` recycles the older frame.
    previous: Mutex<Option<Pixels>>,
    /// Memory frames can be read into where the GPU samples it, once the window has a GPU.
    shared: Mutex<Option<Arc<SharedPool>>>,
    /// Called after every new frame, on the thread that delivered it.
    listener: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Likewise, for the recorder (see `record`).
    recorder: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Which way up the picture is shown, in quarter turns (see `orientation`).
    turns: AtomicU8,
    /// The logical display size Android has (natural orientation), if the window gave it one.
    logical: Mutex<Option<(u32, u32)>>,
    demand: Mutex<Demand>,
    /// Told when `Demand::stale` turns false.
    caught_up: Condvar,
    /// Goes up whenever the guest draws, looked at or not.
    drawn: AtomicU64,
}

/// A frame's bytes: in a `Vec`, or in memory the GPU reads where it lies.
#[derive(Clone)]
enum Pixels {
    Owned(Arc<Vec<u8>>),
    Shared(Arc<SharedBuffer>),
}

enum IncomingPixels<'a> {
    Owned(Vec<u8>),
    Copy { spare: Vec<u8>, bytes: &'a [u8] },
    Shared(Arc<SharedBuffer>),
}

impl Default for Pixels {
    fn default() -> Self {
        Self::Owned(Arc::default())
    }
}

impl Pixels {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Owned(pixels) => pixels,
            Self::Shared(buffer) => buffer.bytes(),
        }
    }
}

fn recycle_owned(pixels: Option<Pixels>) -> Vec<u8> {
    match pixels {
        Some(Pixels::Owned(pixels)) => Arc::try_unwrap(pixels).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// A shared buffer on loan to the device, to be read into and then shown.
struct Lent {
    buffer: Arc<SharedBuffer>,
    width: u32,
    height: u32,
}

impl FrameSlot for Lent {
    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the pool lent this buffer to no one else, and it is shown only after the read
        // that fills it is done (`present_slot`), so this is its only holder but the pool.
        unsafe { self.buffer.bytes_mut() }
    }
}

/// A frame kept for later (see `Screen::hold_latest`).
pub struct HeldFrame(Latest);

impl HeldFrame {
    /// Which frame this is, counting from the first.
    pub fn serial(&self) -> u64 {
        self.0.serial
    }

    /// Lets `look` see the frame and the shared buffer it lies in, if it does.
    pub fn with<R>(&self, look: impl FnOnce(&Frame<'_>, Option<&Arc<SharedBuffer>>) -> R) -> R {
        let held = &self.0;
        let buffer = match &held.pixels {
            Pixels::Shared(buffer) => Some(buffer),
            Pixels::Owned(_) => None,
        };
        let frame = Frame {
            width: held.width,
            height: held.height,
            format: held.format,
            pixels: held.pixels.bytes(),
        };
        look(&frame, buffer)
    }
}

/// Tells whoever asks the guest about what it shows (which app is in front, which way up) when
/// that may have changed: only after it drew something. Asking anyway kept an idle guest busy.
pub struct Changes {
    screen: Option<Arc<Screen>>,
    seen: Option<u64>,
    /// The guest drew just before the last time, so the change may have come after it.
    again: bool,
}

impl Changes {
    /// Without a screen every time is worth asking.
    pub fn on(screen: Option<Arc<Screen>>) -> Self {
        Self {
            screen,
            seen: None,
            again: false,
        }
    }

    /// Whether to ask now.
    pub fn due(&mut self) -> bool {
        let Some(screen) = &self.screen else {
            return true;
        };
        let now = Some(screen.drawn.load(Ordering::Relaxed));
        let drew = std::mem::replace(&mut self.seen, now) != now;
        std::mem::replace(&mut self.again, drew) || drew
    }

    /// The guest did not answer (it is starting, say): the next time is due in any case.
    pub fn missed(&mut self) {
        self.again = true;
    }
}

#[derive(Default, Clone)]
struct Latest {
    width: u32,
    height: u32,
    format: u32,
    /// Shared, so readers copy or encode it without holding the lock the device thread needs.
    pixels: Pixels,
    /// Counts frames, so that a reader can tell whether it has seen this one. Zero: none yet.
    serial: u64,
}

impl FrameSink for Screen {
    fn present(&self, frame: &Frame<'_>) {
        let pixels =
            std::mem::take(&mut *self.spare.lock().unwrap_or_else(PoisonError::into_inner));
        let old = self.keep(
            frame.width,
            frame.height,
            frame.format,
            IncomingPixels::Copy {
                spare: pixels,
                bytes: frame.pixels,
            },
        );
        *self.spare.lock().unwrap_or_else(PoisonError::into_inner) = old;
    }

    fn present_owned(&self, width: u32, height: u32, format: u32, pixels: Vec<u8>) -> Vec<u8> {
        self.keep(width, height, format, IncomingPixels::Owned(pixels))
    }

    fn slot(&self, width: u32, height: u32) -> Option<Box<dyn FrameSlot>> {
        let pool = lock(&self.shared).clone()?;
        let buffer = pool.acquire(width, height)?;
        Some(Box::new(Lent {
            buffer,
            width,
            height,
        }))
    }

    fn present_slot(&self, slot: Box<dyn FrameSlot>, format: u32) {
        let slot: Box<dyn std::any::Any> = slot;
        let Ok(lent) = slot.downcast::<Lent>() else {
            return;
        };
        let Lent {
            buffer,
            width,
            height,
        } = *lent;
        let _ = self.keep(width, height, format, IncomingPixels::Shared(buffer));
    }

    fn wanted(&self) -> bool {
        self.drawn.fetch_add(1, Ordering::Relaxed);
        let mut demand = lock(&self.demand);
        let wanted = demand.watching != 0 || demand.asked;
        demand.stale |= !wanted;
        wanted
    }

    fn on_wanted(&self, wake: Box<dyn Fn() + Send + Sync>) {
        lock(&self.demand).wake = Some(wake);
    }
}

impl Screen {
    /// `who` looks at every frame from now on, or no longer does. The first one to look gets the
    /// frame shown now soon after.
    pub fn watch(&self, who: Watcher, on: bool) {
        let mut demand = lock(&self.demand);
        if on {
            demand.watching |= who as u8;
        } else {
            demand.watching &= !(who as u8);
        }
        if let (true, true, Some(wake)) = (on, demand.stale, &demand.wake) {
            wake();
        }
    }

    /// Waits for the frame shown now, where nobody was looking and an older one is held.
    pub fn fresh(&self) {
        let mut demand = lock(&self.demand);
        if !demand.stale {
            return;
        }
        let Some(wake) = &demand.wake else {
            return;
        };
        wake();
        demand.asked = true;
        // Not in time: the older frame has to do.
        let (mut demand, _) = self
            .caught_up
            .wait_timeout_while(demand, FRESH_FRAME_WAIT, |demand| demand.stale)
            .unwrap_or_else(PoisonError::into_inner);
        demand.asked = false;
    }

    /// Makes the incoming frame the newest and tells the listener. An unshared older owned frame
    /// supplies the `Arc` allocation for the new frame. Copied frames fill it directly; owned
    /// frames return the displaced bytes for reuse.
    fn keep(&self, width: u32, height: u32, format: u32, incoming: IncomingPixels<'_>) -> Vec<u8> {
        self.drawn.fetch_add(1, Ordering::Relaxed);
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        let mut previous = self.previous.lock().unwrap_or_else(PoisonError::into_inner);
        let older = previous.take();
        let (pixels, recycled) = match incoming {
            IncomingPixels::Owned(pixels) => match (pixels, older) {
                (pixels, Some(Pixels::Owned(mut old))) => {
                    if let Some(old_pixels) = Arc::get_mut(&mut old) {
                        let recycled = std::mem::replace(old_pixels, pixels);
                        (Pixels::Owned(old), recycled)
                    } else {
                        let recycled = Arc::try_unwrap(old).unwrap_or_default();
                        (Pixels::Owned(Arc::new(pixels)), recycled)
                    }
                }
                (pixels, older) => (Pixels::Owned(Arc::new(pixels)), recycle_owned(older)),
            },
            IncomingPixels::Copy { mut spare, bytes } => match older {
                Some(Pixels::Owned(mut old)) => {
                    if let Some(old_pixels) = Arc::get_mut(&mut old) {
                        old_pixels.clear();
                        old_pixels.extend_from_slice(bytes);
                        (Pixels::Owned(old), spare)
                    } else {
                        spare.clear();
                        spare.extend_from_slice(bytes);
                        let recycled = Arc::try_unwrap(old).unwrap_or_default();
                        (Pixels::Owned(Arc::new(spare)), recycled)
                    }
                }
                older => {
                    spare.clear();
                    spare.extend_from_slice(bytes);
                    (Pixels::Owned(Arc::new(spare)), recycle_owned(older))
                }
            },
            IncomingPixels::Shared(buffer) => (Pixels::Shared(buffer), recycle_owned(older)),
        };
        latest.width = width;
        latest.height = height;
        latest.format = format;
        let old = std::mem::replace(&mut latest.pixels, pixels);
        latest.serial += 1;
        *previous = Some(old);
        drop(previous);
        drop(latest);
        lock(&self.demand).stale = false;
        self.caught_up.notify_all();
        let listener = self.listener.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(listener) = listener.as_ref() {
            listener();
        }
        if let Some(recorder) = lock(&self.recorder).as_ref() {
            recorder();
        }
        recycled
    }

    /// Has `listener` called after every new frame. It runs on a device thread, so it should only
    /// pass the news on.
    pub fn on_frame(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self.listener.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(listener));
    }

    /// `on_frame` for the recorder, which has a place of its own beside the window's.
    pub fn on_record(&self, listener: impl Fn() + Send + Sync + 'static) {
        *lock(&self.recorder) = Some(Box::new(listener));
    }

    /// Which way up the picture is shown, in quarter turns (see `orientation`).
    pub fn turns(&self) -> u8 {
        self.turns.load(Ordering::SeqCst)
    }

    pub fn set_turns(&self, turns: u8) {
        self.turns.store(turns, Ordering::SeqCst);
    }

    /// The logical display size Android has (natural orientation), so that screenshots hold only
    /// the part of the panel it draws into.
    pub fn set_logical(&self, logical: Option<(u32, u32)>) {
        *lock(&self.logical) = logical;
    }

    pub fn logical(&self) -> Option<(u32, u32)> {
        *lock(&self.logical)
    }

    /// The newest frame, kept as it is for as long as the handle lives (its buffer is not reused
    /// for later frames meanwhile). `None` if the guest has not shown anything yet.
    pub fn hold_latest(&self) -> Option<HeldFrame> {
        let latest = self.snapshot();
        (latest.serial != 0).then_some(HeldFrame(latest))
    }

    /// Lets frames be read into memory the GPU samples as it lies, from `pool`; `None` stops it.
    pub fn set_shared(&self, pool: Option<Arc<SharedPool>>) {
        *lock(&self.shared) = pool;
    }

    /// Saves the newest frame as a PNG and returns its number, or zero, saving nothing, if the guest
    /// has not shown anything yet. With a `logical` display size, only the part of the panel
    /// Android draws it into is saved.
    fn save_latest(&self, path: &Path, logical: Option<(u32, u32)>) -> std::io::Result<u64> {
        self.fresh();
        let (image, serial) = {
            let latest = self.snapshot();
            let panel = Frame {
                width: latest.width,
                height: latest.height,
                format: latest.format,
                pixels: latest.pixels.bytes(),
            };
            // Saved upright, as the window shows it.
            let turns = self.turns();
            let (mut width, mut height, mut pixels) = crate::orientation::upright(&panel, turns);
            if let Some(natural) = logical {
                let shown = crate::orientation::upright_size(natural, turns);
                let rect = crate::fill::shown_rect((width, height), shown);
                if let Some(part) = crop(&pixels, (width, height), rect) {
                    (width, height, pixels) = (rect.2, rect.3, part.into());
                }
            }
            let image = png(&Frame {
                width,
                height,
                format: latest.format,
                pixels: &pixels,
            });
            (image, latest.serial)
        };
        let Some(image) = image else {
            return Ok(0);
        };
        // Written beside the target and renamed over it, so a viewer never reads half a file.
        let partial = crate::instance::partial(path);
        std::fs::write(&partial, image)?;
        std::fs::rename(&partial, path)?;
        Ok(serial)
    }

    /// Saves the newest frame, the whole panel, as a PNG. `Ok(false)` if the guest has not shown
    /// anything yet.
    pub fn save(&self, path: &Path) -> std::io::Result<bool> {
        Ok(self.save_latest(path, None)? != 0)
    }

    /// `save`, without the bars around the picture in a reshaped window.
    pub fn save_picture(&self, path: &Path) -> std::io::Result<bool> {
        let logical = *lock(&self.logical);
        Ok(self.save_latest(path, logical)? != 0)
    }

    /// The newest frame, the lock held only long enough to share it.
    fn snapshot(&self) -> Latest {
        self.latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn serial(&self) -> u64 {
        let latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        latest.serial
    }
}

/// The pixels of `rect` (x, y, width, height) in a picture of `size`. `None` when that is the
/// whole picture, or when the pixels do not hold it.
fn crop(pixels: &[u8], size: (u32, u32), rect: (u32, u32, u32, u32)) -> Option<Vec<u8>> {
    let (x, y, width, height) = rect;
    let stride = size.0 as usize * BYTES_PER_PIXEL;
    if (width, height) == size || pixels.len() != stride * size.1 as usize {
        return None;
    }
    let (left, row) = (
        x as usize * BYTES_PER_PIXEL,
        width as usize * BYTES_PER_PIXEL,
    );
    let rows = pixels
        .chunks_exact(stride)
        .skip(y as usize)
        .take(height as usize);
    Some(
        rows.flat_map(|line| &line[left..left + row])
            .copied()
            .collect(),
    )
}

/// Keeps the file at `path` showing the panel of `screen`, checking every `FRAME_DUMP_INTERVAL`, for as
/// long as the screen exists.
pub fn spawn_dump(screen: &Arc<Screen>, path: PathBuf) -> std::io::Result<()> {
    screen.watch(Watcher::Dump, true);
    let screen = Arc::downgrade(screen);
    let dump = move || {
        let mut saved = 0;
        loop {
            std::thread::sleep(FRAME_DUMP_INTERVAL);
            let Some(screen) = screen.upgrade() else {
                break;
            };
            if screen.serial() == saved {
                continue;
            }
            // The whole panel, whatever shape the window is.
            match screen.save_latest(&path, None) {
                Ok(serial) => saved = serial,
                Err(err) => log::warn!("{}", copy::file(&path, &err)),
            }
        }
    };
    std::thread::Builder::new()
        .name(copy::FRAME_DUMP_THREAD.into())
        .spawn(dump)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::*;

    const FORMAT_BGRX: u32 = 2;
    const FORMAT_RGBA: u32 = 67;

    fn frame(format: u32, width: u32, height: u32, pixels: &[u8]) -> Frame<'_> {
        Frame {
            width,
            height,
            format,
            pixels,
        }
    }

    #[test]
    fn the_guest_is_asked_after_it_drew_and_once_more_then_left_alone() {
        let screen = Arc::new(Screen::default());
        let mut changes = Changes::on(Some(Arc::clone(&screen)));
        assert!(changes.due() && changes.due());
        assert!(!changes.due());
        screen.present(&frame(FORMAT_BGRX, 1, 1, &[0; 4]));
        assert!(changes.due() && changes.due() && !changes.due());
        // Nobody looks at the frame: it is not fetched, but it was drawn.
        assert!(!screen.wanted());
        assert!(changes.due() && changes.due() && !changes.due());
        changes.missed();
        assert!(changes.due() && !changes.due());
        assert!(Changes::on(None).due());
    }

    #[test]
    fn screen_saves_whichever_frame_came_last() {
        let screen = Screen::default();
        let path =
            std::env::temp_dir().join(format!("proteus-screen-test-{}.png", std::process::id()));
        assert!(!screen.save(&path).unwrap());
        assert!(!path.exists());

        let first = [9, 9, 9, 0];
        let last = [1, 2, 3, 0];
        screen.present(&frame(FORMAT_RGBA, 1, 1, &first));
        screen.present(&frame(FORMAT_RGBA, 1, 1, &last));
        assert_eq!(screen.serial(), 2);
        assert_eq!(screen.save_latest(&path, None).unwrap(), 2);
        let saved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(saved, png(&frame(FORMAT_RGBA, 1, 1, &last)).unwrap());
    }

    #[test]
    fn unheld_owned_frames_reuse_arc_allocations() {
        let screen = Screen::default();
        let show = |byte| screen.present(&frame(FORMAT_RGBA, 1, 1, &[byte; 4]));
        let owned = |screen: &Screen| {
            let latest = screen.latest.lock().unwrap();
            match &latest.pixels {
                Pixels::Owned(pixels) => Arc::as_ptr(pixels),
                Pixels::Shared(_) => panic!("expected an owned frame"),
            }
        };
        show(1);
        show(2);
        let first = owned(&screen);
        show(3);
        show(4);
        assert_eq!(owned(&screen), first);
        assert!(screen.spare.lock().unwrap().is_empty());
    }

    #[test]
    fn owned_frames_recycle_buffers_without_changing_pixels() {
        let screen = Screen::default();
        let first = screen.present_owned(1, 1, FORMAT_RGBA, vec![1, 2, 3, 4]);
        assert!(first.is_empty());
        let second = screen.present_owned(1, 1, FORMAT_RGBA, vec![5, 6, 7, 8]);
        assert!(second.is_empty());
        let third = screen.present_owned(1, 1, FORMAT_RGBA, vec![9, 10, 11, 12]);
        assert_eq!(third, vec![1, 2, 3, 4]);
        let held = screen.hold_latest().unwrap();
        held.with(|frame, _| assert_eq!(frame.pixels, &[9u8, 10, 11, 12]));
    }

    #[test]
    fn held_owned_frames_keep_their_bytes() {
        let screen = Screen::default();
        screen.present(&frame(FORMAT_RGBA, 1, 1, &[7; 4]));
        let held = screen.hold_latest().unwrap();
        for byte in 8u8..20 {
            screen.present(&frame(FORMAT_RGBA, 1, 1, &[byte; 4]));
        }
        held.with(|frame, _| assert_eq!(frame.pixels, &[7u8; 4]));
    }

    #[test]
    fn frames_are_wanted_while_watched_and_a_screenshot_fetches_the_one_it_missed() {
        let screen = Arc::new(Screen::default());
        let shows = |byte: u8| screen.present(&frame(FORMAT_RGBA, 1, 1, &[byte; 4]));
        let latest = || {
            screen
                .hold_latest()
                .map(|held| held.with(|f, _| f.pixels[0]))
        };
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&wakes);
        screen.on_wanted(Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        // Nothing was missed yet, so there is nothing to wait for.
        screen.fresh();
        assert!(!screen.wanted());
        // Two watch, and one stops: still wanted.
        screen.watch(Watcher::Window, true);
        assert_eq!(wakes.load(Ordering::SeqCst), 1, "for the frame missed");
        screen.watch(Watcher::Recorder, true);
        screen.watch(Watcher::Window, false);
        assert!(screen.wanted());
        shows(1);
        screen.watch(Watcher::Recorder, false);
        assert!(!screen.wanted());
        // A display that answers its wake as the real one does, from another thread.
        std::thread::scope(|scope| {
            let (wake, woken) = std::sync::mpsc::channel();
            screen.on_wanted(Box::new(move || {
                let _ = wake.send(());
            }));
            let (screen, shows) = (&screen, &shows);
            scope.spawn(move || {
                woken.recv().unwrap();
                assert!(screen.wanted());
                shows(2);
            });
            screen.fresh();
        });
        assert_eq!(latest(), Some(2));
        assert!(!screen.wanted(), "asked for once");
        // One that never answers holds nobody up for good.
        let began = std::time::Instant::now();
        screen.fresh();
        assert!(began.elapsed() < 2 * FRESH_FRAME_WAIT);
        assert_eq!(latest(), Some(2));
    }

    #[test]
    fn a_screenshot_holds_only_what_android_draws_into() {
        let screen = Screen::default();
        let path =
            std::env::temp_dir().join(format!("proteus-crop-test-{}.png", std::process::id()));
        // A 2x4 panel whose pixels are numbered row by row.
        let pixels: Vec<u8> = (0..8).flat_map(|n| [n, n, n, 0]).collect();
        screen.present(&frame(FORMAT_RGBA, 2, 4, &pixels));
        let saved = |logical| {
            screen.set_logical(logical);
            assert!(screen.save_picture(&path).unwrap());
            std::fs::read(&path).unwrap()
        };
        let whole = png(&frame(FORMAT_RGBA, 2, 4, &pixels)).unwrap();
        assert_eq!(saved(None), whole);
        assert_eq!(saved(Some((2, 4))), whole);
        let middle = png(&frame(FORMAT_RGBA, 2, 2, &pixels[8..24])).unwrap();
        assert_eq!(saved(Some((2, 2))), middle);
        // A script's screenshot stays whole: it reads the places it taps from it.
        assert!(screen.save(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), whole);
        // Turned sideways: the same natural size, cut out of the upright picture.
        screen.set_turns(1);
        let turned: Vec<u8> = [3, 5, 2, 4].iter().flat_map(|&n| [n, n, n, 0]).collect();
        assert_eq!(
            saved(Some((2, 2))),
            png(&frame(FORMAT_RGBA, 2, 2, &turned)).unwrap()
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn frames_read_into_shared_memory_are_shown_and_left_alone_while_held() {
        use crate::config::SHARED_FRAME_SLOTS;

        let screen = Screen::default();
        let Some(pool) = SharedPool::new() else {
            eprintln!("no GPU; test skipped");
            return;
        };
        assert!(screen.slot(64, 32).is_none(), "no pool offered yet");
        screen.set_shared(Some(Arc::new(pool)));
        let show = |fill: u8| {
            let mut slot = screen.slot(64, 32).unwrap();
            slot.bytes().fill(fill);
            screen.present_slot(slot, FORMAT_BGRX);
        };
        show(7);
        let seen = screen.hold_latest().map(|held| {
            held.with(|frame, _| {
                (
                    frame.width,
                    frame.height,
                    frame.format,
                    frame.pixels.to_vec(),
                )
            })
        });
        assert_eq!(seen, Some((64, 32, FORMAT_BGRX, vec![7; 64 * 32 * 4])));
        // A reader holding the frame keeps it intact however many frames follow.
        let held = screen
            .hold_latest()
            .map(|held| held.with(|_, buffer| buffer.cloned()))
            .unwrap()
            .expect("the frame is in shared memory");
        for _ in 0..SHARED_FRAME_SLOTS * 2 {
            show(9);
        }
        assert!(held.bytes().iter().all(|byte| *byte == 7));
        assert_eq!(screen.serial(), 1 + SHARED_FRAME_SLOTS as u64 * 2);
        // When every buffer is held, the device falls back to a `Vec` instead of waiting.
        let lent: Vec<_> = std::iter::from_fn(|| screen.slot(64, 32)).collect();
        assert!(
            lent.len() < SHARED_FRAME_SLOTS,
            "the shown frames are not lent"
        );
        drop(lent);
        assert!(
            screen.slot(64, 32).is_some(),
            "an unshown slot is lent again"
        );
        screen.set_shared(None);
        assert!(screen.slot(64, 32).is_none());
    }

    #[test]
    fn adler32_matches_the_published_check_value() {
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
        assert_eq!(adler32(b""), 1);
    }

    #[test]
    fn channels_are_reordered_to_rgb() {
        // One pixel that is red=1, green=2, blue=3 in each layout.
        assert_eq!(
            channel_order(FORMAT_BGRX).map(|at| [3, 2, 1, 0][at]),
            [1, 2, 3]
        );
        assert_eq!(channel_order(4).map(|at| [0, 1, 2, 3][at]), [1, 2, 3]);
        assert_eq!(channel_order(68).map(|at| [0, 3, 2, 1][at]), [1, 2, 3]);
        assert_eq!(
            channel_order(FORMAT_RGBA).map(|at| [1, 2, 3, 0][at]),
            [1, 2, 3]
        );
    }

    #[test]
    fn png_has_the_expected_chunks_and_pixel_bytes() {
        // 2x1, BGRX: a red pixel then a blue one.
        let image = png(&frame(FORMAT_BGRX, 2, 1, &[0, 0, 255, 0, 255, 0, 0, 0])).unwrap();
        assert_eq!(&image[..8], PNG_SIGNATURE);
        assert_eq!(&image[12..16], b"IHDR");
        assert_eq!(&image[16..24], [0, 0, 0, 2, 0, 0, 0, 1]);
        let idat = image
            .windows(4)
            .position(|window| window == b"IDAT")
            .unwrap();
        // zlib header, final stored block of 7 bytes, then filter byte and two RGB pixels.
        assert_eq!(
            &image[idat + 4..idat + 11],
            [0x78, 0x01, 1, 7, 0, 0xf8, 0xff]
        );
        assert_eq!(&image[idat + 11..idat + 18], [0, 255, 0, 0, 0, 0, 255]);
        assert_eq!(&image[image.len() - 8..image.len() - 4], b"IEND");
    }

    #[test]
    fn frames_whose_size_does_not_match_their_pixels_are_refused() {
        assert!(png(&frame(FORMAT_BGRX, 2, 2, &[0; 12])).is_none());
        assert!(png(&frame(FORMAT_BGRX, 0, 0, &[])).is_none());
    }

    /// A PNG reader that was not written here must accept the file and see the same pixels.
    #[test]
    fn python_reads_back_a_frame_larger_than_one_deflate_block() {
        let (width, height) = (200u32, 150u32);
        let pixels: Vec<u8> = (0..width * height)
            .flat_map(|n| [(n % 251) as u8, (n % 241) as u8, (n % 239) as u8, 0])
            .collect();
        let image = png(&frame(FORMAT_RGBA, width, height, &pixels)).unwrap();
        // Checks every chunk's CRC, inflates the data, and prints width, height and a digest of the rows.
        let script = "import sys,zlib,struct,hashlib\n\
            d=sys.stdin.buffer.read(); assert d[:8]==bytes([137,80,78,71,13,10,26,10]); p=8; idat=b''\n\
            while p<len(d):\n\
            \x20n,=struct.unpack('>I',d[p:p+4]); t=d[p+4:p+8]; b=d[p+8:p+8+n]\n\
            \x20assert zlib.crc32(t+b)==struct.unpack('>I',d[p+8+n:p+12+n])[0]\n\
            \x20if t==b'IHDR': w,h=struct.unpack('>II',b[:8])\n\
            \x20if t==b'IDAT': idat+=b\n\
            \x20p+=12+n\n\
            raw=zlib.decompress(idat); assert len(raw)==h*(1+3*w)\n\
            rows=b''.join(raw[i*(1+3*w)+1:(i+1)*(1+3*w)] for i in range(h))\n\
            print(w,h,hashlib.sha256(rows).hexdigest())";
        let child = Command::new("python3")
            .args(["-I", "-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn();
        let Ok(mut child) = child else {
            eprintln!("python3 is not installed; PNG compatibility test skipped");
            return;
        };
        let mut stdin = child.stdin.take().unwrap();
        let writer = std::thread::spawn(move || stdin.write_all(&image));
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap().unwrap();
        assert!(output.status.success());
        let rgb: Vec<u8> = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect();
        let digest = Command::new("python3")
            .args([
                "-I",
                "-c",
                "import sys,hashlib;print(hashlib.sha256(sys.stdin.buffer.read()).hexdigest())",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                child.stdin.take().unwrap().write_all(&rgb)?;
                child.wait_with_output()
            })
            .unwrap();
        let expected = format!(
            "{width} {height} {}",
            String::from_utf8_lossy(&digest.stdout).trim()
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}
