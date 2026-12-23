//! What outlives one boot of the machine.
//!
//! A guest that restarts gets a new machine: new memory, new devices. Whoever drives the guest from
//! outside (the control socket now, a window later) must not notice, so the things they hold are
//! made once per process here and handed to each machine in turn.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use devices::virtio::input::InputHandle;

use crate::VmmError;
use crate::config::{Config, GamepadMode, MAX_GAMEPADS};
use crate::ctl::{self, Controller};
use crate::frames::{self, Screen};
use crate::input::Touch;
use crate::sensors::{self, Motion};

#[derive(Default)]
struct Switch {
    off_requested: bool,
    /// How many boots of the machine have ended.
    boots_ended: u64,
}

/// The host's power button: turns the machine off without the guest's cooperation.
#[derive(Default)]
pub struct PowerSwitch {
    switch: Mutex<Switch>,
    changed: Condvar,
}

impl PowerSwitch {
    /// Turns the machine off, now or as soon as there is one. The guest gets no warning, as if the
    /// plug were pulled; anything it had not written to disk yet is lost.
    pub fn off(&self) {
        let mut switch = self.switch.lock().unwrap_or_else(PoisonError::into_inner);
        switch.off_requested = true;
        self.changed.notify_all();
    }

    /// The number of the boot that is running, or about to.
    pub fn boot(&self) -> u64 {
        let switch = self.switch.lock().unwrap_or_else(PoisonError::into_inner);
        switch.boots_ended
    }

    /// Blocks until the machine is to be turned off (true) or boot number `boot` is over (false).
    pub fn wait(&self, boot: u64) -> bool {
        let switch = self.switch.lock().unwrap_or_else(PoisonError::into_inner);
        let waiting = |switch: &mut Switch| !switch.off_requested && switch.boots_ended == boot;
        let switch = self.changed.wait_while(switch, waiting);
        switch.unwrap_or_else(PoisonError::into_inner).off_requested
    }

    /// As `wait`, giving up after `limit`. True if the machine is off or the boot is over.
    pub fn wait_for(&self, boot: u64, limit: std::time::Duration) -> bool {
        let switch = self.switch.lock().unwrap_or_else(PoisonError::into_inner);
        let waiting = |switch: &mut Switch| !switch.off_requested && switch.boots_ended == boot;
        let (_switch, timeout) = self
            .changed
            .wait_timeout_while(switch, limit, waiting)
            .unwrap_or_else(PoisonError::into_inner);
        !timeout.timed_out()
    }

    /// Marks the running boot as over, which releases whoever waits on it.
    pub fn boot_ended(&self) {
        let mut switch = self.switch.lock().unwrap_or_else(PoisonError::into_inner);
        switch.boots_ended += 1;
        self.changed.notify_all();
    }
}

pub struct Session {
    /// The host ends of the guest's devices, for whatever drives the guest from outside.
    pub controller: Arc<Controller>,
    /// The host's sound output. It opens when the guest first plays something.
    #[cfg(host_board)]
    pub speaker: crate::audio::Speaker,
    _ctl: Option<ctl::Server>,
    /// Guest pads there are even with no host pads plugged in.
    pads_forced: usize,
    /// Answers, once, how many guest pads the host pads plugged in at start call for.
    pads_found: Option<Mutex<Option<std::sync::mpsc::Receiver<usize>>>>,
    pad_count: std::sync::OnceLock<usize>,
}

impl Session {
    /// How many gamepad devices the guest gets: the forced ones (more if more host pads are plugged
    /// in at start), or with none forced all of them as spares. Waits for the host's answer the first time.
    pub fn gamepad_count(&self) -> usize {
        if self.controller.gamepads.is_none() {
            return 0;
        }
        let count = *self.pad_count.get_or_init(|| {
            let found = self.pads_found.as_ref().and_then(|found| {
                let receiver = found
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()?;
                receiver.recv().ok()
            });
            found.unwrap_or(self.pads_forced)
        });
        self.controller.pads_attached.store(count, Ordering::SeqCst);
        count
    }

    /// Makes the host ends of the devices `config` asks for, and starts listening for commands.
    pub fn new(config: &Config) -> Result<Self, VmmError> {
        let mut controller = Controller::default();
        if let Some((width, height)) = config.display {
            let touch = Touch::new(width, height);
            controller.touch = Some((InputHandle::default(), Mutex::new(touch)));
            controller.keyboard = Some(InputHandle::default());
            // Frames are only kept if something can show them or ask for them.
            if config.window || config.frame_dump.is_some() || config.ctl.is_some() {
                let screen = Arc::new(Screen::default());
                if let Some(path) = &config.frame_dump {
                    frames::spawn_dump(&screen, path.clone()).map_err(VmmError::Thread)?;
                }
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                {
                    let remember = config.instance.as_deref().and_then(|name| {
                        let dir =
                            crate::instance::dir(&crate::instance::root().ok()?, name).ok()?;
                        Some(dir.join(crate::config::RECORD_REPLAY_MARK))
                    });
                    let recorder = crate::record::Recorder::new(&screen, remember);
                    controller.recorder = Some(recorder.map_err(VmmError::Thread)?);
                }
                controller.screen = Some(screen);
            }
        }
        if config.android.is_some() {
            let motion = Arc::new(Motion::default());
            sensors::spawn_readings(&motion).map_err(VmmError::Thread)?;
            controller.motion = Some(motion);
            controller.location = Some(Arc::default());
        }
        let pads_forced = match config.gamepad {
            GamepadMode::Always => config.gamepads,
            _ => 0,
        };
        #[cfg(host_board)]
        let pads = match config.gamepad {
            GamepadMode::Never => None,
            GamepadMode::Auto if !config.window || config.display.is_none() => None,
            GamepadMode::Auto | GamepadMode::Always => {
                Some(crate::gamepad::HostPads::watch(pads_forced).map_err(VmmError::Thread)?)
            }
        };
        // What the host pads call for is found out while the machine is being built.
        #[cfg(host_board)]
        let (pads, pads_found) = match pads {
            Some((pads, found)) => (Some(pads), Some(Mutex::new(Some(found)))),
            None => (None, None),
        };
        #[cfg(not(host_board))]
        let pads_found = None;
        if config.gamepad == GamepadMode::Always || pads_found.is_some() {
            let pads: [InputHandle; MAX_GAMEPADS] = Default::default();
            // Spares are absent until the watcher finds a host pad for them.
            if config.gamepad == GamepadMode::Auto {
                pads.iter().for_each(|pad| pad.set_present(false));
            }
            controller.gamepads = Some(pads);
        }
        let targets: Vec<_> = config
            .sync
            .iter()
            .map(|target| crate::instance::resolve(target))
            .collect();
        controller.followers = ctl::Followers::start(&targets).map_err(VmmError::Thread)?;
        let controller = Arc::new(controller);
        #[cfg(host_board)]
        if let Some(pads) = pads {
            pads.forward_to(&controller);
        }
        let ctl = match &config.ctl {
            Some(path) => {
                let server = ctl::Server::start(path, Arc::clone(&controller));
                Some(server.map_err(|source| VmmError::File {
                    path: path.clone(),
                    source,
                })?)
            }
            None => None,
        };
        Ok(Self {
            controller,
            pads_forced,
            pads_found,
            pad_count: std::sync::OnceLock::new(),
            #[cfg(host_board)]
            speaker: crate::audio::Speaker::default(),
            _ctl: ctl,
        })
    }
}

impl Drop for Session {
    /// A video under way is closed properly before the program ends.
    fn drop(&mut self) {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(recorder) = &self.controller.recorder {
            recorder.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_timed_wait_gives_up_or_sees_the_boot_end() {
        let power = PowerSwitch::default();
        let boot = power.boot();
        assert!(!power.wait_for(boot, Duration::from_millis(10)));
        power.boot_ended();
        assert!(power.wait_for(boot, Duration::from_millis(10)));
    }

    #[test]
    fn waiting_ends_when_the_boot_does_and_reports_no_power_off() {
        let power = PowerSwitch::default();
        let boot = power.boot();
        thread::scope(|scope| {
            let waiter = scope.spawn(|| power.wait(boot));
            power.boot_ended();
            assert!(!waiter.join().unwrap());
        });
        assert_eq!(power.boot(), boot + 1);
    }

    #[test]
    fn power_off_releases_the_waiter_and_stays_on_for_the_next_boot() {
        let power = PowerSwitch::default();
        thread::scope(|scope| {
            let waiter = scope.spawn(|| power.wait(power.boot()));
            power.off();
            assert!(waiter.join().unwrap());
        });
        power.boot_ended();
        // A machine started after the request is turned off at once.
        assert!(power.wait(power.boot()));
    }

    #[test]
    fn session_has_the_host_ends_of_the_devices_the_configuration_asks_for() {
        let mut config = Config::new("kernel".into());
        config.display = None;
        let bare = Session::new(&config).unwrap();
        assert!(bare.controller.touch.is_none() && bare.controller.keyboard.is_none());
        assert!(bare.controller.screen.is_none() && bare.controller.motion.is_none());

        config.window = false;
        assert!(Session::new(&config).unwrap().controller.screen.is_none());

        config.display = Some((64, 48));
        assert!(Session::new(&config).unwrap().controller.screen.is_none());
        config.frame_dump = Some(std::env::temp_dir().join("proteus-session-test.png"));
        let shown = Session::new(&config).unwrap();
        assert!(shown.controller.touch.is_some() && shown.controller.keyboard.is_some());
        assert!(shown.controller.screen.is_some());
        assert!(shown.controller.gamepads.is_none());
        config.gamepad = GamepadMode::Always;
        let forced = Session::new(&config).unwrap();
        assert!(forced.controller.gamepads.is_some() && forced.gamepad_count() >= 1);
        // Location and motion belong to Android; a plain kernel has neither.
        assert!(shown.controller.location.is_none());
    }
}
