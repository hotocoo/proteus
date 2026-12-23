//! How the emulator's windows look: the Hesperides design system, Obsidian when the system is dark
//! and Ivory when it is light. Raised things (cards) are lit from above and cast a shadow; fields
//! and the figures are wells cut into the surface; the open panel wears gold.

use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin, Mesh,
    Pos2, Rect, Response, RichText, Sense, Shadow, Shape, Stroke, StrokeKind, Ui, Vec2,
};

use crate::config::style::{self as tune, IVORY, OBSIDIAN, Palette};

#[path = "icons.rs"]
pub mod icons;
use icons::{Icon, Part};

/// The font families besides egui's two: Cormorant for headings, Jost Medium for buttons,
/// Cinzel for inscriptions.
const DISPLAY: &str = "display";
const LABEL: &str = "label";
const INSCRIPTION: &str = "inscription";

/// The coin logo as RGBA, with its side in pixels: small for the header and window icons, large for
/// the starting screen. Made from `assets/logo.svg` by `scripts/gen-logo.sh`.
pub const LOGO_SMALL: (u32, &[u8]) = (64, include_bytes!("../../../assets/icon-64.rgba"));
const LOGO: (u32, &[u8]) = (192, include_bytes!("../../../assets/logo-192.rgba"));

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

/// Sets the themes and fonts on `ctx`; it follows the system between them. Called once per
/// window, before its first frame.
pub fn apply(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    ctx.set_theme(egui::ThemePreference::System);
    for (theme, palette) in [(egui::Theme::Dark, &OBSIDIAN), (egui::Theme::Light, &IVORY)] {
        ctx.style_mut_of(theme, |style| {
            style.visuals = visuals(palette, theme);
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
}

/// The palette of the theme `visuals` belong to.
pub fn palette(visuals: &egui::Visuals) -> &'static Palette {
    if visuals.dark_mode { &OBSIDIAN } else { &IVORY }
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

fn visuals(p: &Palette, theme: egui::Theme) -> egui::Visuals {
    let mut visuals = theme.default_visuals();
    visuals.panel_fill = color(p.surface);
    visuals.window_fill = color(p.surface_overlay);
    visuals.window_stroke = Stroke::new(tune::STROKE, color(p.line));
    visuals.window_corner_radius = CornerRadius::same(tune::WINDOW_RADIUS);
    visuals.menu_corner_radius = CornerRadius::same(tune::CARD_RADIUS);
    visuals.window_shadow = shadow(p, tune::SHADOW_WINDOW, p.shadow_alpha[2]);
    visuals.popup_shadow = shadow(p, tune::SHADOW_FLOAT, p.shadow_alpha[1]);
    visuals.extreme_bg_color = color(p.bg_sunken);
    visuals.code_bg_color = color(p.bg_sunken);
    visuals.faint_bg_color = color(p.surface_raised);
    visuals.hyperlink_color = color(p.accent);
    visuals.error_fg_color = color(p.danger);
    visuals.selection.bg_fill = color(p.selection);
    visuals.selection.stroke = Stroke::new(tune::STROKE, color(p.accent));
    visuals.text_cursor.stroke = Stroke::new(tune::FOCUS_STROKE, color(p.accent));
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
            p.surface,
            p.surface,
            p.line_faint,
            p.ink_muted,
        ),
        // A control at rest: raised, with the 3:1 edge; boxes and tracks are wells.
        (
            &mut widgets.inactive,
            p.surface_raised,
            p.bg_sunken,
            p.line_strong,
            p.ink,
        ),
        // Under the pointer the edge turns gold.
        (
            &mut widgets.hovered,
            p.button_hover,
            p.button_hover,
            p.accent,
            p.accent_strong,
        ),
        (
            &mut widgets.active,
            p.accent_soft,
            p.accent_soft,
            p.accent,
            p.ink,
        ),
        (
            &mut widgets.open,
            p.accent_soft,
            p.accent_soft,
            p.accent,
            p.accent_strong,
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

fn shadow(p: &Palette, (offset, blur, spread): ([i8; 2], u8, u8), alpha: u8) -> Shadow {
    let [r, g, b] = p.shadow;
    Shadow {
        offset,
        blur,
        spread,
        color: Color32::from_rgba_unmultiplied(r, g, b, alpha),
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
fn highlight(p: &Palette, rect: Rect) -> Shape {
    let inset = f32::from(tune::CARD_RADIUS);
    let y = rect.top() + tune::STROKE;
    Shape::line_segment(
        [
            Pos2::new(rect.left() + inset, y),
            Pos2::new(rect.right() - inset, y),
        ],
        Stroke::new(tune::STROKE, tint(p.line_highlight)),
    )
}

/// A plinth: a raised panel lit from above, with a hairline edge and a resting shadow.
pub fn plinth(p: &Palette, rect: Rect) -> Vec<Shape> {
    let corners = CornerRadius::same(tune::CARD_RADIUS);
    vec![
        shadow(p, tune::SHADOW_REST, p.shadow_alpha[0])
            .as_shape(rect, corners)
            .into(),
        gradient(
            rect,
            &[
                (0.0, color(p.plinth_top)),
                (tune::PLINTH_MIDDLE, color(p.surface_raised)),
                (1.0, color(p.plinth_foot)),
            ],
        ),
        Shape::rect_stroke(
            rect,
            corners,
            Stroke::new(tune::STROKE, color(p.line)),
            StrokeKind::Inside,
        ),
        highlight(p, rect),
    ]
}

/// A well: cut into the surface, shaded along its top, lit along the ground below it.
pub fn well(p: &Palette, rect: Rect) -> Vec<Shape> {
    let corners = CornerRadius::same(tune::CARD_RADIUS);
    let shade = Stroke::new(tune::STROKE, tint(p.line_shade));
    let y = rect.top() + tune::STROKE;
    let below = rect.bottom() + tune::STROKE;
    vec![
        gradient(
            rect,
            &[(0.0, color(p.well_top)), (1.0, color(p.surface_raised))],
        ),
        Shape::rect_stroke(
            rect,
            corners,
            Stroke::new(tune::STROKE, color(p.line_faint)),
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
            Stroke::new(tune::STROKE, tint(p.line_highlight)),
        ),
    ]
}

/// Lays `add` out on a material drawn behind it once its size is known.
fn on(ui: &mut Ui, material: fn(&Palette, Rect) -> Vec<Shape>, add: impl FnOnce(&mut Ui)) -> Rect {
    let p = palette(ui.visuals());
    let backdrop = ui.painter().add(Shape::Noop);
    let rect = Frame::new()
        .inner_margin(Margin::same(tune::CARD_PAD))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        })
        .response
        .rect;
    ui.painter().set(backdrop, Shape::Vec(material(p, rect)));
    rect
}

/// A heading in Cormorant at `size`, in ink.
pub fn title(ui: &mut Ui, text: &str, size: f32) {
    let ink = color(palette(ui.visuals()).ink);
    ui.label(
        RichText::new(text)
            .font(FontId::new(size, family(ui.ctx(), DISPLAY)))
            .color(ink),
    );
}

/// Where `jump_to` leaves the title of the card to bring into view.
const JUMP_KEY: &str = "style jump";

/// Asks the card titled `title` to scroll to the top of its page the next time it is laid out.
pub fn jump_to(ctx: &egui::Context, title: &str) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(JUMP_KEY), title.to_owned()));
}

/// A titled card holding a group of controls; it scrolls into view when `jump_to` names it.
pub fn section<R>(ui: &mut Ui, title_text: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    numbered(ui, None, title_text, add)
}

/// A `section` with its number (a numeral in quiet Cinzel) above its title.
pub fn numbered<R>(
    ui: &mut Ui,
    numeral: Option<&str>,
    title_text: &str,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    ui.add_space(tune::SECTION_GAP);
    let mut out = None;
    let rect = on(ui, plinth, |ui| {
        if let Some(numeral) = numeral {
            let ink = color(palette(ui.visuals()).ink_subtle);
            ui.label(
                RichText::new(numeral)
                    .font(FontId::new(
                        tune::INSCRIPTION_SIZE,
                        family(ui.ctx(), INSCRIPTION),
                    ))
                    .color(ink),
            );
        }
        title(ui, title_text, tune::SECTION_TITLE_SIZE);
        ui.add_space(tune::GAP);
        out = Some(add(ui));
    });
    let jump = egui::Id::unique(JUMP_KEY);
    if ui
        .ctx()
        .data(|data| data.get_temp::<String>(jump))
        .as_deref()
        == Some(title_text)
    {
        ui.scroll_to_rect(rect, Some(egui::Align::TOP));
        ui.ctx().data_mut(|data| data.remove::<String>(jump));
    }
    out.expect("the card's contents were laid out")
}

/// A card on a plinth, without a title.
pub fn plinth_card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let mut out = None;
    on(ui, plinth, |ui| out = Some(add(ui)));
    out.expect("the card's contents were laid out")
}

/// A card on a plinth whose edge is gold when `lit` (the chosen one of several).
pub fn lit_card<R>(ui: &mut Ui, lit: bool, add: impl FnOnce(&mut Ui) -> R) -> R {
    let mut out = None;
    let rect = on(ui, plinth, |ui| out = Some(add(ui)));
    if lit {
        let gold = color(palette(ui.visuals()).accent);
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(tune::CARD_RADIUS),
            Stroke::new(tune::STROKE, gold),
            StrokeKind::Inside,
        );
    }
    out.expect("the card's contents were laid out")
}

/// A short status in a pill: a dot and `word`, in patina when `good`, quiet otherwise.
pub fn badge(ui: &mut Ui, word: &str, good: bool) {
    let p = palette(ui.visuals());
    let ink = color(if good { p.success } else { p.ink_subtle });
    let galley =
        ui.painter()
            .layout_no_wrap(word.to_owned(), FontId::proportional(tune::SMALL_SIZE), ink);
    let dot = 2.0 * tune::BADGE_DOT;
    let size = Vec2::new(
        tune::BADGE_PAD + dot + tune::BADGE_PAD / 2.0 + galley.size().x + tune::BADGE_PAD,
        tune::BADGE_HEIGHT,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, word));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let round = CornerRadius::same((tune::BADGE_HEIGHT / 2.0) as u8);
        painter.rect(
            rect,
            round,
            ink.gamma_multiply(tune::BADGE_GROUND),
            Stroke::new(tune::STROKE, ink.gamma_multiply(2.0 * tune::BADGE_GROUND)),
            StrokeKind::Inside,
        );
        let centre = Pos2::new(
            rect.left() + tune::BADGE_PAD + tune::BADGE_DOT,
            rect.center().y,
        );
        painter.circle_filled(centre, tune::BADGE_DOT, ink);
        painter.galley(
            Pos2::new(
                centre.x + tune::BADGE_DOT + tune::BADGE_PAD / 2.0,
                rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            ink,
        );
    }
}

/// A segmented control: `options` (icon, name) side by side in a well, the chosen one raised and
/// gold. True when the choice changed.
pub fn segmented(ui: &mut Ui, options: &[(Icon, &str)], chosen: &mut usize) -> bool {
    let p = palette(ui.visuals());
    let font = FontId::new(tune::BUTTON_SIZE, family(ui.ctx(), LABEL));
    let backdrop = ui.painter().add(Shape::Noop);
    let mut changed = false;
    let mut whole = Rect::NOTHING;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        // A right-to-left row lays the first last; the options still read left to right.
        let backwards = ui.layout().main_dir() == egui::Direction::RightToLeft;
        let order: Vec<usize> = if backwards {
            (0..options.len()).rev().collect()
        } else {
            (0..options.len()).collect()
        };
        for index in order {
            let (icon_of, name) = &options[index];
            let on = index == *chosen;
            let ink = color(if on { p.accent } else { p.ink_muted });
            let words = ui
                .painter()
                .layout_no_wrap((*name).to_owned(), font.clone(), ink);
            let pad = (tune::ROW_HEIGHT - tune::ICON_SMALL) / 2.0;
            let size = Vec2::new(
                pad + tune::ICON_SMALL + pad / 2.0 + words.size().x + pad,
                tune::ROW_HEIGHT,
            );
            let (rect, response) = ui.allocate_exact_size(size, Sense::click());
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), on, *name)
            });
            whole = whole.union(rect);
            let painter = ui.painter();
            if on {
                painter.extend(plinth(p, rect.shrink(tune::STROKE)));
            } else if response.hovered() {
                painter.rect_filled(rect, CornerRadius::same(tune::RADIUS), color(p.veil));
            }
            focus(painter, p, rect, &response);
            let square =
                Rect::from_min_size(rect.min + Vec2::splat(pad), Vec2::splat(tune::ICON_SMALL));
            icon(painter, square, icon_of, ink);
            painter.galley(
                Pos2::new(
                    square.right() + pad / 2.0,
                    rect.center().y - words.size().y / 2.0,
                ),
                words,
                ink,
            );
            if response.clicked() && !on {
                *chosen = index;
                changed = true;
            }
        }
    });
    ui.painter().set(backdrop, Shape::Vec(well(p, whole)));
    changed
}

/// An arched niche cut into the surface, `height` tall and as wide as the space, with `icon`
/// standing in it: gold and lit from within when `lit`. Clickable.
pub fn niche(ui: &mut Ui, height: f32, icon_of: Icon, lit: bool, label: &str) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    if ui.is_rect_visible(rect) {
        let p = palette(ui.visuals());
        let painter = ui.painter();
        let arch = (rect.width() / 2.0).min(height).min(f32::from(u8::MAX)) as u8;
        let corners = CornerRadius {
            nw: arch,
            ne: arch,
            sw: tune::CARD_RADIUS,
            se: tune::CARD_RADIUS,
        };
        painter.rect(
            rect,
            corners,
            color(p.well_top),
            Stroke::new(tune::STROKE, color(p.line_faint)),
            StrokeKind::Inside,
        );
        let ink = if lit {
            let glow = color(p.accent).gamma_multiply(tune::BADGE_GROUND);
            painter.circle_filled(
                Pos2::new(rect.center().x, rect.bottom() - tune::NICHE_ICON / 2.0),
                tune::NICHE_ICON / 2.0 + tune::GAP,
                glow,
            );
            color(p.accent)
        } else {
            color(p.ink_subtle)
        };
        let square = Rect::from_center_size(
            Pos2::new(
                rect.center().x,
                rect.bottom() - tune::GAP - tune::NICHE_ICON / 2.0,
            ),
            Vec2::splat(tune::NICHE_ICON),
        );
        icon(painter, square, icon_of, ink);
        focus(painter, p, rect, &response);
    }
    response
}

/// A dashed tile `size` big, offering what `title` names (with `hint` under it); clickable.
pub fn dashed_tile(ui: &mut Ui, size: Vec2, title_text: &str, hint_text: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), title_text));
    if ui.is_rect_visible(rect) {
        let p = palette(ui.visuals());
        let painter = ui.painter();
        if response.hovered() {
            painter.rect_filled(rect, CornerRadius::same(tune::CARD_RADIUS), color(p.veil));
        }
        let edge = Stroke::new(tune::STROKE, color(p.line_strong));
        let corners = [
            rect.left_top(),
            rect.right_top(),
            rect.right_bottom(),
            rect.left_bottom(),
            rect.left_top(),
        ];
        painter.extend(Shape::dashed_line(
            &corners,
            edge,
            tune::DASH,
            tune::DASH_GAP,
        ));
        focus(painter, p, rect, &response);
        let middle = rect.center();
        let square = Rect::from_center_size(
            middle - Vec2::new(0.0, tune::ICON_SIZE + tune::GAP),
            Vec2::splat(tune::ICON_SIZE * 1.5),
        );
        icon(painter, square, icons::PLUS, color(p.accent));
        painter.text(
            middle,
            egui::Align2::CENTER_CENTER,
            title_text,
            FontId::new(tune::BUTTON_SIZE, family(ui.ctx(), LABEL)),
            color(p.ink),
        );
        painter.text(
            middle + Vec2::new(0.0, tune::ICON_SIZE),
            egui::Align2::CENTER_CENTER,
            hint_text,
            FontId::proportional(tune::SMALL_SIZE),
            color(p.ink_muted),
        );
    }
    response
}

/// A note across the page: the info mark in gold, `title_text` and `body` beside it, in a well.
pub fn alert(ui: &mut Ui, title_text: &str, body: &str) {
    let p = palette(ui.visuals());
    well_card(ui, |ui| {
        ui.horizontal_top(|ui| {
            let (mark, _) = ui.allocate_exact_size(Vec2::splat(tune::ICON_SIZE), Sense::hover());
            icon(ui.painter(), mark, icons::INFO, color(p.accent));
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(title_text)
                        .font(FontId::new(tune::BODY_SIZE, family(ui.ctx(), LABEL)))
                        .color(color(p.ink)),
                );
                hint(ui, body);
            });
        });
    });
}

/// Terms and their values, one under the other; a `mono` value is set in DM Mono.
pub fn terms(ui: &mut Ui, items: &[(&str, String, bool)]) {
    let p = palette(ui.visuals());
    for (term, value, mono) in items {
        ui.label(RichText::new(*term).small().color(color(p.ink_subtle)));
        let value = RichText::new(value).color(color(p.ink));
        ui.add(egui::Label::new(if *mono { value.monospace() } else { value }).truncate());
        ui.add_space(tune::GAP / 2.0);
    }
}

/// A sunken panel, for what sits below the surface: the figures, an empty list.
pub fn well_card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let mut out = None;
    on(ui, well, |ui| out = Some(add(ui)));
    out.expect("the well's contents were laid out")
}

/// Figures (rate, load) set small in DM Mono in a well, each explained on hover.
pub fn figures(ui: &mut Ui, lines: &[(String, &str)]) {
    if lines.is_empty() {
        return;
    }
    let ink = color(palette(ui.visuals()).ink_muted);
    well_card(ui, |ui| {
        for (line, hint) in lines {
            ui.label(
                RichText::new(line)
                    .monospace()
                    .size(tune::SMALL_SIZE)
                    .color(ink),
            )
            .on_hover_text(*hint);
        }
    });
}

/// An inscription: a short name in Cinzel capitals, in gold.
pub fn inscription(ui: &mut Ui, text: &str) {
    let gold = color(palette(ui.visuals()).accent);
    ui.label(
        RichText::new(text.to_uppercase())
            .font(FontId::new(
                tune::INSCRIPTION_SIZE,
                family(ui.ctx(), INSCRIPTION),
            ))
            .color(gold),
    );
}

/// A large heading in Cormorant, for an empty state or a dialog.
pub fn display(ui: &mut Ui, text: &str) {
    title(ui, text, tune::DISPLAY_SIZE);
}

/// The coin logo, `size` points across.
pub fn logo(ui: &mut Ui, size: f32) {
    let (side, rgba) = if size * ui.ctx().pixels_per_point() <= LOGO_SMALL.0 as f32 {
        LOGO_SMALL
    } else {
        LOGO
    };
    let id = egui::Id::unique(("logo", side));
    let kept = ui.data(|data| data.get_temp::<egui::TextureHandle>(id));
    let texture = kept.unwrap_or_else(|| {
        let image = egui::ColorImage::from_rgba_unmultiplied([side as usize; 2], rgba);
        let texture = ui
            .ctx()
            .load_texture("logo", image, egui::TextureOptions::LINEAR);
        ui.data_mut(|data| data.insert_temp(id, texture.clone()));
        texture
    });
    let coin = egui::Image::new((texture.id(), Vec2::splat(size)));
    ui.add(coin.alt_text(crate::copy::LAUNCHER_TITLE));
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
            Part::Dot { center, radius } => Shape::circle_filled(at(*center), radius * scale, ink),
        };
        painter.add(shape);
    }
}

/// A focus ring drawn inside `rect` when `response` has keyboard focus.
fn focus(painter: &egui::Painter, p: &Palette, rect: Rect, response: &Response) {
    if response.has_focus() {
        painter.rect_stroke(
            rect,
            CornerRadius::same(tune::RADIUS),
            Stroke::new(tune::FOCUS_STROKE, color(p.accent)),
            StrokeKind::Inside,
        );
    }
}

/// A quiet square button showing `icon`, named `label` for screen readers and tests, `hint` on
/// hover: no ground at rest, a veil under the pointer, a well while pressed.
pub fn tool(ui: &mut Ui, size: Vec2, icon_of: Icon, label: &str, hint: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    if ui.is_rect_visible(rect) {
        let p = palette(ui.visuals());
        let painter = ui.painter();
        let ink = if response.is_pointer_button_down_on() {
            painter.extend(well(p, rect));
            color(p.accent)
        } else if response.hovered() {
            painter.rect_filled(rect, CornerRadius::same(tune::RADIUS), color(p.veil));
            color(p.ink)
        } else {
            color(p.ink_muted)
        };
        focus(painter, p, rect, &response);
        let square = Rect::from_center_size(rect.center(), Vec2::splat(tune::ICON_SIZE));
        icon(painter, square, icon_of, ink);
    }
    response.on_hover_text(hint)
}

/// A panel's button in the dock: its icon alone (its name on hover); the open one on gold with a
/// gold marker at its inner edge.
pub fn dock(ui: &mut Ui, icon_of: Icon, label: &str, open: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(tune::DOCK_BUTTON), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), open, label)
    });
    if ui.is_rect_visible(rect) {
        let p = palette(ui.visuals());
        let painter = ui.painter();
        let corners = CornerRadius::same(tune::RADIUS);
        let ink = if open {
            painter.rect_filled(rect, corners, color(p.accent_soft));
            painter.rect_filled(
                Rect::from_min_size(rect.min, Vec2::new(tune::NAV_MARKER, rect.height())),
                CornerRadius::ZERO,
                color(p.accent),
            );
            painter.add(highlight(p, rect));
            color(p.accent)
        } else if response.hovered() {
            painter.rect_filled(rect, corners, color(p.veil));
            color(p.ink)
        } else {
            color(p.ink_muted)
        };
        focus(painter, p, rect, &response);
        let square = Rect::from_center_size(rect.center(), Vec2::splat(tune::ICON_SIZE));
        icon(painter, square, icon_of, ink);
    }
    response.on_hover_text(label)
}

/// A row naming a panel, its icon first; the open one sits on gold with a gold marker.
pub fn nav(ui: &mut Ui, width: f32, icon_of: Icon, label: &str, open: bool) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, tune::NAV_HEIGHT), Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), open, label)
    });
    if ui.is_rect_visible(rect) {
        let p = palette(ui.visuals());
        let painter = ui.painter();
        let corners = CornerRadius::same(tune::RADIUS);
        let ink = if open {
            painter.rect_filled(rect, corners, color(p.accent_soft));
            painter.rect_filled(
                Rect::from_min_size(rect.min, Vec2::new(tune::NAV_MARKER, rect.height())),
                CornerRadius::ZERO,
                color(p.accent),
            );
            painter.add(highlight(p, rect));
            color(p.accent)
        } else if response.hovered() {
            painter.rect_filled(rect, corners, color(p.veil));
            color(p.ink)
        } else {
            color(p.ink_muted)
        };
        focus(painter, p, rect, &response);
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
            if open { color(p.ink) } else { ink },
        );
    }
    response
}

/// The toolbar's handle at the picture's edge: a small plinth with `icon`, flat against the
/// edge on its right, named `label` and explained by `hint`.
pub fn handle(ui: &mut Ui, size: Vec2, icon_of: Icon, label: &str, hint: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    if ui.is_rect_visible(rect) {
        let p = palette(ui.visuals());
        let painter = ui.painter();
        let corners = CornerRadius {
            nw: tune::CARD_RADIUS,
            sw: tune::CARD_RADIUS,
            ne: 0,
            se: 0,
        };
        painter.add(shadow(p, tune::SHADOW_REST, p.shadow_alpha[0]).as_shape(rect, corners));
        let ground = if response.hovered() {
            p.button_hover
        } else {
            p.surface_raised
        };
        painter.rect(
            rect,
            corners,
            color(ground),
            Stroke::new(tune::STROKE, color(p.line)),
            StrokeKind::Inside,
        );
        painter.add(highlight(p, rect));
        focus(painter, p, rect, &response);
        let ink = if response.hovered() {
            p.accent
        } else {
            p.ink_muted
        };
        let square = Rect::from_center_size(rect.center(), Vec2::splat(tune::ICON_SMALL));
        icon(painter, square, icon_of, color(ink));
    }
    response.on_hover_text(hint)
}

/// A dialog over the window, titled in Cormorant, holding `add`; true in the second place when
/// it was dismissed (Escape, or a click beside it).
pub fn dialog<R>(
    ctx: &egui::Context,
    id: &str,
    title_text: &str,
    add: impl FnOnce(&mut Ui) -> R,
) -> (R, bool) {
    let shown = egui::Modal::new(egui::Id::unique(id))
        .frame(Frame::popup(&ctx.global_style()).inner_margin(Margin::same(tune::DIALOG_PAD)))
        .show(ctx, |ui| {
            ui.set_width(tune::DIALOG_WIDTH);
            display(ui, title_text);
            ui.add_space(tune::GAP);
            add(ui)
        });
    let dismissed = shown.should_close();
    (shown.inner, dismissed)
}

/// A row laid from the right, only as high as what is in it: a right-to-left layout on its own
/// takes all the height there is, so a dialog that once was taller would stay so.
pub fn end_row(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), add);
    });
}

/// What shows while Android starts: a turning loader and the words, centred in the space. It is
/// drawn where the picture will be, on black whatever the theme, so it keeps Obsidian's colours.
pub fn starting(ui: &mut Ui, text: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() - tune::STARTING_HEIGHT).max(0.0) / 2.0);
        logo(ui, tune::STARTING_LOGO_SIZE);
        ui.add_space(tune::GAP);
        ui.label(
            RichText::new(text)
                .font(FontId::new(tune::DISPLAY_SIZE, family(ui.ctx(), DISPLAY)))
                .color(color(OBSIDIAN.ink)),
        );
        ui.add_space(tune::GAP);
        ui.add(
            egui::Spinner::new()
                .size(tune::SPINNER_SIZE)
                .color(color(OBSIDIAN.accent)),
        );
    });
}

/// Over a paused machine's last picture at `rect`: dims it and says how to go on. All of it is
/// one button.
pub fn paused(ui: &mut Ui, rect: Rect) -> Response {
    let response = ui.interact(
        rect,
        ui.scope_id().with(crate::copy::gui::PAUSED),
        Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            ui.is_enabled(),
            crate::copy::gui::CONTINUE,
        )
    });
    let painter = ui.painter();
    painter.rect_filled(rect, 0.0, Color32::from_black_alpha(tune::PAUSED_DIM));
    let title = FontId::new(tune::DISPLAY_SIZE, family(ui.ctx(), DISPLAY));
    painter.text(
        rect.center(),
        egui::Align2::CENTER_BOTTOM,
        crate::copy::gui::PAUSED,
        title,
        color(OBSIDIAN.ink),
    );
    painter.text(
        rect.center() + egui::vec2(0.0, tune::GAP),
        egui::Align2::CENTER_TOP,
        crate::copy::gui::CLICK_TO_CONTINUE,
        egui::TextStyle::Body.resolve(ui.style()),
        color(OBSIDIAN.ink),
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A quiet button back to where the page came from: the left arrow, then `label`.
pub fn back(ui: &mut Ui, label: &str) -> Response {
    let p = palette(ui.visuals());
    let font = FontId::new(tune::BUTTON_SIZE, family(ui.ctx(), LABEL));
    let words = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, color(p.ink));
    let pad = (tune::NAV_HEIGHT - tune::ICON_SIZE) / 2.0;
    let size = Vec2::new(
        pad + tune::ICON_SIZE + pad + words.size().x + pad,
        tune::NAV_HEIGHT,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let ink = if response.hovered() {
            painter.rect_filled(rect, CornerRadius::same(tune::RADIUS), color(p.veil));
            color(p.ink)
        } else {
            color(p.ink_muted)
        };
        focus(painter, p, rect, &response);
        let square = Rect::from_min_size(rect.min + Vec2::splat(pad), Vec2::splat(tune::ICON_SIZE));
        icon(painter, square, icons::ARROW_LEFT, ink);
        painter.galley(
            Pos2::new(square.right() + pad, rect.center().y - words.size().y / 2.0),
            words,
            ink,
        );
    }
    response
}

/// A setting's name on the left and its control on the right.
pub fn row(ui: &mut Ui, name: &str, add: impl FnOnce(&mut Ui)) {
    let ink = color(palette(ui.visuals()).ink_muted);
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(tune::LABEL_WIDTH, tune::ROW_HEIGHT),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| ui.label(RichText::new(name).color(ink)),
        );
        add(ui);
    });
}

/// A setting's name on a line of its own, above a wide control.
pub fn label(ui: &mut Ui, name: &str) {
    let ink = color(palette(ui.visuals()).ink_muted);
    ui.label(RichText::new(name).color(ink));
}

/// A line of quieter text under a setting.
pub fn hint(ui: &mut Ui, text: &str) {
    let ink = color(palette(ui.visuals()).ink_subtle);
    ui.label(RichText::new(text).small().color(ink));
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

/// The main action of a card or dialog: champagne on Obsidian, obsidian on Ivory.
pub fn primary(ui: &mut Ui, label: &str) -> bool {
    let p = palette(ui.visuals());
    filled(ui, label, p.action, p.action_hover, p.action, p.on_action)
}

/// The one thing to do on a page: `primary`, at least `size`.
pub fn big(ui: &mut Ui, label: &str, size: egui::Vec2) -> bool {
    ui.scope(|ui| {
        ui.spacing_mut().interact_size = size;
        ui.spacing_mut().button_padding.y =
            (size.y - ui.text_style_height(&egui::TextStyle::Button)) / 2.0;
        primary(ui, label)
    })
    .inner
}

/// The step that confirms a removal: cinnabar fill.
pub fn danger(ui: &mut Ui, label: &str) -> bool {
    let p = palette(ui.visuals());
    filled(ui, label, p.danger, p.danger, p.danger, p.on_danger)
}

/// A removal offered beside other actions: cinnabar label and edge, no fill.
pub fn danger_quiet(ui: &mut Ui, label: &str) -> bool {
    let p = palette(ui.visuals());
    filled(
        ui,
        label,
        p.surface_raised,
        p.danger_soft,
        p.danger_edge,
        p.danger,
    )
}

/// Renders `harness` in both themes to `<PROTEUS_UI_REVIEW>/<name>-dark.png` and `-light.png`, for
/// a person to look at. Does nothing when the variable is unset; the tests that call it are
/// ignored by default because rendering needs a GPU.
#[cfg(test)]
pub fn review<S>(harness: &mut egui_kittest::Harness<'_, S>, name: &str) {
    let Some(dir) = std::env::var_os("PROTEUS_UI_REVIEW") else {
        return;
    };
    apply(&harness.ctx);
    for (theme, suffix) in [(egui::Theme::Dark, "dark"), (egui::Theme::Light, "light")] {
        harness.ctx.set_theme(theme);
        // A frame to take the theme's fonts and sizes in, more for panels to fit them; stepped,
        // not run to rest, as a loader never rests.
        harness.run_steps(tune::REVIEW_FRAMES);
        let image = harness.render().expect("rendering needs a GPU");
        image
            .save(std::path::Path::new(&dir).join(format!("{name}-{suffix}.png")))
            .expect("the review folder is writable");
    }
}
