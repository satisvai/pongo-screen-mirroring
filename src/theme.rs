use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Pos2, Rect,
    Response, Sense, Stroke, TextStyle, Vec2,
};
use std::sync::Arc;

const JAKARTA_REGULAR: &[u8] = include_bytes!("../assets/fonts/PlusJakartaSans-Regular.ttf");
const JAKARTA_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/PlusJakartaSans-SemiBold.ttf");
const IBM_PLEX_MONO: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf");
const PONGO_LOGO_PNG: &[u8] = include_bytes!("../assets/pongo-logo.png");

pub fn load_app_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(PONGO_LOGO_PNG).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

pub fn load_logo_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory(PONGO_LOGO_PNG).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    let color_image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &img);
    Some(ctx.load_texture("pongo_logo", color_image, egui::TextureOptions::LINEAR))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub canvas: Color32,
    pub surface: Color32,
    pub elevated: Color32,
    pub hover: Color32,
    pub border: Color32,
    pub divider: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub accent_bg: Color32,
    pub accent_fg: Color32,
    pub selected_bg: Color32,
    pub selected_border: Color32,
    pub status_live: Color32,
    pub status_warn: Color32,
    pub status_error: Color32,
    pub video_bg: Color32,
}

impl Palette {
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self {
                canvas: Color32::from_rgb(0xFA, 0xF3, 0xDC),
                surface: Color32::from_rgb(0xF5, 0xE5, 0xAF),
                elevated: Color32::from_rgb(0xFF, 0xFD, 0xF5),
                hover: Color32::from_rgb(0xED, 0xD9, 0xA4),
                border: Color32::from_rgb(0x6F, 0x61, 0x61),
                divider: Color32::from_rgb(0xA8, 0x88, 0x77),
                text_primary: Color32::from_rgb(0x49, 0x38, 0x3E),
                text_secondary: Color32::from_rgb(0x6F, 0x61, 0x61),
                accent_bg: Color32::from_rgb(0x49, 0x38, 0x3E),
                accent_fg: Color32::from_rgb(0xF5, 0xE5, 0xAF),
                selected_bg: Color32::from_rgb(0xED, 0xD9, 0xA4),
                selected_border: Color32::from_rgb(0x49, 0x38, 0x3E),
                status_live: Color32::from_rgb(0x16, 0x65, 0x34),
                status_warn: Color32::from_rgb(0x92, 0x40, 0x0E),
                status_error: Color32::from_rgb(0x99, 0x1B, 0x1B),
                video_bg: Color32::from_rgb(0x1F, 0x18, 0x1B),
            },
            ThemeMode::Dark => Self {
                canvas: Color32::from_rgb(0x16, 0x12, 0x14),
                surface: Color32::from_rgb(0x20, 0x1A, 0x1D),
                elevated: Color32::from_rgb(0x2B, 0x23, 0x27),
                hover: Color32::from_rgb(0x36, 0x2C, 0x31),
                border: Color32::from_rgb(0x8E, 0x7A, 0x74),
                divider: Color32::from_rgb(0x3A, 0x2F, 0x34),
                text_primary: Color32::from_rgb(0xF5, 0xEC, 0xE0),
                text_secondary: Color32::from_rgb(0xC2, 0xB3, 0xAD),
                accent_bg: Color32::from_rgb(0xD3, 0xAA, 0x83),
                accent_fg: Color32::from_rgb(0x16, 0x12, 0x14),
                selected_bg: Color32::from_rgb(0x2F, 0x25, 0x22),
                selected_border: Color32::from_rgb(0xD3, 0xAA, 0x83),
                status_live: Color32::from_rgb(0x86, 0xEF, 0xAC),
                status_warn: Color32::from_rgb(0xF5, 0xE5, 0xAF),
                status_error: Color32::from_rgb(0xFC, 0xA5, 0xA5),
                video_bg: Color32::from_rgb(0x0E, 0x0B, 0x0C),
            },
        }
    }
}

pub fn semibold_family() -> FontFamily {
    FontFamily::Name(Arc::from("semibold"))
}

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "jakarta_regular".to_owned(),
        Arc::new(FontData::from_static(JAKARTA_REGULAR)),
    );
    fonts.font_data.insert(
        "jakarta_semibold".to_owned(),
        Arc::new(FontData::from_static(JAKARTA_SEMIBOLD)),
    );
    fonts.font_data.insert(
        "ibm_plex_mono".to_owned(),
        Arc::new(FontData::from_static(IBM_PLEX_MONO)),
    );

    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "jakarta_regular".to_owned());

    fonts.families.insert(
        semibold_family(),
        vec!["jakarta_semibold".to_owned(), "jakarta_regular".to_owned()],
    );

    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, "ibm_plex_mono".to_owned());

    ctx.set_fonts(fonts);
}

pub fn apply_theme(ctx: &egui::Context, mode: ThemeMode) -> Palette {
    let p = Palette::for_mode(mode);
    let mut style = (*ctx.style()).clone();

    style.text_styles = [
        (TextStyle::Heading, FontId::new(18.0, semibold_family())),
        (TextStyle::Body, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace)),
        (TextStyle::Button, FontId::new(12.5, semibold_family())),
        (TextStyle::Small, FontId::new(11.0, FontFamily::Proportional)),
    ]
    .into();

    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.spacing.window_margin = egui::Margin::same(12);
    style.spacing.interact_size.y = 26.0;

    let mut visuals = match mode {
        ThemeMode::Light => egui::Visuals::light(),
        ThemeMode::Dark => egui::Visuals::dark(),
    };

    visuals.panel_fill = p.surface;
    visuals.window_fill = p.surface;
    visuals.extreme_bg_color = p.elevated;
    visuals.faint_bg_color = p.canvas;
    visuals.override_text_color = Some(p.text_primary);
    visuals.window_stroke = Stroke::new(1.0, p.border);
    visuals.window_corner_radius = CornerRadius::same(6);
    visuals.selection.bg_fill = p.accent_bg;
    visuals.selection.stroke = Stroke::new(1.5, p.accent_fg);

    visuals.widgets.noninteractive.bg_fill = p.surface;
    visuals.widgets.noninteractive.weak_bg_fill = p.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.divider);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text_primary);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(4);

    visuals.widgets.inactive.bg_fill = p.elevated;
    visuals.widgets.inactive.weak_bg_fill = p.elevated;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, p.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.2, p.text_primary);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(4);

    visuals.widgets.hovered.bg_fill = p.hover;
    visuals.widgets.hovered.weak_bg_fill = p.hover;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.5, p.accent_bg);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5, p.text_primary);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(4);

    visuals.widgets.active.bg_fill = p.accent_bg;
    visuals.widgets.active.weak_bg_fill = p.accent_bg;
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, p.accent_bg);
    visuals.widgets.active.fg_stroke = Stroke::new(1.5, p.accent_fg);
    visuals.widgets.active.corner_radius = CornerRadius::same(4);

    visuals.widgets.open.bg_fill = p.elevated;
    visuals.widgets.open.weak_bg_fill = p.elevated;
    visuals.widgets.open.bg_stroke = Stroke::new(1.5, p.accent_bg);
    visuals.widgets.open.fg_stroke = Stroke::new(1.2, p.text_primary);
    visuals.widgets.open.corner_radius = CornerRadius::same(4);

    style.visuals = visuals;
    ctx.set_style(style);
    p
}

pub fn paint_status_dot(ui: &mut egui::Ui, color: Color32, filled: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    let center = rect.center();
    if filled {
        ui.painter().circle_filled(center, 3.8, color);
    } else {
        ui.painter().circle_stroke(center, 3.8, Stroke::new(1.4, color));
    }
}

pub fn icon_button_expand(ui: &mut egui::Ui, p: &Palette, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
    paint_icon_chrome(ui, rect, &resp, p);
    let color = if resp.hovered() {
        p.text_primary
    } else {
        p.text_secondary
    };
    let s = Stroke::new(1.5, color);
    let inner = rect.shrink(5.5);
    let arm = 4.0;
    let painter = ui.painter();
    painter.line_segment([inner.min, Pos2::new(inner.min.x + arm, inner.min.y)], s);
    painter.line_segment([inner.min, Pos2::new(inner.min.x, inner.min.y + arm)], s);
    painter.line_segment([inner.max, Pos2::new(inner.max.x - arm, inner.max.y)], s);
    painter.line_segment([inner.max, Pos2::new(inner.max.x, inner.max.y - arm)], s);
    resp.on_hover_text(tooltip)
}

pub fn icon_button_close(ui: &mut egui::Ui, p: &Palette, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
    paint_icon_chrome(ui, rect, &resp, p);
    let color = if resp.hovered() {
        p.status_error
    } else {
        p.text_secondary
    };
    let s = Stroke::new(1.5, color);
    let inner = rect.shrink(6.0);
    let painter = ui.painter();
    painter.line_segment([inner.left_top(), inner.right_bottom()], s);
    painter.line_segment([inner.right_top(), inner.left_bottom()], s);
    resp.on_hover_text(tooltip)
}

pub fn icon_button_rail(ui: &mut egui::Ui, p: &Palette, expanded: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
    paint_icon_chrome(ui, rect, &resp, p);
    let color = if expanded {
        p.text_primary
    } else {
        p.text_secondary
    };
    let s = Stroke::new(1.4, color);
    let inner = rect.shrink(5.5);
    let painter = ui.painter();
    painter.rect_stroke(inner, 2.0, s, egui::StrokeKind::Inside);
    let split_x = inner.min.x + inner.width() * 0.36;
    painter.line_segment(
        [Pos2::new(split_x, inner.min.y), Pos2::new(split_x, inner.max.y)],
        s,
    );
    if expanded {
        let fill_rect = Rect::from_min_max(inner.min, Pos2::new(split_x, inner.max.y));
        painter.rect_filled(fill_rect.shrink(1.0), 1.0, p.divider);
    }
    resp.on_hover_text("Toggle control rail (Ctrl+B)")
}

fn paint_icon_chrome(ui: &egui::Ui, rect: Rect, resp: &Response, p: &Palette) {
    if resp.hovered() || resp.has_focus() {
        ui.painter().rect(
            rect,
            4.0,
            p.hover,
            Stroke::new(1.0, p.border),
            egui::StrokeKind::Inside,
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
}
