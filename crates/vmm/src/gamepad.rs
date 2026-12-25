//! Host gamepads: read with `gilrs` and passed to the guest's gamepad as control commands.
//!
//! Each host pad gets a guest pad of its own, and the same one again when it is plugged back in.
//! A pad is known by its model, since not every system gives a replugged one its old number, so
//! two alike that are both away may come back in each other's places.
//! The guest's virtio devices are fixed at boot, so when pads come and go by themselves the guest
//! gets `MAX_GAMEPADS` spare ones, each absent until a host pad takes it, and absent again once that
//! pad is unplugged (Android then sees it unplugged, as on a phone). A forced number of pads is
//! always there. Host pads beyond the guest's number drive the first.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gilrs::{Axis, Button, EventType, Gilrs};

use crate::config::{GAMEPAD_NOTHING_PAUSE, GAMEPAD_SETTLE, MAX_GAMEPADS};
use crate::copy;
use crate::ctl::{Command, Controller};
use crate::input::{self, PadControl};

fn control(name: &str) -> PadControl {
    // The names below are all in `input::PAD_CONTROLS`; the test checks that.
    input::pad_control(name).unwrap_or(input::PAD_CONTROLS[0])
}

fn button_name(button: Button) -> Option<&'static str> {
    Some(match button {
        Button::South => "a",
        Button::East => "b",
        Button::West => "x",
        Button::North => "y",
        Button::LeftTrigger => "l1",
        Button::RightTrigger => "r1",
        Button::LeftTrigger2 => "l2",
        Button::RightTrigger2 => "r2",
        Button::Select => "select",
        Button::Start => "start",
        Button::Mode => "mode",
        Button::LeftThumb => "thumbl",
        Button::RightThumb => "thumbr",
        _ => return None,
    })
}

/// The direction pad as buttons: which axis, and which way.
fn dpad(button: Button) -> Option<(&'static str, f64)> {
    Some(match button {
        Button::DPadUp => ("haty", -1.0),
        Button::DPadDown => ("haty", 1.0),
        Button::DPadLeft => ("hatx", -1.0),
        Button::DPadRight => ("hatx", 1.0),
        _ => return None,
    })
}

/// The parts of a host pad event the guest cares about.
#[derive(Clone, Copy, Debug)]
enum Moved {
    /// Pressed or released.
    Button(Button, bool),
    /// How far an analogue button is pushed, 0 to 1.
    Pushed(Button, f32),
    Axis(Axis, f32),
}

fn moved(event: EventType) -> Option<Moved> {
    Some(match event {
        EventType::ButtonPressed(button, _) => Moved::Button(button, true),
        EventType::ButtonReleased(button, _) => Moved::Button(button, false),
        EventType::ButtonChanged(button, value, _) => Moved::Pushed(button, value),
        EventType::AxisChanged(axis, value, _) => Moved::Axis(axis, value),
        _ => return None,
    })
}

/// What a host pad event means to the guest's gamepad.
pub fn translate(event: EventType) -> Vec<Command> {
    moved(event).map(commands).unwrap_or_default()
}

/// gilrs counts up as positive on the sticks; Linux counts down as positive, so vertical axes turn
/// over.
fn commands(moved: Moved) -> Vec<Command> {
    let pad = |name: &str, value: f64| Command::Pad {
        pad: 0,
        control: control(name),
        value,
    };
    match moved {
        Moved::Button(button, pressed) => {
            if let Some((axis, way)) = dpad(button) {
                return vec![pad(axis, if pressed { way } else { 0.0 })];
            }
            let name = button_name(button);
            name.map(|name| pad(name, f64::from(u8::from(pressed))))
                .into_iter()
                .collect()
        }
        // How far an analogue trigger is pulled; its press and release come as buttons too.
        Moved::Pushed(Button::LeftTrigger2, value) => vec![pad("lt", value.into())],
        Moved::Pushed(Button::RightTrigger2, value) => vec![pad("rt", value.into())],
        Moved::Pushed(..) => Vec::new(),
        Moved::Axis(axis, value) => {
            let value = f64::from(value);
            let moved = match axis {
                Axis::LeftStickX => pad("lx", value),
                Axis::LeftStickY => pad("ly", -value),
                Axis::RightStickX => pad("rx", value),
                Axis::RightStickY => pad("ry", -value),
                Axis::LeftZ => pad("lt", value),
                Axis::RightZ => pad("rt", value),
                Axis::DPadX => pad("hatx", value),
                Axis::DPadY => pad("haty", -value),
                Axis::Unknown => return Vec::new(),
            };
            vec![moved]
        }
    }
}

/// Which guest pad each host pad drives.
struct Seats<Id, Model> {
    /// The guest pad of each host pad that is plugged in.
    present: HashMap<Id, usize>,
    /// The model of host pad each guest pad was last given to, kept while it is away.
    owners: Vec<Option<Model>>,
}

impl<Id: Copy + Eq + Hash, Model: Copy + Eq> Seats<Id, Model> {
    fn new(guests: usize) -> Self {
        Self {
            present: HashMap::new(),
            owners: vec![None; guests],
        }
    }

    /// The guest pad of host pad `id`, given out on first sight: one its model had if that is
    /// free, else one never used, else one whose owner is away, else the first, shared.
    fn seat(&mut self, id: Id, model: Model) -> usize {
        if let Some(&seat) = self.present.get(&id) {
            return seat;
        }
        let taken = |seat: &usize| self.present.values().any(|used| used == seat);
        let free = |wanted: Option<Model>| {
            (0..self.owners.len()).find(|seat| self.owners[*seat] == wanted && !taken(seat))
        };
        let seat = free(Some(model))
            .or_else(|| free(None))
            .or_else(|| (0..self.owners.len()).find(|seat| !taken(seat)));
        if let Some(seat) = seat {
            self.owners[seat] = Some(model);
        }
        let seat = seat.unwrap_or(0);
        self.present.insert(id, seat);
        seat
    }

    /// Whether a host pad that is plugged in drives guest pad `seat`.
    fn taken(&self, seat: usize) -> bool {
        self.present.values().any(|used| *used == seat)
    }

    fn leave(&mut self, id: Id) {
        self.present.remove(&id);
    }
}

/// How many guest pad devices there are for this many host pads plugged in and this many forced.
/// With none forced they are spares, there to be taken, so all of them.
fn guest_pads(plugged: usize, forced: usize) -> usize {
    if forced == 0 {
        MAX_GAMEPADS
    } else {
        plugged.max(forced).min(MAX_GAMEPADS)
    }
}

/// The controls one host pad last sent away from neutral, by name.
type Held = HashMap<&'static str, PadControl>;

/// What guest pad `seat` should get for a host event: the controls it stands for, or, when the
/// host pad goes away, neutral for everything it still held, since its releases will never come.
fn forward(held: &mut Held, seat: usize, event: EventType) -> Vec<Command> {
    let to_seat = |control, value| Command::Pad {
        pad: seat,
        control,
        value,
    };
    if event == EventType::Disconnected {
        return held
            .drain()
            .map(|(_, control)| to_seat(control, 0.0))
            .collect();
    }
    let commands = translate(event).into_iter();
    let commands = commands.filter_map(|command| match command {
        Command::Pad { control, value, .. } => {
            if value == 0.0 {
                held.remove(control.name);
            } else {
                held.insert(control.name, control);
            }
            Some(to_seat(control, value))
        }
        _ => None,
    });
    commands.collect()
}

/// Waits for what the host's pads do next. `None` is only "nothing this time", however long the
/// wait was to be: on Linux gilrs says it at its first wake-up and after every press, and on
/// Windows for a pad it could not open.
fn next_event(pads: &mut Gilrs, wait: Option<Duration>) -> Option<gilrs::Event> {
    let event = pads.next_event_blocking(wait);
    if event.is_none() {
        std::thread::sleep(GAMEPAD_NOTHING_PAUSE);
    }
    event
}

/// Watches the host's gamepads on a thread of its own.
pub struct HostPads {
    controller: mpsc::Sender<Arc<Controller>>,
}

impl HostPads {
    /// Starts watching. The events are held until `forward_to` says where they go. The receiver
    /// says, once it is known, how many pad devices the guest gets: see `guest_pads`.
    pub fn watch(forced: usize) -> std::io::Result<(Self, mpsc::Receiver<usize>)> {
        let (found, connected) = mpsc::channel();
        let (controller, target) = mpsc::channel::<Arc<Controller>>();
        std::thread::Builder::new()
            .name(copy::GAMEPAD_THREAD.into())
            .spawn(move || {
                // gilrs's handle stays on the thread that made it.
                let mut pads = match Gilrs::new() {
                    Ok(pads) => pads,
                    Err(err) => {
                        log::warn!("{}", copy::gamepads_unavailable(&err));
                        let _ = found.send(forced);
                        return;
                    }
                };
                // Pads already plugged in are announced as connection events from another
                // thread, a moment after start, so they are listened for before counting.
                let settled = Instant::now() + GAMEPAD_SETTLE;
                while let Some(left) = settled.checked_duration_since(Instant::now()) {
                    next_event(&mut pads, Some(left));
                }
                let plugged: Vec<_> = pads.gamepads().map(|(id, _)| id).collect();
                let count = guest_pads(plugged.len(), forced);
                let _ = found.send(count);
                let Ok(controller) = target.recv() else {
                    return;
                };
                let mut seats = Seats::new(count);
                // Forced pads are always there; spares only while a host pad drives them.
                let show = |seats: &Seats<_, _>, seat: usize| {
                    if let Some(guest) = controller.gamepads.as_ref().filter(|_| forced == 0) {
                        guest[seat].set_present(seats.taken(seat));
                    }
                };
                for id in plugged {
                    let seat = seats.seat(id, pads.gamepad(id).uuid());
                    show(&seats, seat);
                }
                let mut held: HashMap<_, Held> = HashMap::new();
                loop {
                    let Some(event) = next_event(&mut pads, None) else {
                        continue;
                    };
                    // An event gilrs filtered out says nothing about the pad.
                    if event.event == EventType::Dropped {
                        continue;
                    }
                    let seat = seats.seat(event.id, pads.gamepad(event.id).uuid());
                    show(&seats, seat);
                    let held = held.entry(event.id).or_default();
                    for command in forward(held, seat, event.event) {
                        if let Command::Pad { control, value, .. } = command
                            && controller.pad_to_map(control.name, value)
                        {
                            continue;
                        }
                        if let Err(why) = controller.execute(&command) {
                            log::debug!("{}", copy::window_input_dropped(&why));
                        }
                    }
                    if event.event == EventType::Disconnected {
                        seats.leave(event.id);
                        show(&seats, seat);
                    }
                }
            })?;
        Ok((Self { controller }, connected))
    }

    /// Sends what the pads do to `controller` from now on.
    pub fn forward_to(self, controller: &Arc<Controller>) {
        // A watcher that already gave up has no use for it.
        let _ = self.controller.send(Arc::clone(controller));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(moved: Moved) -> Vec<(&'static str, f64)> {
        let commands = commands(moved);
        let pairs = commands.into_iter().map(|command| match command {
            Command::Pad { control, value, .. } => (control.name, value),
            other => panic!("{other:?}"),
        });
        pairs.collect()
    }

    #[test]
    fn host_pad_events_become_the_guest_pad_controls_they_stand_for() {
        let all = [
            Button::South,
            Button::East,
            Button::West,
            Button::North,
            Button::LeftTrigger,
            Button::RightTrigger,
            Button::LeftTrigger2,
            Button::RightTrigger2,
            Button::Select,
            Button::Start,
            Button::Mode,
            Button::LeftThumb,
            Button::RightThumb,
        ];
        for button in all {
            let name = button_name(button).unwrap();
            assert_eq!(input::pad_control(name).map(|c| c.name), Some(name));
        }
        assert_eq!(values(Moved::Button(Button::South, true)), [("a", 1.0)]);
        assert_eq!(values(Moved::Button(Button::North, false)), [("y", 0.0)]);
        assert_eq!(
            values(Moved::Button(Button::DPadUp, true)),
            [("haty", -1.0)]
        );
        assert_eq!(
            values(Moved::Button(Button::DPadLeft, false)),
            [("hatx", 0.0)]
        );
        assert_eq!(
            values(Moved::Pushed(Button::RightTrigger2, 0.5)),
            [("rt", 0.5)]
        );
        // Pushed up on the host is negative on the guest.
        assert_eq!(values(Moved::Axis(Axis::LeftStickY, 1.0)), [("ly", -1.0)]);
        assert_eq!(values(Moved::Axis(Axis::RightStickX, -0.5)), [("rx", -0.5)]);
        assert!(values(Moved::Axis(Axis::Unknown, 1.0)).is_empty());
        assert!(values(Moved::Button(Button::C, true)).is_empty());
        assert!(translate(EventType::Connected).is_empty());
    }

    #[test]
    fn a_pad_that_goes_away_lets_go_of_what_it_held_on_its_own_guest_pad() {
        let mut held = Held::new();
        for button in [Button::South, Button::DPadUp] {
            for command in commands(Moved::Button(button, true)) {
                if let Command::Pad { control, .. } = command {
                    held.insert(control.name, control);
                }
            }
        }
        let mut neutral: Vec<_> = forward(&mut held, 1, EventType::Disconnected)
            .into_iter()
            .map(|command| match command {
                Command::Pad {
                    pad,
                    control,
                    value,
                } => (pad, control.name, value),
                other => panic!("{other:?}"),
            })
            .collect();
        neutral.sort_by_key(|(_, name, _)| *name);
        assert_eq!(neutral, [(1, "a", 0.0), (1, "haty", 0.0)]);
        assert!(held.is_empty());
    }

    #[test]
    fn spare_pad_devices_are_all_there_and_forced_ones_as_many_as_asked_or_plugged() {
        assert_eq!(guest_pads(0, 0), MAX_GAMEPADS);
        assert_eq!(guest_pads(3, 2), 3);
        assert_eq!(guest_pads(0, 1), 1);
        assert_eq!(guest_pads(MAX_GAMEPADS + 2, 0), MAX_GAMEPADS);
    }

    #[test]
    fn each_host_pad_keeps_a_guest_pad_of_its_own() {
        let mut seats = Seats::new(3);
        // Two of one model and one of another.
        assert_eq!((seats.seat(0, 'x'), seats.seat(1, 'y')), (0, 1));
        assert_eq!(seats.seat(0, 'x'), 0);
        // A newcomer leaves an absent pad's place for it while there is another.
        seats.leave(0);
        assert_eq!(seats.seat(2, 'z'), 2);
        // Back under a new number, as on a Mac.
        assert_eq!(seats.seat(3, 'x'), 0);
        // With none unused, it takes an absent one's.
        seats.leave(1);
        assert_eq!(seats.seat(4, 'x'), 1);
        // All in use: shared with the first, and it stays there until unplugged.
        assert_eq!(seats.seat(5, 'y'), 0);
        seats.leave(2);
        assert!(!seats.taken(2));
        assert_eq!(seats.seat(5, 'y'), 0);
        seats.leave(3);
        assert!(seats.taken(0), "still shared");
        seats.leave(5);
        assert!(!seats.taken(0));
        assert_eq!(seats.seat(6, 'y'), 0);
    }
}
