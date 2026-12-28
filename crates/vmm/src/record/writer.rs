//! The Mac's encoder: `AVAssetWriter` in its segmented mode, which hands back fragmented MP4 in
//! memory, H.264 from the hardware encoder and AAC.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use block2::RcBlock;
use devices::virtio::snd::{CHANNELS, SAMPLE_RATE};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAssetSegmentType, AVAssetWriter, AVAssetWriterDelegate, AVAssetWriterInput,
    AVAssetWriterInputPixelBufferAdaptor, AVAssetWriterStatus, AVFileTypeProfileMPEG4AppleHLS,
    AVMediaTypeAudio, AVMediaTypeVideo, AVVideoAllowFrameReorderingKey, AVVideoAverageBitRateKey,
    AVVideoCodecKey, AVVideoCodecTypeH264, AVVideoCompressionPropertiesKey,
    AVVideoExpectedSourceFrameRateKey, AVVideoHeightKey, AVVideoMaxKeyFrameIntervalDurationKey,
    AVVideoWidthKey,
};
use objc2_core_audio_types::{
    AudioStreamBasicDescription, kAudioFormatFlagIsPacked, kAudioFormatFlagIsSignedInteger,
    kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescriptionCreate, CMAudioSampleBufferCreateReadyWithPacketDescriptions,
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime, kCMBlockBufferAssureMemoryNowFlag,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{
    NSData, NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSString, ns_string,
};

use crate::config;
use crate::copy;
use crate::shared::lock;

/// A piece of the MP4: first its header, then one for every `RECORD_PIECE` of the recording.
pub enum Segment {
    Header(Vec<u8>),
    Second(Vec<u8>),
}

type Outbox = Arc<Mutex<Vec<Segment>>>;

define_class!(
    // SAFETY: `NSObject` has no rules for subclasses, and `Sink` has no `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = Outbox]
    struct Sink;

    // SAFETY: `NSObjectProtocol` asks nothing of its own.
    unsafe impl NSObjectProtocol for Sink {}

    // SAFETY: the signature is the protocol's, and the outbox may be used from any thread.
    unsafe impl AVAssetWriterDelegate for Sink {
        #[unsafe(method(assetWriter:didOutputSegmentData:segmentType:))]
        fn output(&self, _writer: &AVAssetWriter, data: &NSData, kind: AVAssetSegmentType) {
            let bytes = data.to_vec();
            lock(self.ivars()).push(if kind == AVAssetSegmentType::Initialization {
                Segment::Header(bytes)
            } else {
                Segment::Second(bytes)
            });
        }
    }
);

fn time(value: Duration) -> CMTime {
    // SAFETY: a plain value with a positive timescale.
    unsafe { CMTime::new(value.as_micros() as i64, 1_000_000) }
}

fn sample_time(samples: u64) -> CMTime {
    // SAFETY: as above.
    unsafe { CMTime::new(samples as i64, SAMPLE_RATE as i32) }
}

fn dictionary(entries: &[(&NSString, &AnyObject)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let (keys, values): (Vec<&NSString>, Vec<&AnyObject>) = entries.iter().copied().unzip();
    NSDictionary::from_slices(&keys, &values)
}

pub struct Writer {
    writer: Retained<AVAssetWriter>,
    video: Retained<AVAssetWriterInput>,
    pixels: Retained<AVAssetWriterInputPixelBufferAdaptor>,
    audio: Retained<AVAssetWriterInput>,
    format: CFRetained<CMFormatDescription>,
    outbox: Outbox,
    /// The writer's delegate is not retained by it.
    _sink: Retained<Sink>,
    size: (u32, u32),
    /// The last picture appended, for a screen that stands still, and its frame's number.
    last: Option<CFRetained<CVPixelBuffer>>,
    serial: u64,
    finished: bool,
}

fn audio_format() -> Result<CFRetained<CMFormatDescription>, String> {
    let bytes = u32::from(CHANNELS) * size_of::<i16>() as u32;
    let mut description = AudioStreamBasicDescription {
        mSampleRate: f64::from(SAMPLE_RATE),
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
        mBytesPerPacket: bytes,
        mFramesPerPacket: 1,
        mBytesPerFrame: bytes,
        mChannelsPerFrame: CHANNELS.into(),
        mBitsPerChannel: i16::BITS,
        mReserved: 0,
    };
    let mut format: *const CMFormatDescription = ptr::null();
    // SAFETY: the description and the out pointer live through the call; no layout or cookie.
    let status = unsafe {
        CMAudioFormatDescriptionCreate(
            None,
            NonNull::from(&mut description),
            0,
            ptr::null(),
            0,
            ptr::null(),
            None,
            NonNull::from(&mut format),
        )
    };
    let format = NonNull::new(format.cast_mut()).ok_or_else(|| copy::record_status(status))?;
    // SAFETY: a "create" function hands over one reference.
    Ok(unsafe { CFRetained::from_raw(format) })
}

impl Writer {
    pub fn new(size: (u32, u32)) -> Result<Self, String> {
        let type_class =
            AnyClass::get(c"UTType").ok_or_else(|| copy::RECORD_STOPPED_WORKING.to_owned())?;
        // SAFETY: `+[UTType typeWithIdentifier:]` returns an optional object.
        let mpeg4: Option<Retained<AnyObject>> =
            unsafe { msg_send![type_class, typeWithIdentifier: ns_string!("public.mpeg-4")] };
        let mpeg4 = mpeg4.ok_or_else(|| copy::RECORD_STOPPED_WORKING.to_owned())?;
        // SAFETY: `initWithContentType:` takes a `UTType`, which is what `mpeg4` is.
        let writer: Retained<AVAssetWriter> =
            unsafe { msg_send![AVAssetWriter::alloc(), initWithContentType: &*mpeg4] };

        let (width, height) = (NSNumber::new_u32(size.0), NSNumber::new_u32(size.1));
        let rate = NSNumber::new_u32(config::RECORD_MAX_FPS);
        let bits = NSNumber::new_u32(config::record_video_bits(size));
        let key_every = NSNumber::new_f64(config::RECORD_PIECE.as_secs_f64());
        let no = NSNumber::new_bool(false);
        let format_id = NSNumber::new_u32(kAudioFormatMPEG4AAC);
        let sample_rate = NSNumber::new_u32(SAMPLE_RATE);
        let channels = NSNumber::new_u32(CHANNELS.into());
        let audio_bits = NSNumber::new_u32(config::RECORD_AUDIO_BITS);
        // SAFETY: the keys are the framework's own constants, each with a value of its type; the
        // audio keys are strings equal to their names.
        unsafe {
            let (Some(video_type), Some(audio_type), Some(h264), Some(profile)) = (
                AVMediaTypeVideo,
                AVMediaTypeAudio,
                AVVideoCodecTypeH264,
                AVFileTypeProfileMPEG4AppleHLS,
            ) else {
                return Err(copy::RECORD_STOPPED_WORKING.to_owned());
            };
            let (Some(codec_key), Some(width_key), Some(height_key), Some(compression_key)) = (
                AVVideoCodecKey,
                AVVideoWidthKey,
                AVVideoHeightKey,
                AVVideoCompressionPropertiesKey,
            ) else {
                return Err(copy::RECORD_STOPPED_WORKING.to_owned());
            };
            let (Some(bits_key), Some(key_key), Some(rate_key), Some(reorder_key)) = (
                AVVideoAverageBitRateKey,
                AVVideoMaxKeyFrameIntervalDurationKey,
                AVVideoExpectedSourceFrameRateKey,
                AVVideoAllowFrameReorderingKey,
            ) else {
                return Err(copy::RECORD_STOPPED_WORKING.to_owned());
            };
            let compression = dictionary(&[
                (bits_key, &bits),
                (key_key, &key_every),
                (rate_key, &rate),
                (reorder_key, &no),
            ]);
            let video_settings = dictionary(&[
                (codec_key, h264),
                (width_key, &width),
                (height_key, &height),
                (compression_key, &compression),
            ]);
            let audio_settings = dictionary(&[
                (ns_string!("AVFormatIDKey"), &format_id),
                (ns_string!("AVSampleRateKey"), &sample_rate),
                (ns_string!("AVNumberOfChannelsKey"), &channels),
                (ns_string!("AVEncoderBitRateKey"), &audio_bits),
            ]);
            let video = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                video_type,
                Some(&video_settings),
            );
            let audio = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                audio_type,
                Some(&audio_settings),
            );
            video.setExpectsMediaDataInRealTime(true);
            audio.setExpectsMediaDataInRealTime(true);
            let pixels = AVAssetWriterInputPixelBufferAdaptor::assetWriterInputPixelBufferAdaptorWithAssetWriterInput_sourcePixelBufferAttributes(&video, None);

            let outbox = Outbox::default();
            let sink = Sink::alloc().set_ivars(Arc::clone(&outbox));
            let sink: Retained<Sink> = msg_send![super(sink), init];
            writer.setOutputFileTypeProfile(Some(profile));
            writer.setPreferredOutputSegmentInterval(time(config::RECORD_PIECE));
            writer.setInitialSegmentStartTime(time(Duration::ZERO));
            writer.setDelegate(Some(ProtocolObject::from_ref(&*sink)));
            if !writer.canAddInput(&video) || !writer.canAddInput(&audio) {
                return Err(copy::RECORD_STOPPED_WORKING.to_owned());
            }
            writer.addInput(&video);
            writer.addInput(&audio);
            let format = audio_format()?;
            if !writer.startWriting() {
                return Err(why(&writer));
            }
            writer.startSessionAtSourceTime(time(Duration::ZERO));
            Ok(Self {
                writer,
                video,
                pixels,
                audio,
                format,
                outbox,
                _sink: sink,
                size,
                last: None,
                serial: 0,
                finished: false,
            })
        }
    }

    /// Whether the frame numbered `serial` is not the one last appended.
    pub fn newer(&self, serial: u64) -> bool {
        serial != self.serial
    }

    /// Appends a picture that `fill` draws (BGRA, rows the given bytes apart) at `at`. Dropped if
    /// the encoder is behind.
    pub fn picture(&mut self, serial: u64, at: Duration, fill: impl FnOnce(&mut [u8], usize)) {
        // SAFETY: asking the input a question.
        if !unsafe { self.video.isReadyForMoreMediaData() } {
            return;
        }
        let (width, height) = (self.size.0 as usize, self.size.1 as usize);
        let mut buffer: *mut CVPixelBuffer = ptr::null_mut();
        // SAFETY: the out pointer lives through the call.
        unsafe {
            CVPixelBufferCreate(
                None,
                width,
                height,
                kCVPixelFormatType_32BGRA,
                None,
                NonNull::from(&mut buffer),
            );
        }
        let Some(buffer) = NonNull::new(buffer) else {
            return;
        };
        // SAFETY: a "create" function hands over one reference.
        let buffer = unsafe { CFRetained::from_raw(buffer) };
        // SAFETY: the buffer is new and only ours; it is locked while its memory is written.
        unsafe {
            CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
            let base = CVPixelBufferGetBaseAddress(&buffer).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRow(&buffer);
            if !base.is_null() {
                fill(
                    std::slice::from_raw_parts_mut(base, stride * height),
                    stride,
                );
            }
            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
        }
        self.serial = serial;
        self.last = Some(buffer);
        self.picture_again(at);
    }

    /// Appends the last picture once more, at `at`.
    pub fn picture_again(&mut self, at: Duration) {
        let Some(buffer) = &self.last else {
            return;
        };
        // SAFETY: times only go forward, and the buffer is not written again.
        unsafe {
            if self.video.isReadyForMoreMediaData() {
                self.pixels
                    .appendPixelBuffer_withPresentationTime(buffer, time(at));
            }
        }
    }

    /// Appends sound (16-bit stereo frames) starting at sample `at`.
    pub fn sound(&mut self, frames: &[u8], at: u64) {
        // SAFETY: asking the input a question.
        if frames.is_empty() || !unsafe { self.audio.isReadyForMoreMediaData() } {
            return;
        }
        let samples = frames.len() / (usize::from(CHANNELS) * size_of::<i16>());
        let mut block: *mut CMBlockBuffer = ptr::null_mut();
        let mut sample: *mut CMSampleBuffer = ptr::null_mut();
        // SAFETY: the block allocates its own memory, `frames` is copied into it, and every
        // pointer lives through its call. Each "create" hands over one reference.
        unsafe {
            CMBlockBuffer::create_with_memory_block(
                None,
                ptr::null_mut(),
                frames.len(),
                None,
                ptr::null(),
                0,
                frames.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            let Some(block) = NonNull::new(block) else {
                return;
            };
            let block = CFRetained::from_raw(block);
            CMBlockBuffer::replace_data_bytes(
                NonNull::from(frames).cast::<c_void>(),
                &block,
                0,
                frames.len(),
            );
            CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                None,
                &block,
                &self.format,
                samples as isize,
                sample_time(at),
                ptr::null(),
                NonNull::from(&mut sample),
            );
            let Some(sample) = NonNull::new(sample) else {
                return;
            };
            let sample = CFRetained::from_raw(sample);
            self.audio.appendSampleBuffer(&sample);
        }
    }

    /// Why the writer stopped, if it did.
    pub fn failed(&self) -> Option<String> {
        // SAFETY: asking the writer a question.
        let status = unsafe { self.writer.status() };
        (status == AVAssetWriterStatus::Failed).then(|| why(&self.writer))
    }

    /// The pieces finished since the last call, drained into `out`.
    pub fn take_into(&mut self, out: &mut Vec<Segment>) {
        out.clear();
        out.extend(lock(&self.outbox).drain(..));
    }

    /// Ends the recording; the last piece is then ready to `take`.
    pub fn finish(&mut self) {
        // SAFETY: asked once, of a writer that is writing.
        unsafe {
            if self.finished || self.writer.status() != AVAssetWriterStatus::Writing {
                return;
            }
            self.finished = true;
            self.video.markAsFinished();
            self.audio.markAsFinished();
            let (done, wait) = mpsc::channel();
            self.writer
                .finishWritingWithCompletionHandler(&RcBlock::new(move || {
                    let _ = done.send(());
                }));
            let _ = wait.recv_timeout(config::RECORD_FINISH_TIMEOUT);
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.finish();
    }
}

fn why(writer: &AVAssetWriter) -> String {
    // SAFETY: asking the writer a question.
    unsafe { writer.error() }.map_or_else(
        || copy::RECORD_STOPPED_WORKING.to_owned(),
        |err| err.localizedDescription().to_string(),
    )
}
