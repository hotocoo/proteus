use std::process::Command;
use std::time::Duration;

use devices::virtio::gpu::FrameSink;
use devices::virtio::snd::Silence;

use super::*;

#[test]
fn sound_is_padded_after_a_pause_and_left_alone_when_it_is_nearly_in_step() {
    let gap = 100;
    assert_eq!(place(1000, 1000, gap), (0, true));
    assert_eq!(place(1000, 1090, gap), (0, true));
    assert_eq!(place(1000, 910, gap), (0, true));
    // The guest was quiet: silence up to where the sound belongs.
    assert_eq!(place(1000, 5000, gap), (4000, true));
    // Far ahead of the clock: more than real time was handed over.
    assert_eq!(place(1000, 500, gap), (0, false));
}

#[test]
fn the_replay_buffer_keeps_the_newest_seconds_within_its_bytes() {
    let mut ring = Ring::default();
    assert!(ring.seconds.capacity() >= config::RECORD_REPLAY_SECONDS);
    let held = |ring: &Ring| ring.seconds.iter().map(|s| s[0]).collect::<Vec<_>>();
    for n in 0..6u8 {
        ring.push(Arc::new(vec![n; 10]), 4, 1000);
    }
    assert_eq!(held(&ring), [2, 3, 4, 5]);
    ring.push(Arc::new(vec![6; 25]), 4, 50);
    assert_eq!(held(&ring), [4, 5, 6]);
    assert_eq!(ring.bytes, 45);
    ring.clear();
    assert_eq!(ring.bytes, 0);
    assert!(ring.seconds.capacity() >= config::RECORD_REPLAY_SECONDS);
}

#[test]
fn settling_clips_preserves_waiting_storage_and_order() {
    let mut worker = Worker {
        screen: Arc::new(Screen::default()),
        flags: Arc::new(Flags::default()),
        problem: Arc::new(Mutex::new(None)),
        remember: None,
        encoder: None,
        header: None,
        scales: Vec::new(),
        recording: None,
        ring: Ring::default(),
        clips: Vec::new(),
        resize: None,
        pause: Box::leak(Box::default()),
    };
    let (due_answer, due_result) = mpsc::channel();
    let (waiting_answer, waiting_result) = mpsc::channel();
    worker.clips = vec![
        (1.0, PathBuf::from("due.mp4"), due_answer),
        (5.0, PathBuf::from("later.mp4"), waiting_answer),
    ];
    worker.clips.reserve(8);
    let capacity = worker.clips.capacity();
    worker.settle(2.0);
    assert_eq!(
        due_result.try_recv().unwrap(),
        Err(copy::RECORD_NOTHING_YET.to_owned())
    );
    assert!(waiting_result.try_recv().is_err());
    assert_eq!(worker.clips.len(), 1);
    assert_eq!(worker.clips[0].0, 5.0);
    assert!(worker.clips.capacity() >= capacity);
}

#[test]
fn later_parts_of_a_recording_are_numbered() {
    let path = Path::new("/tmp/a game.mp4");
    assert_eq!(part_path(path, 1), path);
    assert_eq!(part_path(path, 2), Path::new("/tmp/a game-2.mp4"));
}

#[test]
fn a_picture_has_even_sides_and_no_bars() {
    assert_eq!(picture_rect((1921, 1081), 0, None), (0, 0, 1920, 1080));
    // A tall shape drawn into a wide panel: only what Android draws.
    let (x, y, width, height) = picture_rect((1920, 1080), 0, Some((540, 1080)));
    assert_eq!((y, width, height), (0, 540, 1080));
    assert!(x > 0);
}

#[test]
fn pixels_are_cut_out_and_given_red_last() {
    // Two pixels wide, red first; only the right one is wanted.
    let pixels = [1, 2, 3, 4, 10, 20, 30, 40];
    let frame = Frame {
        width: 2,
        height: 1,
        format: crate::frames::FORMATS_RGBX[0],
        pixels: &pixels,
    };
    let mut to = [0; 8];
    convert(&frame, 0, (1, 0, 1, 1), &mut to, 8);
    assert_eq!(to, [30, 20, 10, u8::MAX, 0, 0, 0, 0]);
}

/// Shows frames for `seconds`, with a tone and a white flash on each whole second, the screen
/// standing still and the guest silent in between.
fn play(screen: &Arc<Screen>, sound: &mut Box<dyn AudioSink>, size: (u32, u32), seconds: u32) {
    const PERIOD: usize = 1024;
    let start = Instant::now();
    let mut period = 0u32;
    let dark = vec![0; (size.0 * size.1 * 4) as usize];
    let light = vec![255; dark.len()];
    let mut lit = None;
    while start.elapsed() < Duration::from_secs(seconds.into()) {
        let now = start.elapsed();
        let flash = now.as_millis() % 1000 < 100;
        if lit != Some(flash) {
            screen.present(&Frame {
                width: size.0,
                height: size.1,
                format: 1,
                pixels: if flash { &light } else { &dark },
            });
            lit = Some(flash);
        }
        if flash {
            let frames: Vec<u8> = (0..PERIOD)
                .flat_map(|n| {
                    let angle = (period as usize * PERIOD + n) as f32 * 0.13;
                    let sample = ((angle.sin() * 12000.0) as i16).to_le_bytes();
                    [sample[0], sample[1], sample[0], sample[1]]
                })
                .collect();
            period += 1;
            sound.play(&frames);
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

/// What `ffprobe` says of one entry of the file, or `None` without it.
fn probe(path: &Path, entry: &str) -> Option<String> {
    let said = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", entry, "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    assert!(said.status.success() && said.stderr.is_empty(), "{said:?}");
    Some(String::from_utf8_lossy(&said.stdout).trim().to_owned())
}

/// Drives the real encoder, so it needs a Mac with one.
#[test]
fn a_video_a_clip_and_a_change_of_shape_give_files_that_play() {
    if std::env::var_os("PROTEUS_SKIP_HV_TESTS").is_some() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("proteus-record-{}", std::process::id()));
    let dir = std::env::var_os("PROTEUS_RECORD_TEST_DIR").map_or(dir, PathBuf::from);
    std::fs::create_dir_all(&dir).unwrap();
    let screen = Arc::new(Screen::default());
    let mark = dir.join("replay");
    let recorder = Recorder::new(&screen, Some(mark.clone())).unwrap();
    let mut sound = recorder.tap(Box::new(Silence::default()));
    let (video, clip) = (dir.join("video.mp4"), dir.join("clip.mp4"));
    assert!(recorder.record(&video).is_err(), "nothing shown yet");
    recorder.set_replay(true).unwrap();
    assert!(mark.exists());
    // Long enough that the video and the clip below begin well into the encoder's time.
    play(&screen, &mut sound, (320, 240), 4);
    recorder.record(&video).unwrap();
    play(&screen, &mut sound, (320, 240), 4);
    recorder.save_clip(&clip).unwrap();
    play(&screen, &mut sound, (240, 320), 3);
    recorder.stop().unwrap();
    assert!(!recorder.recording() && recorder.replay());
    recorder.set_replay(false).unwrap();
    assert!(!mark.exists());
    recorder.shutdown();

    for (path, at_least) in [(&video, 3.0), (&clip, 6.0), (&dir.join("video-2.mp4"), 1.5)] {
        let Some(duration) = probe(path, "format=duration") else {
            return;
        };
        let duration: f64 = duration.parse().unwrap();
        let start: f64 = probe(path, "format=start_time").unwrap().parse().unwrap();
        assert!(start < 0.5, "{path:?} begins at {start}");
        assert!(
            duration >= at_least && duration < 10.0,
            "{path:?} {duration}"
        );
        let streams = probe(path, "stream=codec_name,width,height").unwrap();
        assert!(
            streams.contains("h264") && streams.contains("aac"),
            "{streams}"
        );
    }
    if std::env::var_os("PROTEUS_RECORD_TEST_DIR").is_none() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Drives the real encoder too.
#[test]
fn a_pause_is_left_out_with_the_sound_in_step_and_what_is_asked_meanwhile_is_done() {
    if std::env::var_os("PROTEUS_SKIP_HV_TESTS").is_some() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("proteus-record-pause-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // One of its own, as the other tests run beside this one.
    let pause: &'static Pause = Box::leak(Box::default());
    pause.machine(Some(Arc::new(|| {})));
    let screen = Arc::new(Screen::default());
    let recorder = Recorder::pausing_with(&screen, None, pause).unwrap();
    let mut sound = recorder.tap(Box::new(Silence::default()));
    let (video, clip) = (dir.join("video.mp4"), dir.join("clip.mp4"));
    play(&screen, &mut sound, (320, 240), 1);

    // Stopped before anything came: said, and no empty file.
    assert!(pause.pause(|| 0));
    recorder.record(&video).unwrap();
    assert_eq!(recorder.stop().unwrap_err(), copy::RECORD_NOTHING);
    assert!(!video.exists());
    assert!(pause.resume(|| 0));

    recorder.set_replay(true).unwrap();
    recorder.record(&video).unwrap();
    assert_eq!(recorder.path(), video);
    play(&screen, &mut sound, (320, 240), 3);
    assert!(pause.pause(|| 0));
    thread::sleep(Duration::from_secs(3));
    assert!(pause.resume(|| 0));
    play(&screen, &mut sound, (320, 240), 3);
    assert!(pause.pause(|| 0));
    recorder.stop().unwrap();
    recorder.save_clip(&clip).unwrap();
    // Asked for again: still there.
    recorder.save_clip(&clip).unwrap();
    assert!(pause.resume(|| 0));
    recorder.shutdown();

    for path in [&video, &clip] {
        let Some(streams) = probe(path, "stream=duration") else {
            return;
        };
        let lengths: Vec<f64> = streams.lines().map(|line| line.parse().unwrap()).collect();
        assert_eq!(lengths.len(), 2, "{streams}");
        for length in lengths {
            assert!((5.5..6.7).contains(&length), "{path:?}: {streams}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_new_part_never_takes_the_place_of_an_earlier_file() {
    let dir = std::env::temp_dir().join(format!("proteus-parts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.mp4");
    std::fs::write(dir.join("a-2.mp4"), "mine").unwrap();
    assert_eq!(next_part(&path, 1).unwrap().0, 3);
    assert_eq!(std::fs::read(dir.join("a-2.mp4")).unwrap(), b"mine");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_file_that_cannot_grow_keeps_the_whole_pieces_it_has() {
    let path = std::env::temp_dir().join(format!("proteus-full-{}", std::process::id()));
    let mut out = Output::create(&path).unwrap();
    out.append(b"whole").unwrap();
    // A write that fails: the handle may no longer write.
    out.file.flush().unwrap();
    out.file = File::open(&path).unwrap();
    assert!(out.append(b"torn").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"whole");
    std::fs::remove_file(path).unwrap();
}

/// A box of `kind` around `body`.
fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = (body.len() as u32 + 8).to_be_bytes();
    [&size[..], kind, body].concat()
}

#[test]
fn a_file_cut_from_later_in_a_run_begins_at_zero_with_its_tracks_still_in_step() {
    let number = |n: u32| n.to_be_bytes();
    let trak = |id, scale| {
        let tkhd = mp4_box(b"tkhd", &[[0; 4], [0; 4], [0; 4], number(id)].concat());
        let mdhd = mp4_box(b"mdhd", &[[0; 4], [0; 4], [0; 4], number(scale)].concat());
        mp4_box(b"trak", &[tkhd, mp4_box(b"mdia", &mdhd)].concat())
    };
    let header = mp4_box(b"moov", &[trak(1, 600), trak(2, 48_000)].concat());
    let traf = |id, time: u64| {
        let tfhd = mp4_box(b"tfhd", &[number(0), number(id)].concat());
        let tfdt = mp4_box(b"tfdt", &[&[1, 0, 0, 0][..], &time.to_be_bytes()].concat());
        mp4_box(b"traf", &[tfhd, tfdt].concat())
    };
    let piece = |video, sound| mp4_box(b"moof", &[traf(1, video), traf(2, sound)].concat());
    assert_eq!(mp4::timescales(&header), [(1, 600), (2, 48_000)]);
    assert_eq!(
        mp4::start(&piece(2460, 192_000), &[(1, 600), (2, 48_000)]),
        Some(4.0)
    );

    let path = std::env::temp_dir().join(format!("proteus-origin-{}", std::process::id()));
    let mut out = Output::create(&path).unwrap();
    // The picture begins a tenth of a second after the sound.
    for part in [&header, &piece(2460, 192_000), &piece(3060, 240_000)] {
        out.append(part).unwrap();
    }
    let wanted = [header, piece(60, 0), piece(660, 48_000)].concat();
    assert_eq!(std::fs::read(&path).unwrap(), wanted);
    std::fs::remove_file(path).unwrap();
}
