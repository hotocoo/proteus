//! Names the hosts with a hypervisor backend, a window, sound and gamepads: macOS on Apple Silicon
//! and Linux and Windows on x86_64. Code for them is gated on `cfg(host_board)`.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(host_board)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if matches!(
        (os.as_str(), arch.as_str()),
        ("macos", "aarch64") | ("linux", "x86_64") | ("windows", "x86_64")
    ) {
        println!("cargo::rustc-cfg=host_board");
    }
    // gfxstream's renderer ships beside the program.
    if os == "linux" && std::env::var_os("CARGO_FEATURE_GPU").is_some() {
        println!("cargo::rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
    }
    // Windows has the hypervisor's libraries only with its HypervisorPlatform feature on. Loaded at the
    // first call instead of at the start, the program opens without them and can say what to turn on
    // (`crates/hv/src/whp.rs` looks for them before it calls them).
    if std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc") {
        for library in ["winhvplatform.dll", "winhvemulation.dll"] {
            println!("cargo::rustc-link-arg-bins=/DELAYLOAD:{library}");
        }
        println!("cargo::rustc-link-arg-bins=delayimp.lib");
    }
    // The coin logo as the program's icon in Explorer, the Start menu and shortcuts.
    if os == "windows" {
        println!("cargo::rerun-if-changed=../../assets/proteus.ico");
        embed_resource::compile("proteus.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("the icon resource compiles");
    }
}
