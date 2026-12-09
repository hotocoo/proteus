//! How the emulator's windows look: the Hesperides design system's Obsidian theme. Raised things
//! (cards, the primary action) are lit from above and cast a shadow; fields and the figures are
//! wells cut into the surface; the open panel wears gold.

use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin, Mesh,
    Pos2, Rect, Response, RichText, Sense, Shadow, Shape, Stroke, StrokeKind, Ui, Vec2,
};

use crate::config::style as tune;

#[path = "icons.rs"]
pub mod icons;
use icons::{Icon, Part};

/// The font families besides egui's two: Cormorant for headings, Jost Medium for buttons,
/// Cinzel for inscriptions.
const DISPLAY: &str = "display";
const LABEL: &str = "label";
const INSCRIPTION: &str = "inscription";

/// The design system's faces, as embedded files (static instances of its variable fonts; the
/// licences are beside them in assets/fonts).
const FACES: [(&str, &[u8]); 5] = [
    (
        "Jost",
        include_bytes!("../../../assets/fonts/Jost-Regular.ttf"),
    ),
    (
        "Jost Medium",
        include_bytes!("../../../assets/fonts/Jost-Medium.ttf"),
    ),
    (
        "Cormorant Garamond",
        include_bytes!("../../../assets/fonts/CormorantGaramond-Medium.ttf"),
    ),
    (
        "Cinzel",
        include_bytes!("../../../assets/fonts/Cinzel-SemiBold.ttf"),
    ),
    (
        "DM Mono",
        include_bytes!("../../../assets/fonts/DMMono-Regular.ttf"),
    ),
];

/// Sets the theme and fonts on `ctx`. Called once per window.
pub fn apply(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    ctx.all_styles_mut(|style| {
        style.visuals = visuals();
        let spacing = &mut style.spacing;
        spacing.item_spacing = egui::vec2(tune::GAP, tune::GAP);
        spacing.button_padding = egui::vec2(tune::BUTTON_PAD_X, tune::BUTTON_PAD_Y);
        spacing.interact_size.y = tune::ROW_HEIGHT;
        spacing.slider_width = tune::SLIDER_WIDTH;
        for (text_style, font) in style.text_styles.iter_mut() {
            *font = match text_style {
                egui::TextStyle::Heading => {
                    FontId::new(tune::HEADING_SIZE, FontFamily::Name(DISPLAY.into()))
                }
                egui::TextStyle::Button => {
                    FontId::new(tune::BUTTON_SIZE, FontFamily::Name(LABEL.into()))
                }
                egui::TextStyle::Small => FontId::proportional(tune::SMALL_SIZE),
                egui::TextStyle::Monospace => FontId::monospace(tune::MONO_SIZE),
                _ => FontId::proportional(tune::BODY_SIZE),
            };
        }
    });
}

/// The design system's faces first, egui's own after them for the symbols they lack.
fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    for (name, bytes) in FACES {
        fonts
            .font_data
            .insert(name.to_owned(), Arc::new(FontData::from_static(bytes)));
    }
    let fallback = |family: FontFamily| fonts.families.get(&family).cloned().unwrap_or_default();
    let proportional = fallback(FontFamily::Proportional);
    let monospace = fallback(FontFamily::Monospace);
    let first = |face: &str, rest: &[String]| {
        std::iter::once(face.to_owned())
            .chain(rest.iter().cloned())
            .collect::<Vec<_>>()
    };
    let families = [
        (FontFamily::Proportional, first("Jost", &proportional)),
        (FontFamily::Monospace, first("DM Mono", &monospace)),
        (
            FontFamily::Name(DISPLAY.into()),
            first("Cormorant Garamond", &proportional),
        ),
        (
            FontFamily::Name(LABEL.into()),
            first("Jost Medium", &proportional),
        ),
        (
            FontFamily::Name(INSCRIPTION.into()),
            first("Cinzel", &proportional),
        ),
    ];
    fonts.families.extend(families);
    fonts
}

/// `name`'s family once `apply` has installed the theme's fonts, else egui's own: a window laid
/// out without the theme (a test's) still draws.
fn family(ctx: &egui::Context, name: &str) -> FontFamily {
    let family = FontFamily::Name(name.into());
    let installed = ctx.fonts(|fonts| fonts.definitions().families.contains_key(&family));
    if installed {
        family
    } else {
        FontFamily::Proportional
    }
}

fn visuals() -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = color(tune::SURFACE);
    visuals.window_fill = color(tune::SURFACE_OVERLAY);
    visuals.window_stroke = Stroke::new(tune::STROKE, color(tune::LINE));
    visuals.window_corner_radius = CornerRadius::same(tune::WINDOW_RADIUS);
    visuals.menu_corner_radius = CornerRadius::same(tune::CARD_RADIUS);
    visuals.window_shadow = shadow(tune::SHADOW_WINDOW);
    visuals.popup_shadow = shadow(tune::SHADOW_FLOAT);
    visuals.extreme_bg_color = color(tune::BG_SUNKEN);
    visuals.code_bg_color = color(tune::BG_SUNKEN);
    visuals.faint_bg_color = color(tune::SURFACE_RAISED);
    visuals.hyperlink_color = color(tune::ACCENT);
    visuals.error_fg_color = color(tune::DANGER);
    visuals.selection.bg_fill = color(tune::ACCENT_SOFT);
    visuals.selection.stroke = Stroke::new(tune::STROKE, color(tune::ACCENT));
    visuals.text_cursor.stroke = Stroke::new(tune::FOCUS_STROKE, color(tune::ACCENT));
    // A slider's run up to its round thumb is tinted gold.
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = egui::style::HandleShape::Circle;
    let radius = CornerRadius::same(tune::RADIUS);
    let edge = |rgb| Stroke::new(tune::STROKE, color(rgb));
    let widgets = &mut visuals.widgets;
    for (widget, fill, bg, stroke, ink) in [
        // Labels and separators.
        (
            &mut widgets.noninteractive,
            tune::SURFACE,
            tune::SURFACE,
            tune::LINE_FAINT,
            tune::INK_MUTED,
        ),
        // A control at rest: raised, with the 3:1 edge; boxes and tracks are wells.
        (
            &mut widgets.inactive,
            tune::SURFACE_RAISED,
            tune::BG_SUNKEN,
            tune::LINE_STRONG,
            tune::INK,
        ),
        // Under the pointer the edge turns gold.
        (
            &mut widgets.hovered,
            tune::BUTTON_HOVER,
            tune::BUTTON_HOVER,
            tune::ACCENT,
            tune::ACCENT_STRONG,
        ),
        (
            &mut widgets.active,
            tune::ACCENT_SOFT,
            tune::ACCENT_SOFT,
            tune::ACCENT,
            tune::INK,
        ),
        (
            &mut widgets.open,
            tune::ACCENT_SOFT,
            tune::ACCENT_SOFT,
            tune::ACCENT,
            tune::ACCENT_STRONG,
        ),
    ] {
        widget.weak_bg_fill = color(fill);
        widget.bg_fill = color(bg);
        widget.bg_stroke = edge(stroke);
        widget.fg_stroke = edge(ink);
        widget.corner_radius = radius;
        widget.expansion = 0.0;
    }
    visuals
}

pub fn color(rgb: [u8; 3]) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

fn tint(rgba: [u8; 4]) -> Color32 {
    Color32::from_rgba_unmultiplied(rgba[0], rgba[1], rgba[2], rgba[3])
}

fn shadow((offset, blur, spread, alpha): ([i8; 2], u8, u8, u8)) -> Shadow {
    Shadow {
        offset,
        blur,
        spread,
        color: Color32::from_black_alpha(alpha),
    }
}

/// A fill that runs down `rect` through `stops` (fraction of the height, colour).
fn gradient(rect: Rect, stops: &[(f32, Color32)]) -> Shape {
    let mut mesh = Mesh::default();
    for &(at, shade) in stops {
        let y = rect.top() + at * rect.height();
        mesh.colored_vertex(Pos2::new(rect.left(), y), shade);
        mesh.colored_vertex(Pos2::new(rect.right(), y), shade);
    }
    for band in 0..stops.len().saturating_sub(1) as u32 {
        let top = 2 * band;
        mesh.add_triangle(top, top + 1, top + 2);
        mesh.add_triangle(top + 1, top + 2, top + 3);
    }
    Shape::mesh(mesh)
}

/// The lit line just inside a raised thing's top edge, clear of its corners.
fn highlight(rect: Rect) -> Shape {
    let inset = f32::from(tune::CARD_RADIUS);
    let y = rect.top() + tune::STROKE;
    Shape::line_segment(
        [
            Pos2::new(rect.left() + inset, y),
            Pos2::new(rect.right() - inset, y),
        ],
        Stroke::new(tune::STROKE, tint(tune::LINE_HIGHLIGHT)),
    )
}

/// A plinth: a raised panel lit from above, with a hairline edge and a resting shadow.
pub fn plinth(rect: Rect) -> Vec<Shape> {
    let corners = CornerRadius::same(tune::CARD_RADIUS);
    vec![
        shadow(tune::SHADOW_REST).as_shape(rect, corners).into(),
        gradient(
            rect,
            &[
                (0.0, color(tune::PLINTH_TOP)),
                (tune::PLINTH_MIDDLE, color(tune::SURFACE_RAISED)),
                (1.0, color(tune::PLINTH_FOOT)),
            ],
        ),
        Shape::rect_stroke(
            rect,
            corners,
            Stroke::new(tune::STROKE, color(tune::LINE)),
            StrokeKind::Inside,
        ),
        highlight(rect),
    ]
}

/// A well: cut into the surface, shaded along its top, lit along the ground below it.
pub fn well(rect: Rect) -> Vec<Shape> {
    let corners = CornerRadius::same(tune::CARD_RADIUS);
    let shade = Stroke::new(tune::STROKE, tint(tune::LINE_SHADE));
    let y = rect.top() + tune::STROKE;
    let below = rect.bottom() + tune::STROKE;
    vec![
        gradient(
            rect,
            &[
                (0.0, color(tune::WELL_TOP)),
                (1.0, color(tune::SURFACE_RAISED)),
            ],
        ),
        Shape::rect_stroke(
            rect,
            corners,
            Stroke::new(tune::STROKE, color(tune::LINE_FAINT)),
            StrokeKind::Inside,
        ),
        Shape::line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            shade,
        ),
        Shape::line_segment(
            [
                Pos2::new(rect.left(), below),
                Pos2::new(rect.right(), below),
            ],
            Stroke::new(tune::STROKE, tint(tune::LINE_HIGHLIGHT)),
        ),
    ]
}

/// Lays `add` out on a material drawn behind it once its size is known.
fn on(ui: &mut Ui, material: fn(Rect) -> Vec<Shape>, add: impl FnOnce(&mut Ui)) -> Rect {
    let backdrop = ui.painter().add(Shape::Noop);
    let rect = Frame::new()
        .inner_margin(Margin::same(tune::CARD_PAD))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        })
        .response
        .rect;
    ui.painter().set(backdrop, Shape::Vec(material(rect)));
    rect
}

/// A titled card holding a group of controls.
pub fn section<R>(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    ui.add_space(tune::SECTION_GAP);
    let mut out = None;
    on(ui, plinth, |ui| {
        ui.label(
            RichText::new(title)
                .font(FontId::new(
                    tune::SECTION_TITLE_SIZE,
                    family(ui.ctx(), DISPLAY),
                ))
                .color(color(tune::INK)),
        );
        ui.add_space(tune::GAP);
        out = Some(add(ui));
    });
    out.expect("the card's contents were laid out")
}

/// Figures (rate, load) set small in DM Mono in a well, each explained on hover.
pub fn figures(ui: &mut Ui, lines: &[(String, &str)]) {
    if lines.is_empty() {
        return;
    }
    on(ui, well, |ui| {
        for (line, hint) in lines {
            ui.label(
                RichText::new(line)
                    .monospace()
                    .size(tune::SMALL_SIZE)
                    .color(color(tune::INK_MUTED)),
            )
            .on_hover_text(*hint);
        }
    });
}

/// An inscription: a short name in Cinzel capitals, in gold.
pub fn inscription(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .font(FontId::new(
                tune::INSCRIPTION_SIZE,
                family(ui.ctx(), INSCRIPTION),
            ))
            .color(color(tune::ACCENT)),
    );
}

/// Draws `icon` centred in `rect`, as large as its shorter side.
pub fn icon(painter: &egui::Painter, rect: Rect, icon: Icon, ink: Color32) {
    let side = rect.width().min(rect.height());
    let scale = side / tune::ICON_GRID;
    let origin = rect.center() - Vec2::splat(side / 2.0);
    let at = |[x, y]: [f32; 2]| origin + Vec2::new(x, y) * scale;
    let weight = if side <= tune::ICON_SMALL {
        tune::ICON_STROKE_SMALL
    } else {
        tune::ICON_STROKE
    };
    let stroke = Stroke::new(weight * scale, ink);
    for part in icon {
        let shape = match part {
            Part::Line(points) => Shape::line(points.iter().copied().map(at).collect(), stroke),
            Part::Ring { center, radius } => {
                Shape::circle_stroke(at(*center), radius * scale, stroke)
            }
        };
        painter.add(shape);
    }
}

/// A quiet square button showing `icon`, named `label` for screen readers and tests, `hint` on
/// hover: no ground at rest, a veil under the pointer, a well while pressed.
pub fn tool(ui: &mut Ui, size: Vec2, icon_of: Icon, label: &str, hint: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let corners = CornerRadius::same(tune::RADIUS);
        let ink = if response.is_pointer_button_down_on() {
            painter.extend(well(rect));
            color(tune::ACCENT)
        } else if response.hovered() {
            painter.rect_filled(rect, corners, color(tune::VEIL));
            color(tune::INK)
        } else {
            color(tune::INK_MUTED)
        };
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                corners,
                Stroke::new(tune::FOCUS_STROKE, color(tune::ACCENT)),
                StrokeKind::Inside,
            );
        }
        let square = Rect::from_center_size(rect.center(), Vec2::splat(tune::ICON_SIZE));
        icon(painter, square, icon_of, ink);
    }
    response.on_hover_text(hint)
}

/// A row naming a panel, its icon first; the open one sits on gold with a gold marker.
pub fn nav(ui: &mut Ui, width: f32, icon_of: Icon, label: &str, open: bool) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, tune::NAV_HEIGHT), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), open, label)
    });
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let corners = CornerRadius::same(tune::RADIUS);
        let ink = if open {
            painter.rect_filled(rect, corners, color(tune::ACCENT_SOFT));
            painter.rect_filled(
                Rect::from_min_size(rect.min, Vec2::new(tune::NAV_MARKER, rect.height())),
                CornerRadius::ZERO,
                color(tune::ACCENT),
            );
            painter.add(highlight(rect));
            color(tune::ACCENT)
        } else if response.hovered() {
            painter.rect_filled(rect, corners, color(tune::VEIL));
            color(tune::INK)
        } else {
            color(tune::INK_MUTED)
        };
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                corners,
                Stroke::new(tune::FOCUS_STROKE, color(tune::ACCENT)),
                StrokeKind::Inside,
            );
        }
        let pad = (tune::NAV_HEIGHT - tune::ICON_SIZE) / 2.0;
        let square = Rect::from_min_size(
            rect.min + Vec2::new(pad + tune::NAV_MARKER, pad),
            Vec2::splat(tune::ICON_SIZE),
        );
        icon(painter, square, icon_of, ink);
        painter.text(
            Pos2::new(square.right() + pad, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            FontId::new(tune::BUTTON_SIZE, family(ui.ctx(), LABEL)),
            if open { color(tune::INK) } else { ink },
        );
    }
    response
}

/// A setting's name on the left and its control on the right.
pub fn row(ui: &mut Ui, name: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(tune::LABEL_WIDTH, tune::ROW_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| ui.label(RichText::new(name).color(color(tune::INK_MUTED))),
        );
        add(ui);
    });
}

/// A setting's name on a line of its own, above a wide control.
pub fn label(ui: &mut Ui, name: &str) {
    ui.label(RichText::new(name).color(color(tune::INK_MUTED)));
}

/// A short coloured word for a state: good (patina) or idle (muted).
pub fn state(ui: &mut Ui, word: &str, good: bool) {
    let shade = if good {
        tune::SUCCESS
    } else {
        tune::INK_SUBTLE
    };
    ui.label(RichText::new(word).small().color(color(shade)));
}

/// A line of quieter text under a setting.
pub fn hint(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).small().color(color(tune::INK_SUBTLE)));
}

/// What a path field chooses.
#[derive(Clone, Copy)]
pub enum Pick {
    Folder,
    File,
}

/// A path field with a button that opens the system's chooser where there is one. True if the
/// path changed.
pub fn path(ui: &mut Ui, name: &str, value: &mut String, pick: Pick, hint_text: &str) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        let button_width = tune::CHOOSE_WIDTH;
        let field_width = (ui.available_width() - button_width - tune::GAP).max(tune::GAP);
        changed |= ui
            .add(
                egui::TextEdit::singleline(value)
                    .hint_text(hint_text)
                    .desired_width(field_width),
            )
            .accessible_name(name)
            .changed();
        if chooser_available()
            && ui.button(crate::copy::gui::CHOOSE).clicked()
            && let Some(chosen) = choose(pick)
        {
            *value = chosen.display().to_string();
            changed = true;
        }
    });
    changed
}

/// A list of files, one a line in `value`: each shown with a Remove button, then a field and
/// Add (or Choose…) for another. True when the list changed.
pub fn path_list(ui: &mut Ui, name: &str, value: &mut String, pick: Pick, hint_text: &str) -> bool {
    let mut lines: Vec<String> = value
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let mut changed = false;
    let mut remove = None;
    for (index, line) in lines.iter().enumerate() {
        ui.horizontal(|ui| {
            if ui.small_button(crate::copy::gui::REMOVE_ITEM).clicked() {
                remove = Some(index);
            }
            // A long path is cut to the panel's width; all of it shows on hover.
            ui.add(egui::Label::new(line).truncate())
                .on_hover_text(line);
        });
    }
    if let Some(index) = remove {
        lines.remove(index);
        changed = true;
    }
    // What is being typed for the next entry, kept by egui between frames.
    let id = ui.scope_id().with(name);
    let mut adding: String = ui.data_mut(|data| data.get_temp(id)).unwrap_or_default();
    ui.horizontal(|ui| {
        let buttons = 2.0 * tune::CHOOSE_WIDTH + tune::GAP;
        let field_width = (ui.available_width() - buttons - tune::GAP).max(tune::GAP);
        ui.add(
            egui::TextEdit::singleline(&mut adding)
                .hint_text(hint_text)
                .desired_width(field_width),
        )
        .accessible_name(name);
        let typed = adding.trim().to_owned();
        if ui
            .add_enabled(
                !typed.is_empty(),
                egui::Button::new(crate::copy::gui::ADD_ITEM),
            )
            .clicked()
        {
            lines.push(typed);
            adding.clear();
            changed = true;
        }
        if chooser_available()
            && ui.button(crate::copy::gui::CHOOSE).clicked()
            && let Some(chosen) = choose(pick)
        {
            lines.push(chosen.display().to_string());
            changed = true;
        }
    });
    ui.data_mut(|data| data.insert_temp(id, adding));
    if changed {
        *value = lines.join("\n");
    }
    changed
}

fn chooser_available() -> bool {
    cfg!(any(target_os = "macos", windows))
}

#[cfg(any(target_os = "macos", windows))]
fn choose(pick: Pick) -> Option<std::path::PathBuf> {
    let dialog = rfd::FileDialog::new();
    match pick {
        Pick::Folder => dialog.pick_folder(),
        Pick::File => dialog.pick_file(),
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn choose(_pick: Pick) -> Option<std::path::PathBuf> {
    None
}

/// A button whose fill, edge and label are `fill`, `edge`, `ink` at rest and `hover_fill` under
/// the pointer.
fn filled(
    ui: &mut Ui,
    label: &str,
    fill: [u8; 3],
    hover_fill: [u8; 3],
    edge: [u8; 3],
    ink: [u8; 3],
) -> bool {
    ui.scope(|ui| {
        let widgets = &mut ui.visuals_mut().widgets;
        for (widget, ground) in [
            (&mut widgets.inactive, fill),
            (&mut widgets.hovered, hover_fill),
            (&mut widgets.active, fill),
        ] {
            widget.weak_bg_fill = color(ground);
            widget.bg_stroke = Stroke::new(tune::STROKE, color(edge));
            widget.fg_stroke = Stroke::new(tune::STROKE, color(ink));
        }
        ui.button(label).clicked()
    })
    .inner
}

/// The main action of a card: champagne fill, dark label.
pub fn primary(ui: &mut Ui, label: &str) -> bool {
    filled(
        ui,
        label,
        tune::ACTION,
        tune::ACTION_HOVER,
        tune::ACTION,
        tune::ON_ACTION,
    )
}

/// The step that confirms a removal: cinnabar fill, dark label.
pub fn danger(ui: &mut Ui, label: &str) -> bool {
    filled(
        ui,
        label,
        tune::DANGER,
        tune::DANGER,
        tune::DANGER,
        tune::ON_DANGER,
    )
}

/// A removal offered beside other actions: cinnabar label and edge, no fill.
pub fn danger_quiet(ui: &mut Ui, label: &str) -> bool {
    filled(
        ui,
        label,
        tune::SURFACE_RAISED,
        tune::DANGER_SOFT,
        tune::DANGER_EDGE,
        tune::DANGER,
    )
}

/// Renders `harness` to `<PROTEUS_UI_REVIEW>/<name>.png` in this theme, for a person to look at.
/// Does nothing when the variable is unset; the tests that call it are ignored by default because
/// rendering needs a GPU.
#[cfg(test)]
pub fn review<S>(harness: &mut egui_kittest::Harness<'_, S>, name: &str) {
    let Some(dir) = std::env::var_os("PROTEUS_UI_REVIEW") else {
        return;
    };
    apply(&harness.ctx);
    harness.run();
    let image = harness.render().expect("rendering needs a GPU");
    image
        .save(std::path::Path::new(&dir).join(format!("{name}.png")))
        .expect("the review folder is writable");
}
