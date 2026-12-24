use super::*;

/// The lines Proteus printed when each failure was provoked on a scratch instance, with its
/// folder shortened, and the errors they are printed from.
#[test]
fn each_provoked_failure_is_told_by_its_type() {
    let config = match config::parse(
        [
            "--android",
            "/s/gone",
            "--kernel",
            "/s/nokernel",
            "--ctl",
            "/s/ctl.sock",
        ]
        .map(Into::into),
    ) {
        Ok(config::Parsed::Run(config)) => *config,
        _ => panic!("the options did not parse"),
    };
    let file = |path: &str, kind| VmmError::File {
        path: path.into(),
        source: io::Error::from(kind),
    };
    let cases = [
        // .../gone/init_boot.img: No such file or directory (os error 2)
        (
            file("/s/gone/init_boot.img", ErrorKind::NotFound),
            Failure::ImageMissing,
        ),
        // .../nokernel: No such file or directory (os error 2)
        (
            file("/s/nokernel", ErrorKind::NotFound),
            Failure::KernelMissing,
        ),
        // board setup: kernel image rejected: file is shorter than an ARM64 Image header
        (
            VmmError::Board(arch::ArchError::KernelImage("short")),
            Failure::BadKernel,
        ),
        // board setup: guest memory layout: RAM would run into the GPU shared-memory window
        (
            VmmError::Board(arch::ArchError::Layout("RAM")),
            Failure::BadMemory,
        ),
        // more vCPUs requested than the host or the board supports
        (VmmError::Config(copy::TOO_MANY_VCPUS), Failure::TooManyCpus),
        // .../data/super.img.partial: No space left on device (os error 28)
        (
            file("/s/data/super.img.partial", ErrorKind::StorageFull),
            Failure::DiskFull,
        ),
        // .../ctl.sock: another instance is already listening on this control socket
        (file("/s/ctl.sock", ErrorKind::AddrInUse), Failure::InUse),
        (VmmError::Config(copy::DATA_DIR_LOCKED), Failure::InUse),
        // .../nothere.img: No such file or directory (os error 2)
        (
            file("/s/nothere.img", ErrorKind::NotFound),
            Failure::Unknown,
        ),
    ];
    for (err, failure) in cases {
        assert_eq!(Failure::of(&err, &config), failure, "{err}");
    }
}

#[test]
fn every_failure_survives_the_exit_status_and_the_state_file() {
    for failure in FAILURES {
        assert_eq!(Failure::numbered(failure.exit_code().into()), Some(failure));
        let state = State {
            failed: Some(failure),
            ..State::default()
        };
        assert_eq!(State::parse(&state.written()), state);
    }
    assert_eq!(Failure::numbered(1), None);
    let running = State {
        up: true,
        failed: None,
        notes: NOTES.into_iter().collect(),
        adb_port: Some(5717),
    };
    assert_eq!(State::parse(&running.written()), running);
}

#[cfg(unix)]
#[test]
fn an_emulator_that_was_killed_or_crashed_is_told_apart_from_one_that_ended() {
    use std::os::unix::process::ExitStatusExt;
    let ended = std::process::ExitStatus::from_raw;
    assert_eq!(Failure::from_exit(ended(0)), None);
    assert_eq!(
        Failure::from_exit(ended(libc::SIGKILL)),
        Some(Failure::Stopped)
    );
    assert_eq!(
        Failure::from_exit(ended(libc::SIGABRT)),
        Some(Failure::Crashed)
    );
    assert_eq!(Failure::from_exit(ended(1 << 8)), Some(Failure::Unknown));
    assert_eq!(Failure::from_code(config::PANIC_EXIT), Failure::Crashed);
}

#[test]
fn a_restart_waits_for_the_way_down_unless_it_is_called_off() {
    let mut watch = Watch::default();
    watch.restart("a");
    assert!(!watch.due("a", false));
    assert!(watch.due("a", true));
    assert!(!watch.due("a", true), "once");
    watch.restart("a");
    watch.stay_down("a");
    assert!(!watch.due("a", true));
    if let Some(long_ago) = Instant::now().checked_sub(config::RESTART_PATIENCE) {
        watch.restarting.insert("a".to_owned(), long_ago);
        assert!(!watch.due("a", true), "it never went down in time");
    }
}

#[test]
fn no_remedy_deletes_anything_and_each_changes_only_its_own_option() {
    let args = [
        "--android",
        "/i",
        "--kernel",
        "/k",
        "--ram-mib",
        "900000",
        "--gpu",
    ]
    .map(str::to_owned);
    assert_eq!(
        changed(Fix::LessMemory, &args),
        Some(
            ["--android", "/i", "--kernel", "/k", "--gpu"]
                .map(str::to_owned)
                .to_vec()
        )
    );
    assert_eq!(
        changed(Fix::WithoutGpu, &args).unwrap().len(),
        args.len() - 1
    );
    assert_eq!(changed(Fix::BuiltInKernel, &args).unwrap()[2], "--ram-mib");
    assert_eq!(changed(Fix::Start, &args), None);
    assert_eq!(
        problem(Failure::Crashed, &args, true).fix,
        Some(Fix::WithoutGpu)
    );
    let kernel = |bundled| problem(Failure::KernelMissing, &args, bundled).fix;
    assert_eq!(kernel(true), Some(Fix::BuiltInKernel));
    assert_eq!(kernel(false), None);
    // Without a kernel of its own there is nothing to take away: a report instead.
    let built_in = problem(Failure::KernelMissing, &args[..2], true);
    assert_eq!((built_in.fix, built_in.report), (None, true));
}

#[test]
fn a_report_leaves_out_and_masks_what_names_the_person() {
    let log = own_lines(
        "proteus: /Users/jo smith/Library/Application Support/x/super.img: No space left\n\
         input text hunter2-typed-secret\n\
         console: clipboard holds s3cret\n\
         12-24 01:02:03.4 E app: thread 'x' panicked at guest-only-words\n\
         proteus debug: sensor service asked: typed words\n\
         proteus warn: signed in as jo.doe@example.com\n\
         proteus warn: owner jdoe has /home/jdoe/roms\n\
         thread 'vcpu0' panicked at src/machine.rs:1:1:",
    );
    let body = masked(&log, "/Users/jo smith", "jdoe");
    for hidden in [
        "jo smith",
        "Library",
        "hunter2",
        "s3cret",
        "guest-only-words",
        "typed words",
        "example.com",
        "jdoe",
        "roms",
    ] {
        assert!(!body.contains(hidden), "{hidden} is in:\n{body}");
    }
    assert!(body.contains("~/...: No space left"), "{body}");
    assert!(body.contains("panicked at"));
}

#[test]
fn the_launcher_learns_of_a_failure_and_saves_a_report() {
    let root = std::env::temp_dir().join(format!("proteus-trouble-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let args = ["--android", "/images", "--kernel", "/k"].map(str::to_owned);
    instance::create(&root, "phone", &args, Path::new("/")).unwrap();
    std::fs::write(
        instance::log(&root, "phone").unwrap(),
        "proteus: it broke\n",
    )
    .unwrap();
    let mut watch = Watch::default();
    // Left "up" by an emulator that never said it ended.
    std::fs::write(instance::state(&root, "phone").unwrap(), UP).unwrap();
    watch.look(&root, "phone", false, false);
    assert_eq!(
        watch.problems("phone", false, &args),
        [problem(Failure::Stopped, &args, false)]
    );
    let saved = watch.report(&root, "phone", &root.join("out")).unwrap();
    let report = std::fs::read_to_string(saved).unwrap();
    assert!(report.contains("proteus: it broke") && report.contains("Stopped"));
    watch.starting(&root, "phone");
    watch.look(&root, "phone", false, false);
    assert!(watch.problems("phone", false, &args).is_empty());
    std::fs::remove_dir_all(root).unwrap();
}
