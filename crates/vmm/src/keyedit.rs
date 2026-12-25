//! Editing a key map on the guest's picture: taps and sticks are shown where they touch, placed by
//! clicking, dragged to move, and bound by pressing a key or mouse button; the camera (look) is
//! placed and moved the same way. The file is written in the format `keymap` reads; parts of a map
//! the editor does not show (walk, tilt, zoom, toggle, a look's key and sensitivity) are kept.

use std::path::{Path, PathBuf};

use egui::{Color32, Pos2, Rect, Stroke, Ui};
use serde::{Deserialize, Serialize};

use crate::config::{
    EDITOR_LOOK_RADIUS, EDITOR_MARKER_RADIUS, EDITOR_SKILL_RADIUS, EDITOR_STICK_RADIUS,
    KEYMAP_REPEAT_MAX, KEYMAP_REPEAT_RATE, KEYMAP_SWIPE_MAX_MS, KEYMAP_SWIPE_MS,
};
use crate::copy::gui as text;
use crate::gui::Effect;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TapEntry {
    pub key: String,
    pub at: [u32; 2],
    /// What the editor does not show (`pointer`, `then`), kept as it was.
    #[serde(flatten)]
    pub rest: toml::Table,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StickEntry {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub up: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub down: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub left: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub right: String,
    /// A gamepad's stick ("left" or "right") instead of the four keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad: Option<String>,
    pub center: [u32; 2],
    pub radius: u32,
}

/// The mouse-look area: where its finger drags. The key (Left Alt unless the file names one),
/// sensitivity and the rest are kept as they were.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LookEntry {
    pub center: [u32; 2],
    pub radius: u32,
    #[serde(flatten)]
    pub rest: toml::Table,
}

/// An aimed skill: its button, and how far from it the finger is dragged.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub key: String,
    pub at: [u32; 2],
    pub radius: u32,
}

/// A swipe a key makes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SwipeEntry {
    pub key: String,
    pub from: [u32; 2],
    pub to: [u32; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<u32>,
}

/// Where the character is, for aiming; the middle of the screen when not said.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AimEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub center: Option<[u32; 2]>,
    #[serde(flatten)]
    pub rest: toml::Table,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CancelEntry {
    pub key: String,
    pub at: [u32; 2],
}

/// A key map as a file: what the editor shows, and the rest kept as it was.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MapFile {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tap: Vec<TapEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stick: Vec<StickEntry>,
    /// The camera the mouse turns; `None` for a map without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look: Option<LookEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill: Vec<SkillEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aim: Option<AimEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<CancelEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub swipe: Vec<SwipeEntry>,
    #[serde(flatten)]
    pub rest: toml::Table,
}

impl MapFile {
    /// Reads a map file, with its positions converted to a panel of `panel` pixels on which
    /// Android has the `logical` size, if any.
    pub fn parse(
        text: &str,
        panel: (u32, u32),
        logical: Option<(u32, u32)>,
    ) -> Result<Self, String> {
        let mut table: toml::Table = toml::from_str(text).map_err(|err| err.to_string())?;
        crate::keymap::fit(&mut table, panel, logical)?;
        table
            .try_into()
            .map_err(|err: toml::de::Error| err.to_string())
    }

    pub fn to_text(&self) -> Result<String, String> {
        toml::to_string(self).map_err(|err| err.to_string())
    }

    /// Whether anything in the map is at a position.
    fn placed(&self) -> bool {
        !self.tap.is_empty()
            || !self.stick.is_empty()
            || self.look.is_some()
            || !self.skill.is_empty()
            || self.aim.is_some()
            || self.cancel.is_some()
            || !self.swipe.is_empty()
            || self.rest.contains_key("zoom")
    }

    /// Whether every marker is on a screen of this size.
    fn fits(&self, (width, height): (u32, u32)) -> bool {
        let on = |at: &[u32; 2]| at[0] < width && at[1] < height;
        self.tap.iter().all(|tap| on(&tap.at))
            && self.stick.iter().all(|stick| on(&stick.center))
            && self.look.iter().all(|look| on(&look.center))
            && self.skill.iter().all(|skill| on(&skill.at))
            && self
                .aim
                .iter()
                .filter_map(|aim| aim.center.as_ref())
                .all(on)
            && self.cancel.iter().all(|cancel| on(&cancel.at))
            && self.swipe.iter().all(|s| on(&s.from) && on(&s.to))
    }

    /// The screen the positions are of, if the map says.
    fn size(&self) -> Option<(u32, u32)> {
        let side = |index| u32::try_from(self.rest.get("size")?.get(index)?.as_integer()?).ok();
        Some((side(0)?, side(1)?))
    }

    fn set_size(&mut self, (width, height): (u32, u32)) {
        let size = vec![i64::from(width), i64::from(height)];
        self.rest.insert("size".to_owned(), size.into());
    }

    /// The file's text for a map whose positions are the panel's: of the part Android draws into
    /// (see `keymap::unfit`), so that it is converted rightly in any other shape.
    fn text_for(&self, panel: (u32, u32), logical: Option<(u32, u32)>) -> Result<String, String> {
        let mut table = toml::Table::try_from(self).map_err(|err| err.to_string())?;
        crate::keymap::unfit(&mut table, panel, logical);
        let map: Self = table
            .try_into()
            .map_err(|err: toml::de::Error| err.to_string())?;
        map.to_text()
    }
}

/// What a click on the picture or a key press goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Waiting {
    Nothing,
    /// Where the new tap is.
    TapPlace,
    /// Which key the tap at this index is.
    TapKey(usize),
    /// Where the new stick's centre is.
    StickPlace,
    /// Which key pushes the stick at this index this way: 0 up, 1 down, 2 left, 3 right.
    StickKey(usize, usize),
    /// Where the camera's finger drags from.
    LookPlace,
    SkillPlace,
    SkillKey(usize),
    CancelPlace,
    CancelKey,
    CharacterPlace,
    SwipeFrom,
    SwipeTo([u32; 2]),
    SwipeKey(usize),
}

pub struct Editor {
    path: PathBuf,
    map: MapFile,
    waiting: Waiting,
    status: String,
    /// The guest panel's own size, which the positions are in.
    panel: (u32, u32),
    /// The logical size Android has, if any.
    logical: Option<(u32, u32)>,
    /// The upright picture's size when last drawn: which way the screen is held.
    picture: Option<(u32, u32)>,
    /// The map as `reshape` last left it, and the file text it was converted from.
    source: Option<(MapFile, String)>,
    /// The map as it was opened, to tell whether closing would lose anything.
    opened: String,
}

impl Editor {
    /// Opens the key map at `path`, or a new one if there is no file there yet.
    pub fn open(
        path: &Path,
        panel: (u32, u32),
        logical: Option<(u32, u32)>,
    ) -> Result<Self, String> {
        if path.as_os_str().is_empty() {
            return Err(text::KEYMAP_NEEDS_PATH.to_owned());
        }
        let map = match std::fs::read_to_string(path) {
            Ok(text) => MapFile::parse(&text, panel, logical)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => MapFile::default(),
            Err(err) => return Err(crate::copy::file(path, &err)),
        };
        let opened = map.to_text().unwrap_or_default();
        Ok(Self {
            path: path.to_owned(),
            map,
            waiting: Waiting::Nothing,
            status: String::new(),
            panel,
            logical,
            picture: None,
            source: None,
            opened,
        })
    }

    /// Android has another logical size: moves the positions to where they are now. Converting
    /// does not reverse exactly, so until the map is edited it is converted from the same text.
    pub fn reshape(&mut self, logical: Option<(u32, u32)>) {
        let panel = self.panel;
        let source = match self.source.take() {
            Some((shown, text)) if shown == self.map => Some(text),
            _ => self
                .map
                .size()
                .and_then(|_| self.map.text_for(panel, self.logical).ok()),
        };
        let Some(text) = source else {
            // No size: the positions are the panel's whatever its shape.
            self.logical = logical;
            return;
        };
        if let Ok(map) = MapFile::parse(&text, panel, logical) {
            let unchanged = self.map.to_text().unwrap_or_default() == self.opened;
            if unchanged {
                self.opened = map.to_text().unwrap_or_default();
            }
            self.source = Some((map.clone(), text));
            self.map = map;
            self.logical = logical;
        }
    }

    /// Whether the map is for the screen held the other way from how it is now.
    fn other_way(&self) -> bool {
        let wide = |(width, height): (u32, u32)| width > height;
        self.map.placed()
            && matches!((self.map.size(), self.picture),
                (Some(size), Some(picture)) if wide(size) != wide(picture))
    }

    /// Whether closing now would lose a change; if it would, the editor says so and stays.
    pub fn keeps_open(&mut self) -> bool {
        let changed = self.map.to_text().unwrap_or_default() != self.opened;
        if changed {
            self.status = text::UNSAVED.to_owned();
        }
        changed
    }

    /// Whether the next key press is for the editor.
    pub fn wants_key(&self) -> bool {
        matches!(
            self.waiting,
            Waiting::TapKey(_)
                | Waiting::StickKey(..)
                | Waiting::SkillKey(_)
                | Waiting::CancelKey
                | Waiting::SwipeKey(_)
        )
    }

    /// A key, by the window system's name for it.
    pub fn key(&mut self, name: &str) {
        match self.waiting {
            Waiting::TapKey(index) => {
                if let Some(tap) = self.map.tap.get_mut(index) {
                    tap.key = name.to_owned();
                }
                self.waiting = Waiting::Nothing;
            }
            Waiting::StickKey(index, way) => {
                if let Some(stick) = self.map.stick.get_mut(index) {
                    *[
                        &mut stick.up,
                        &mut stick.down,
                        &mut stick.left,
                        &mut stick.right,
                    ][way] = name.to_owned();
                }
                self.waiting = if way + 1 < text::STICK_WAYS.len() {
                    Waiting::StickKey(index, way + 1)
                } else {
                    Waiting::Nothing
                };
            }
            Waiting::SkillKey(index) => {
                if let Some(skill) = self.map.skill.get_mut(index) {
                    skill.key = name.to_owned();
                }
                self.waiting = Waiting::Nothing;
            }
            Waiting::SwipeKey(index) => {
                if let Some(swipe) = self.map.swipe.get_mut(index) {
                    swipe.key = name.to_owned();
                }
                self.waiting = Waiting::Nothing;
            }
            Waiting::CancelKey => {
                if let Some(cancel) = self.map.cancel.as_mut() {
                    cancel.key = name.to_owned();
                }
                self.waiting = Waiting::Nothing;
            }
            _ => {}
        }
    }

    /// A click on the upright guest pixel `at`.
    fn click(&mut self, at: [u32; 2]) {
        match self.waiting {
            Waiting::TapPlace => {
                self.map.tap.push(TapEntry {
                    key: String::new(),
                    at,
                    rest: toml::Table::new(),
                });
                self.waiting = Waiting::TapKey(self.map.tap.len() - 1);
            }
            Waiting::StickPlace => {
                self.map.stick.push(StickEntry {
                    center: at,
                    radius: EDITOR_STICK_RADIUS,
                    ..StickEntry::default()
                });
                self.waiting = Waiting::StickKey(self.map.stick.len() - 1, 0);
            }
            Waiting::LookPlace => {
                let mut rest = toml::Table::new();
                // The mouse turns the view as soon as the map loads, as in PC games.
                rest.insert("start".to_owned(), toml::Value::Boolean(true));
                self.map.look = Some(LookEntry {
                    center: at,
                    radius: EDITOR_LOOK_RADIUS,
                    rest,
                });
                self.waiting = Waiting::Nothing;
            }
            Waiting::SkillPlace => {
                self.map.skill.push(SkillEntry {
                    key: String::new(),
                    at,
                    radius: EDITOR_SKILL_RADIUS,
                });
                self.waiting = Waiting::SkillKey(self.map.skill.len() - 1);
            }
            Waiting::CancelPlace => {
                self.map.cancel = Some(CancelEntry {
                    key: String::new(),
                    at,
                });
                self.waiting = Waiting::CancelKey;
            }
            Waiting::SwipeFrom => self.waiting = Waiting::SwipeTo(at),
            Waiting::SwipeTo(from) => {
                self.map.swipe.push(SwipeEntry {
                    key: String::new(),
                    from,
                    to: at,
                    ms: None,
                });
                self.waiting = Waiting::SwipeKey(self.map.swipe.len() - 1);
            }
            Waiting::CharacterPlace => {
                self.map.aim.get_or_insert_default().center = Some(at);
                self.waiting = Waiting::Nothing;
            }
            _ => {}
        }
    }

    /// What the editor is waiting for, in words.
    fn prompt(&self) -> String {
        if self.other_way() {
            return text::KEYMAP_TURN_SCREEN.to_owned();
        }
        match self.waiting {
            Waiting::Nothing => text::KEYMAP_EDIT_HINT.to_owned(),
            Waiting::TapPlace | Waiting::StickPlace => text::CLICK_PLACE.to_owned(),
            Waiting::LookPlace => text::CLICK_LOOK.to_owned(),
            Waiting::TapKey(_) | Waiting::SkillKey(_) | Waiting::SwipeKey(_) => {
                text::PRESS_KEY.to_owned()
            }
            Waiting::SwipeFrom => text::CLICK_SWIPE_FROM.to_owned(),
            Waiting::SwipeTo(_) => text::CLICK_SWIPE_TO.to_owned(),
            Waiting::SkillPlace => text::CLICK_SKILL.to_owned(),
            Waiting::CancelPlace => text::CLICK_CANCEL.to_owned(),
            Waiting::CancelKey => text::PRESS_CANCEL.to_owned(),
            Waiting::CharacterPlace => text::CLICK_CHARACTER.to_owned(),
            Waiting::StickKey(_, way) => text::press_way(text::STICK_WAYS[way]),
        }
    }

    /// Writes the map. A map the emulator would refuse is not written.
    fn save(&self) -> Result<(), String> {
        let mut map = self.map.clone();
        // A map from before maps said their screen is given one while its positions are plainly
        // the whole panel's: Android has no logical size, and they all fit the screen as held.
        if let (None, None, Some((width, height))) = (map.size(), self.logical, self.picture) {
            map.set_size((width, height));
            if crate::keymap::Mapper::parse(&map.to_text()?, self.panel).is_err()
                || !map.fits((width, height))
            {
                map = self.map.clone();
            }
        }
        let text = map.text_for(self.panel, self.logical)?;
        crate::keymap::Mapper::parse_shaped(&text, self.panel, self.logical)?;
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|err| crate::copy::file(dir, &err))?;
        }
        // The first save keeps the file as it was; later saves would only back up the editor's own
        // comment-less output over it.
        let mut backup = self.path.as_os_str().to_owned();
        backup.push(crate::config::KEYMAP_BACKUP_SUFFIX);
        let backup = PathBuf::from(backup);
        if self.path.is_file() && !backup.exists() {
            std::fs::copy(&self.path, &backup).map_err(|err| crate::copy::file(&backup, &err))?;
        }
        crate::instance::write_atomic(&self.path, text)
            .map_err(|err| crate::copy::file(&self.path, &err))
    }

    /// The editor's panel beside the picture.
    pub fn panel(&mut self, ui: &mut Ui, effects: &mut Vec<Effect>) {
        ui.heading(text::KEYS);
        ui.label(self.path.display().to_string());
        ui.label(self.prompt());
        ui.horizontal_wrapped(|ui| {
            if ui.button(text::ADD_TAP).clicked() {
                self.waiting = Waiting::TapPlace;
            }
            if ui.button(text::ADD_STICK).clicked() {
                self.waiting = Waiting::StickPlace;
            }
            if self.map.look.is_none() && ui.button(text::ADD_LOOK).clicked() {
                self.waiting = Waiting::LookPlace;
            }
            if ui.button(text::ADD_SKILL).clicked() {
                self.waiting = Waiting::SkillPlace;
            }
            if ui.button(text::ADD_SWIPE).clicked() {
                self.waiting = Waiting::SwipeFrom;
            }
        });
        ui.separator();
        let mut remove_tap = None;
        for (index, tap) in self.map.tap.iter_mut().enumerate() {
            ui.horizontal_wrapped(|ui| {
                ui.label(text::tap_line(short_name(&tap.key), tap.at));
                if ui.small_button(text::REBIND).clicked() {
                    self.waiting = Waiting::TapKey(index);
                }
                if ui.small_button(text::REMOVE).clicked() {
                    remove_tap = Some(index);
                }
            });
            ui.push_id(index, |ui| tap_way(ui, &mut tap.rest));
        }
        let mut remove_stick = None;
        for (index, stick) in self.map.stick.iter_mut().enumerate() {
            ui.horizontal_wrapped(|ui| {
                let keys = stick.pad.is_none();
                ui.label(if keys {
                    text::stick_line(
                        [&stick.up, &stick.down, &stick.left, &stick.right]
                            .map(|key| short_name(key)),
                        stick.center,
                    )
                } else {
                    text::pad_stick_line(stick.center)
                });
                if keys && ui.small_button(text::REBIND).clicked() {
                    self.waiting = Waiting::StickKey(index, 0);
                }
                if ui.small_button(text::REMOVE).clicked() {
                    remove_stick = Some(index);
                }
            });
            let was = stick.pad.clone();
            ui.horizontal_wrapped(|ui| {
                ui.radio_value(&mut stick.pad, None, text::FOUR_KEYS);
                for (side, name) in [("left", text::LEFT_STICK), ("right", text::RIGHT_STICK)] {
                    ui.radio_value(&mut stick.pad, Some(side.to_owned()), name);
                }
            });
            if stick.pad != was {
                if stick.pad.is_some() {
                    for key in [
                        &mut stick.up,
                        &mut stick.down,
                        &mut stick.left,
                        &mut stick.right,
                    ] {
                        key.clear();
                    }
                    self.waiting = Waiting::Nothing;
                } else if was.is_some() {
                    self.waiting = Waiting::StickKey(index, 0);
                }
            }
            ui.add(
                egui::Slider::new(&mut stick.radius, crate::config::EDITOR_STICK_RADIUS_RANGE)
                    // A map converted from another screen may be outside the range: keep it.
                    .clamping(egui::SliderClamping::Edits)
                    .text(text::RADIUS),
            );
        }
        let mut remove_look = false;
        if let Some(look) = self.map.look.as_mut() {
            ui.horizontal_wrapped(|ui| {
                ui.label(text::look_line(look.center));
                remove_look = ui.small_button(text::REMOVE).clicked();
            });
            let mut turns = look.rest.contains_key("pad");
            if ui.checkbox(&mut turns, text::PAD_TURNS).changed() {
                if turns {
                    look.rest.insert("pad".to_owned(), "right".into());
                } else {
                    look.rest.remove("pad");
                }
            }
            ui.add(
                egui::Slider::new(&mut look.radius, crate::config::EDITOR_STICK_RADIUS_RANGE)
                    // A map converted from another screen may be outside the range: keep it.
                    .clamping(egui::SliderClamping::Edits)
                    .text(text::RADIUS),
            );
        }
        if remove_look {
            self.map.look = None;
        }
        self.skill_rows(ui);
        self.swipe_rows(ui);
        if let Some(index) = remove_tap {
            self.map.tap.remove(index);
            self.waiting = Waiting::Nothing;
        }
        if let Some(index) = remove_stick {
            self.map.stick.remove(index);
            self.waiting = Waiting::Nothing;
        }
        ui.separator();
        if !self.status.is_empty() {
            ui.label(&self.status);
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button(text::SAVE_AND_USE).clicked() {
                match self.save() {
                    Ok(()) => effects.push(Effect::CloseEditor(Some(self.path.clone()))),
                    Err(why) => self.status = why,
                }
            }
            if ui.button(text::DISCARD).clicked() {
                effects.push(Effect::CloseEditor(None));
            }
        });
    }

    fn swipe_rows(&mut self, ui: &mut Ui) {
        let mut remove = None;
        for (index, swipe) in self.map.swipe.iter_mut().enumerate() {
            ui.horizontal_wrapped(|ui| {
                let key = short_name(&swipe.key);
                ui.label(text::swipe_line(key, swipe.from, swipe.to));
                if ui.small_button(text::REBIND).clicked() {
                    self.waiting = Waiting::SwipeKey(index);
                }
                if ui.small_button(text::REMOVE).clicked() {
                    remove = Some(index);
                }
            });
            let mut seconds = f64::from(swipe.ms.unwrap_or(KEYMAP_SWIPE_MS)) / 1000.0;
            let longest = f64::from(KEYMAP_SWIPE_MAX_MS) / 1000.0;
            let slider =
                egui::Slider::new(&mut seconds, crate::config::EDITOR_SWIPE_MIN_S..=longest)
                    .logarithmic(true)
                    .max_decimals(2)
                    .clamping(egui::SliderClamping::Edits)
                    .text(text::SWIPE_SECONDS);
            if ui.add(slider).changed() {
                swipe.ms = Some((seconds * 1000.0).round() as u32);
            }
        }
        if let Some(index) = remove {
            self.map.swipe.remove(index);
            self.waiting = Waiting::Nothing;
        }
    }

    /// The aimed skills and what they share: the cancel key and where the character is.
    fn skill_rows(&mut self, ui: &mut Ui) {
        if self.map.skill.is_empty() && self.map.cancel.is_none() {
            return;
        }
        let mut remove = None;
        for (index, skill) in self.map.skill.iter_mut().enumerate() {
            ui.horizontal_wrapped(|ui| {
                ui.label(text::skill_line(short_name(&skill.key), skill.at));
                if ui.small_button(text::REBIND).clicked() {
                    self.waiting = Waiting::SkillKey(index);
                }
                if ui.small_button(text::REMOVE).clicked() {
                    remove = Some(index);
                }
            });
            ui.add(
                egui::Slider::new(&mut skill.radius, crate::config::EDITOR_STICK_RADIUS_RANGE)
                    .clamping(egui::SliderClamping::Edits)
                    .text(text::DRAG_REACH),
            );
        }
        if let Some(index) = remove {
            self.map.skill.remove(index);
            self.waiting = Waiting::Nothing;
        }
        let mut remove_cancel = false;
        ui.horizontal_wrapped(|ui| match &self.map.cancel {
            Some(cancel) => {
                ui.label(text::cancel_line(short_name(&cancel.key), cancel.at));
                if ui.small_button(text::REBIND).clicked() {
                    self.waiting = Waiting::CancelKey;
                }
                remove_cancel = ui.small_button(text::REMOVE).clicked();
            }
            None => {
                if ui.button(text::ADD_CANCEL).clicked() {
                    self.waiting = Waiting::CancelPlace;
                }
            }
        });
        if remove_cancel {
            self.map.cancel = None;
            self.waiting = Waiting::Nothing;
        }
        let center = self.map.aim.as_ref().and_then(|aim| aim.center);
        ui.horizontal_wrapped(|ui| {
            ui.label(text::character_line(center));
            if ui.small_button(text::SET_CHARACTER).clicked() {
                self.waiting = Waiting::CharacterPlace;
            }
            if center.is_some()
                && ui.small_button(text::USE_MIDDLE).clicked()
                && let Some(aim) = self.map.aim.as_mut()
            {
                aim.center = None;
            }
        });
    }

    /// Markers over the picture, drawn in `rect` for an upright picture of `picture` pixels; a click
    /// there places what the editor is waiting to place.
    pub fn overlay(&mut self, ui: &mut Ui, rect: Rect, picture: (u32, u32)) {
        self.picture = Some(picture);
        if self.other_way() {
            return;
        }
        // Where the guest draws: nothing can be placed or dragged outside it.
        let shown = match self.logical {
            None => (0, 0, picture.0, picture.1),
            Some(_) => {
                let landscape = picture.0 > picture.1;
                crate::fill::held_rect(self.panel, self.logical, landscape).1
            }
        };
        let scale = rect.width() / picture.0.max(1) as f32;
        let to_screen = |at: [u32; 2]| {
            Pos2::new(
                rect.left() + at[0] as f32 * scale,
                rect.top() + at[1] as f32 * scale,
            )
        };
        let painter = ui.painter_at(rect);
        let marker = Color32::from_rgba_unmultiplied(
            crate::config::EDITOR_MARKER_RGBA[0],
            crate::config::EDITOR_MARKER_RGBA[1],
            crate::config::EDITOR_MARKER_RGBA[2],
            crate::config::EDITOR_MARKER_RGBA[3],
        );
        // Gold on obsidian whatever the window's theme: the markers lie over the game.
        let gold = crate::style::color(crate::config::style::OBSIDIAN.accent);
        let ink = crate::style::color(crate::config::style::OBSIDIAN.ink);
        let stroke = Stroke::new(crate::config::EDITOR_STROKE, gold);
        // The picture takes clicks first; markers, made after it, sit on top and take drags.
        let response = ui.interact(rect, egui::Id::unique(OVERLAY_ID), egui::Sense::click());
        if response.clicked()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            let at = [
                ((pointer.x - rect.left()) / scale) as u32,
                ((pointer.y - rect.top()) / scale) as u32,
            ];
            let (left, top, width, height) = shown;
            if (left..left + width).contains(&at[0]) && (top..top + height).contains(&at[1]) {
                // A new map is of the screen as it is held for its first marker.
                if !self.map.placed() && self.waiting != Waiting::Nothing {
                    self.map.set_size(picture);
                }
                self.click(at);
            }
        }
        let label = egui::FontId::proportional(crate::config::EDITOR_LABEL_SIZE);
        for (index, tap) in self.map.tap.iter_mut().enumerate() {
            drag_marker(ui, (TAP_MARKER_ID, index), &mut tap.at, rect, scale, shown);
            let center = to_screen(tap.at);
            painter.circle(center, EDITOR_MARKER_RADIUS, marker, stroke);
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                short_name(&tap.key),
                label.clone(),
                ink,
            );
        }
        for (index, stick) in self.map.stick.iter_mut().enumerate() {
            drag_marker(
                ui,
                (STICK_MARKER_ID, index),
                &mut stick.center,
                rect,
                scale,
                shown,
            );
            let center = to_screen(stick.center);
            let reach = stick.radius as f32 * scale;
            painter.circle_stroke(center, reach, stroke);
            painter.circle(center, EDITOR_MARKER_RADIUS, marker, stroke);
            if let Some(side) = &stick.pad {
                let name = if side == "left" {
                    text::LEFT_STICK_MARK
                } else {
                    text::RIGHT_STICK_MARK
                };
                let under = center + egui::vec2(0.0, reach);
                painter.text(under, egui::Align2::CENTER_CENTER, name, label.clone(), ink);
                continue;
            }
            // The four keys where the finger goes for each: up, down, left, right.
            let ways = [
                (&stick.up, egui::vec2(0.0, -reach)),
                (&stick.down, egui::vec2(0.0, reach)),
                (&stick.left, egui::vec2(-reach, 0.0)),
                (&stick.right, egui::vec2(reach, 0.0)),
            ];
            for (key, offset) in ways {
                painter.text(
                    center + offset,
                    egui::Align2::CENTER_CENTER,
                    short_name(key),
                    label.clone(),
                    ink,
                );
            }
        }
        if let Some(look) = self.map.look.as_mut() {
            drag_marker(
                ui,
                (LOOK_MARKER_ID, 0),
                &mut look.center,
                rect,
                scale,
                shown,
            );
            let center = to_screen(look.center);
            painter.circle_stroke(center, look.radius as f32 * scale, stroke);
            painter.circle(center, EDITOR_MARKER_RADIUS, marker, stroke);
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                text::LOOK_MARK,
                label.clone(),
                ink,
            );
        }
        let mark = |ui: &mut Ui, id, at: &mut [u32; 2], name: &str| {
            drag_marker(ui, id, at, rect, scale, shown);
            let center = to_screen(*at);
            painter.circle(center, EDITOR_MARKER_RADIUS, marker, stroke);
            painter.text(
                center,
                egui::Align2::CENTER_CENTER,
                name,
                label.clone(),
                ink,
            );
            center
        };
        for (index, skill) in self.map.skill.iter_mut().enumerate() {
            let name = short_name(&skill.key);
            let center = mark(ui, (SKILL_MARKER_ID, index), &mut skill.at, name);
            painter.circle_stroke(center, skill.radius as f32 * scale, stroke);
        }
        for (index, swipe) in self.map.swipe.iter_mut().enumerate() {
            let line = [to_screen(swipe.from), to_screen(swipe.to)];
            painter.line_segment(line, stroke);
            let name = short_name(&swipe.key);
            mark(ui, (SWIPE_FROM_ID, index), &mut swipe.from, name);
            mark(
                ui,
                (SWIPE_TO_ID, index),
                &mut swipe.to,
                text::SWIPE_END_MARK,
            );
        }
        if let Some(cancel) = self.map.cancel.as_mut() {
            let name = text::cancel_mark(short_name(&cancel.key));
            mark(ui, (CANCEL_MARKER_ID, 0), &mut cancel.at, &name);
        }
        if let Some(at) = self.map.aim.as_mut().and_then(|aim| aim.center.as_mut()) {
            mark(ui, (CHARACTER_MARKER_ID, 0), at, text::CHARACTER_MARK);
        }
    }
}

/// How a tap's finger behaves, chosen in plain words. A tap that opens a menu (`pointer`,
/// `then`) is only ever held, so it offers no choice.
fn tap_way(ui: &mut Ui, rest: &mut toml::Table) {
    if rest.contains_key("pointer") || rest.contains_key("then") {
        return;
    }
    let repeats = |value: &toml::Value| value.as_bool() != Some(false);
    let was = if rest.get("keep").and_then(toml::Value::as_bool) == Some(true) {
        TapWay::Stays
    } else if rest.get("repeat").is_some_and(repeats) {
        TapWay::Repeat
    } else {
        TapWay::Held
    };
    let mut way = was;
    ui.horizontal_wrapped(|ui| {
        ui.radio_value(&mut way, TapWay::Held, text::HELD);
        ui.radio_value(&mut way, TapWay::Repeat, text::REPEATS);
        ui.radio_value(&mut way, TapWay::Stays, text::STAYS);
    });
    if way != was {
        rest.remove("repeat");
        rest.remove("keep");
        if way == TapWay::Stays {
            rest.insert("keep".to_owned(), true.into());
        }
        if way == TapWay::Repeat {
            rest.insert("repeat".to_owned(), i64::from(KEYMAP_REPEAT_RATE).into());
        }
    }
    if way == TapWay::Repeat {
        let mut rate = rest
            .get("repeat")
            .and_then(toml::Value::as_integer)
            .unwrap_or(i64::from(KEYMAP_REPEAT_RATE));
        let range = 1..=i64::from(KEYMAP_REPEAT_MAX);
        let slider = egui::Slider::new(&mut rate, range).text(text::TIMES_A_SECOND);
        if ui.add(slider).changed() {
            rest.insert("repeat".to_owned(), rate.into());
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum TapWay {
    Held,
    Repeat,
    Stays,
}

const OVERLAY_ID: &str = "keymap editor overlay";
const TAP_MARKER_ID: &str = "keymap editor tap";
const STICK_MARKER_ID: &str = "keymap editor stick";
const LOOK_MARKER_ID: &str = "keymap editor look";
const SKILL_MARKER_ID: &str = "keymap editor skill";
const SWIPE_FROM_ID: &str = "keymap editor swipe start";
const SWIPE_TO_ID: &str = "keymap editor swipe end";
const CANCEL_MARKER_ID: &str = "keymap editor cancel";
const CHARACTER_MARKER_ID: &str = "keymap editor character";

/// Lets a marker at `at` (upright guest pixels) be dragged anywhere on the picture shown in
/// `rect`, `scale` points a pixel.
fn drag_marker(
    ui: &mut Ui,
    id: (&str, usize),
    at: &mut [u32; 2],
    rect: Rect,
    scale: f32,
    (left, top, width, height): (u32, u32, u32, u32),
) {
    let center = Pos2::new(
        rect.left() + at[0] as f32 * scale,
        rect.top() + at[1] as f32 * scale,
    );
    let grip = Rect::from_center_size(center, egui::Vec2::splat(2.0 * EDITOR_MARKER_RADIUS));
    let response = ui
        .interact(
            grip,
            egui::Id::unique(OVERLAY_ID).with(id),
            egui::Sense::drag(),
        )
        .on_hover_cursor(egui::CursorIcon::Grab);
    if response.dragged()
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let within = |value: f32, from: u32, length: u32| {
            value.clamp(from as f32, (from + length.max(1) - 1) as f32)
        };
        let x = within((pointer.x - rect.left()) / scale, left, width);
        let y = within((pointer.y - rect.top()) / scale, top, height);
        *at = [x as u32, y as u32];
    }
}
/// Key names shown on markers lose these window-system prefixes ("KeyW" shows as "W").
const NAME_PREFIXES: [&str; 2] = ["Key", "Digit"];

fn short_name(name: &str) -> &str {
    NAME_PREFIXES
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix).filter(|rest| !rest.is_empty()))
        .unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPLAY: (u32, u32) = (1280, 1280);

    #[test]
    fn a_map_made_by_clicking_and_pressing_is_one_the_emulator_reads() {
        let mut editor = Editor {
            path: PathBuf::new(),
            map: MapFile::default(),
            waiting: Waiting::TapPlace,
            status: String::new(),
            panel: DISPLAY,
            logical: None,
            picture: None,
            source: None,
            opened: MapFile::default().to_text().unwrap(),
        };
        assert!(!editor.keeps_open(), "nothing placed yet: closes");
        editor.click([1100, 600]);
        assert!(editor.wants_key());
        editor.key("Space");
        editor.waiting = Waiting::StickPlace;
        editor.click([200, 550]);
        for name in ["KeyW", "KeyS", "KeyA", "KeyD"] {
            editor.key(name);
        }
        assert!(!editor.wants_key());
        assert!(
            editor.keeps_open(),
            "a closing editor keeps what was placed"
        );
        let text = editor.map.to_text().unwrap();
        crate::keymap::Mapper::parse(&text, DISPLAY).unwrap();
        assert_eq!(editor.map.stick[0].left, "KeyA");
        assert_eq!(editor.map.tap[0].at, [1100, 600]);
    }

    #[test]
    fn parts_the_editor_does_not_show_are_kept() {
        let original = "toggle = \"F12\"\n\n[[tap]]\nkey = \"Space\"\nat = [10, 20]\n\
                        pointer = true\nthen = [[30, 40]]\n\n\
                        [look]\nkey = \"Backquote\"\ncenter = [900, 300]\nradius = 250\n";
        let map = MapFile::parse(original, DISPLAY, None).unwrap();
        let again = MapFile::parse(&map.to_text().unwrap(), DISPLAY, None).unwrap();
        assert_eq!(again, map);
        let look = again.look.as_ref().unwrap();
        assert_eq!((look.center, look.radius), ([900, 300], 250));
        assert_eq!(look.rest["key"].as_str(), Some("Backquote"));
        assert!(again.rest.contains_key("toggle"));
        assert_eq!(again.tap[0].rest["pointer"].as_bool(), Some(true));
        assert!(again.tap[0].rest.contains_key("then"));
        crate::keymap::Mapper::parse(&map.to_text().unwrap(), DISPLAY).unwrap();
    }

    #[test]
    fn saving_over_a_map_keeps_the_old_file_beside_it() {
        let dir = std::env::temp_dir().join(format!("proteus-keyedit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("map.toml");
        std::fs::create_dir_all(&dir).unwrap();
        let original = "# my notes\n[[tap]]\nkey = \"Space\"\nat = [10, 20]\n";
        std::fs::write(&path, original).unwrap();
        let editor = Editor::open(&path, DISPLAY, None).unwrap();
        editor.save().unwrap();
        let backup = dir.join(format!("map.toml{}", crate::config::KEYMAP_BACKUP_SUFFIX));
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        // A second save leaves the first backup, comments and all.
        editor.save().unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        let saved =
            MapFile::parse(&std::fs::read_to_string(&path).unwrap(), DISPLAY, None).unwrap();
        assert_eq!(saved.tap[0].at, [10, 20]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn marker_names_are_short() {
        assert_eq!(short_name("KeyW"), "W");
        assert_eq!(short_name("Digit1"), "1");
        assert_eq!(short_name("Space"), "Space");
        assert_eq!(short_name("Key"), "Key");
    }

    #[test]
    fn every_row_of_a_long_map_stays_inside_the_panel() {
        use egui_kittest::kittest::Queryable;
        let dir = std::env::temp_dir().join(format!("keyedit-fit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("com.levelinfinite.sgameGlobal.toml");
        std::fs::write(
            &path,
            "[[tap]]\nkey = \"Space\"\nat = [1988, 922]\n[[tap]]\nkey = \"KeyQ\"\nat = [1663, 943]\n\
             [[stick]]\nup = \"KeyW\"\ndown = \"KeyS\"\nleft = \"KeyA\"\nright = \"KeyD\"\n\
             center = [468, 858]\nradius = 150\n",
        )
        .unwrap();
        let editor = Editor::open(&path, DISPLAY, None).unwrap();
        let width = crate::config::PANEL_WIDTH;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(width, 900.0))
            .build_ui_state(
                |ui, editor: &mut Editor| {
                    egui::ScrollArea::vertical().show(ui, |ui| editor.panel(ui, &mut Vec::new()));
                },
                editor,
            );
        harness.run();
        let buttons = harness.query_all_by_label(text::REMOVE).count();
        assert_eq!(buttons, 3);
        for node in harness
            .query_all_by_label(text::REMOVE)
            .chain(harness.query_all_by_label(text::REBIND))
            .chain(harness.query_all_by_label(text::DISCARD))
        {
            let rect = node.rect();
            assert!(
                rect.min.x >= 0.0 && rect.max.x <= width,
                "{rect:?} outside {width}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn markers_drag_to_where_the_pointer_lets_go_and_stay_on_the_picture() {
        let editor = Editor {
            path: PathBuf::new(),
            map: MapFile::parse(
                "[[tap]]\nkey = \"Space\"\nat = [100, 100]\n[[stick]]\nup = \"KeyW\"\n\
                 down = \"KeyS\"\nleft = \"KeyA\"\nright = \"KeyD\"\ncenter = [300, 300]\n\
                 radius = 50\n",
                DISPLAY,
                None,
            )
            .unwrap(),
            waiting: Waiting::Nothing,
            status: String::new(),
            panel: DISPLAY,
            logical: None,
            picture: None,
            source: None,
            opened: String::new(),
        };
        // A 400 by 400 picture shown at half size: a point is two pixels.
        let picture = (400, 400);
        let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(200.0, 200.0));
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(200.0, 200.0))
            .build_ui_state(
                |ui, editor: &mut Editor| editor.overlay(ui, rect, picture),
                editor,
            );
        harness.run();
        let drag = |harness: &mut egui_kittest::Harness<'_, Editor>, from: Pos2, to: Pos2| {
            harness.hover_at(from);
            harness.run();
            harness.drag_at(from);
            harness.run();
            harness.hover_at(to);
            harness.run();
            harness.drop_at(to);
            harness.run();
        };
        drag(&mut harness, Pos2::new(50.0, 50.0), Pos2::new(120.0, 30.0));
        assert_eq!(harness.state().map.tap[0].at, [240, 60]);
        // Dragged off the picture, a marker stops at its edge.
        drag(
            &mut harness,
            Pos2::new(150.0, 150.0),
            Pos2::new(260.0, 180.0),
        );
        assert_eq!(harness.state().map.stick[0].center, [399, 360]);
        // A drag is not a click: nothing new was placed.
        assert_eq!(harness.state().map.tap.len(), 1);
    }

    #[test]
    fn a_camera_placed_in_the_editor_turns_with_the_mouse_and_alt_frees_it() {
        let mut editor = Editor {
            path: PathBuf::new(),
            map: MapFile::default(),
            waiting: Waiting::Nothing,
            status: String::new(),
            panel: DISPLAY,
            logical: None,
            picture: None,
            source: None,
            opened: String::new(),
        };
        editor.waiting = Waiting::LookPlace;
        editor.click([900, 400]);
        assert_eq!(editor.waiting, Waiting::Nothing);
        let text = editor.map.to_text().unwrap();
        let mut map = crate::keymap::Mapper::parse(&text, DISPLAY).unwrap();
        assert!(map.wants_pointer(), "turns the view from the start: {text}");
        let alt = crate::input::key_code(crate::config::POINTER_KEY).unwrap();
        map.key(alt, true);
        assert!(!map.wants_pointer(), "Left Alt frees the pointer");
        // A camera the file already had keeps what the editor does not show.
        let kept = MapFile::parse(
            "[look]\nkey = \"Backquote\"\ncenter = [1, 2]\nradius = 3\nsensitivity = 2.0\n",
            DISPLAY,
            None,
        )
        .unwrap();
        let again = kept.to_text().unwrap();
        assert!(again.contains("key = \"Backquote\"") && again.contains("sensitivity = 2.0"));
    }

    #[test]
    fn a_map_made_for_another_screen_is_edited_and_saved_in_this_ones_size() {
        let dir = std::env::temp_dir().join(format!("keyedit-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("map.toml");
        let preset =
            include_str!("../../../assets/keymaps/presets/com.kurogame.wutheringwaves.global.toml");
        std::fs::write(&path, preset).unwrap();
        let panel = crate::config::DEFAULT_DISPLAY;
        let mut editor = Editor::open(&path, panel, None).unwrap();
        assert!(!editor.keeps_open(), "opening alone changes nothing");
        editor.save().unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(MapFile::parse(&saved, panel, None).unwrap(), editor.map);
        assert_eq!(editor.map.rest["size"], toml::Value::from(vec![1280, 720]));
        assert_eq!(editor.map.rest["zoom"]["spread"].as_integer(), Some(133));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_map_edited_in_a_reshaped_window_is_right_in_every_shape() {
        let dir = std::env::temp_dir().join(format!("keyedit-shape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("map.toml");
        let (panel, narrow) = ((2400, 1080), Some((1440, 1080)));
        let mut editor = Editor::open(&path, panel, narrow).unwrap();
        editor.picture = Some(panel);
        editor.map.set_size(panel);
        editor.waiting = Waiting::TapPlace;
        // By the bottom right corner of the picture, which starts 480 in.
        editor.click([1860, 1000]);
        editor.key("Space");
        editor.save().unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        let at = |logical| MapFile::parse(&saved, panel, logical).unwrap().tap[0].at;
        assert_eq!(at(narrow), [1860, 1000]);
        assert_eq!(at(None), [2320, 973]);
        let mut again = Editor::open(&path, panel, narrow).unwrap();
        assert_eq!(again.map, editor.map);
        // The window changes shape while the editor is open.
        again.reshape(None);
        assert_eq!(again.map.tap[0].at, [2320, 973]);
        assert!(
            !again.keeps_open(),
            "moving with the window is not a change"
        );
        again.reshape(narrow);
        assert_eq!(again.map.tap[0].at, [1860, 1000]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_map_without_a_size_gets_one_only_where_its_positions_are_plain() {
        let dir = std::env::temp_dir().join(format!("keyedit-old-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("map.toml");
        let panel = (2400, 1080);
        for (logical, picture, size) in [
            (None, panel, Some(panel)),
            (Some((1440, 1080)), panel, None),
            (None, (1080, 2400), None),
        ] {
            std::fs::write(&path, "[[tap]]\nkey = \"Space\"\nat = [2000, 900]\n").unwrap();
            let mut editor = Editor::open(&path, panel, logical).unwrap();
            editor.picture = Some(picture);
            editor.save().unwrap();
            let saved = std::fs::read_to_string(&path).unwrap();
            let map: MapFile = toml::from_str(&saved).unwrap();
            assert_eq!((map.size(), map.tap[0].at), (size, [2000, 900]));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saving_in_one_shape_after_another_does_not_move_the_map() {
        let dir = std::env::temp_dir().join(format!("keyedit-drift-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("map.toml");
        // A landscape screen with a 4:3 and a square middle, on panels held either way.
        for (panel, logical) in [
            ((2400, 1080), (1440, 1080)),
            ((2400, 1080), (1080, 1080)),
            ((1080, 2400), (1080, 1080)),
        ] {
            let text = "size = [2400, 1080]\n[[stick]]\nup = \"KeyW\"\ndown = \"KeyS\"\n\
                        left = \"KeyA\"\nright = \"KeyD\"\ncenter = [2300, 1000]\nradius = 64\n";
            std::fs::write(&path, text).unwrap();
            let save = |logical| {
                let mut editor = Editor::open(&path, panel, logical).unwrap();
                editor.picture = Some((2400, 1080));
                editor.save().unwrap();
                editor.map
            };
            let first = save(Some(logical));
            save(Some(logical));
            save(None);
            let again = save(Some(logical));
            // Positions are whole pixels: converting there and back may lose one.
            let (was, is) = (&first.stick[0], &again.stick[0]);
            let near = |a: u32, b: u32| a.abs_diff(b) <= 1;
            assert!(
                near(was.center[0], is.center[0])
                    && near(was.center[1], is.center[1])
                    && near(was.radius, is.radius),
                "{panel:?} {logical:?}: {was:?} {is:?}"
            );
            assert_eq!(save(None).size(), Some((2400, 1080)));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_maps_first_marker_records_the_screen_as_held() {
        for picture in [(400, 200), (200, 400)] {
            let editor = Editor {
                path: PathBuf::new(),
                map: MapFile::default(),
                waiting: Waiting::TapPlace,
                status: String::new(),
                panel: (400, 200),
                logical: None,
                picture: None,
                source: None,
                opened: String::new(),
            };
            let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(200.0, 200.0));
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(200.0, 200.0))
                .build_ui_state(
                    move |ui, editor: &mut Editor| editor.overlay(ui, rect, picture),
                    editor,
                );
            harness.run();
            let at = Pos2::new(20.0, 20.0);
            harness.hover_at(at);
            harness.run();
            harness.drag_at(at);
            harness.run();
            harness.drop_at(at);
            harness.run();
            assert_eq!(harness.state().map.tap.len(), 1);
            assert_eq!(harness.state().map.size(), Some(picture));
        }
    }

    /// Every kind of control, for a person to look at: the panel beside a stand-in picture.
    #[test]
    #[ignore = "renders review images; needs a GPU and PROTEUS_UI_REVIEW"]
    fn review_the_key_map_editor() {
        let map = "size = [1280, 720]\n[[tap]]\nkey = \"Space\"\nat = [1160, 640]\n\
                   [[stick]]\npad = \"right\"\ncenter = [500, 560]\nradius = 80\n\
                   [[tap]]\nkey = \"KeyF\"\nat = [1060, 640]\nrepeat = 10\n\
                   [[stick]]\nup = \"KeyW\"\ndown = \"KeyS\"\nleft = \"KeyA\"\nright = \"KeyD\"\n\
                   center = [220, 520]\nradius = 110\n[[skill]]\nkey = \"KeyQ\"\nat = [960, 620]\n\
                   radius = 90\n[aim]\ncenter = [640, 360]\n[cancel]\nkey = \"KeyX\"\n\
                   at = [1180, 110]\n\
                   [[swipe]]\nkey = \"KeyV\"\nfrom = [880, 200]\nto = [420, 200]\n";
        let mut editor = Editor {
            path: PathBuf::from("MOBA.toml"),
            map: MapFile::parse(map, (1280, 720), None).unwrap(),
            waiting: Waiting::Nothing,
            status: String::new(),
            panel: (1280, 720),
            logical: None,
            picture: None,
            source: None,
            opened: String::new(),
        };
        let side = crate::config::PANEL_WIDTH;
        let picture = egui::vec2(960.0, 540.0);
        for (name, waiting) in [
            ("keyedit", Waiting::Nothing),
            ("keyedit-adding", Waiting::CancelKey),
        ] {
            editor.waiting = waiting;
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(picture.x + side, 900.0))
                .build_ui_state(
                    |ui, editor: &mut Editor| {
                        egui::Panel::right("review panel")
                            .exact_size(side)
                            .show(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .show(ui, |ui| editor.panel(ui, &mut Vec::new()));
                            });
                        egui::CentralPanel::no_frame().show(ui, |ui| {
                            let rect = Rect::from_min_size(ui.max_rect().min, picture);
                            ui.painter().rect_filled(rect, 0.0, Color32::from_gray(60));
                            editor.overlay(ui, rect, (1280, 720));
                        });
                    },
                    editor,
                );
            harness.run();
            crate::style::review(&mut harness, name);
            editor = harness.into_state();
        }
    }
}
