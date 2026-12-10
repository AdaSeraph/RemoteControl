use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

static DARK_MODE: AtomicBool = AtomicBool::new(false);
static FONTS_INSTALLED: AtomicBool = AtomicBool::new(false);

pub fn is_dark() -> bool {
    DARK_MODE.load(Ordering::Relaxed)
}

// Dynamic Light/Dark palette accessors
pub fn bg_main() -> Color32 {
    if is_dark() {
        Color32::from_rgb(20, 22, 27)
    } else {
        Color32::WHITE
    }
}

pub fn bg_sidebar() -> Color32 {
    if is_dark() {
        Color32::from_rgb(15, 17, 21)
    } else {
        Color32::from_rgb(243, 245, 248)
    }
}

pub fn bg_sidebar_active() -> Color32 {
    if is_dark() {
        Color32::from_rgb(33, 38, 48)
    } else {
        Color32::from_rgb(230, 235, 242)
    }
}

pub fn bg_card() -> Color32 {
    if is_dark() {
        Color32::from_rgb(27, 30, 38)
    } else {
        Color32::WHITE
    }
}

pub fn bg_input() -> Color32 {
    if is_dark() {
        Color32::from_rgb(22, 25, 32)
    } else {
        Color32::WHITE
    }
}

pub fn border_light() -> Color32 {
    if is_dark() {
        Color32::from_rgb(44, 49, 60)
    } else {
        Color32::from_rgb(232, 236, 242)
    }
}

pub fn border_input() -> Color32 {
    if is_dark() {
        Color32::from_rgb(58, 65, 80)
    } else {
        Color32::from_rgb(212, 218, 226)
    }
}

pub fn accent_blue_light() -> Color32 {
    if is_dark() {
        Color32::from_rgb(30, 46, 74)
    } else {
        Color32::from_rgb(235, 243, 255)
    }
}

pub fn text_primary() -> Color32 {
    if is_dark() {
        Color32::from_rgb(238, 241, 246)
    } else {
        Color32::from_rgb(29, 33, 41)
    }
}

pub fn text_secondary() -> Color32 {
    if is_dark() {
        Color32::from_rgb(156, 163, 175)
    } else {
        Color32::from_rgb(107, 114, 128)
    }
}

pub fn text_muted() -> Color32 {
    if is_dark() {
        Color32::from_rgb(112, 120, 134)
    } else {
        Color32::from_rgb(134, 144, 156)
    }
}

pub const ACCENT_BLUE: Color32 = Color32::from_rgb(43, 115, 255);
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
pub const ACCENT_RED: Color32 = Color32::from_rgb(229, 72, 77);

pub fn apply_uu_theme(ctx: &egui::Context, dark: bool) {
    DARK_MODE.store(dark, Ordering::Relaxed);
    if !FONTS_INSTALLED.swap(true, Ordering::SeqCst) {
        install_chinese_fonts(ctx);
    }

    let mut style = (*ctx.style()).clone();
    style.interaction.selectable_labels = false;
    style.spacing.item_spacing = Vec2::new(10.0, 10.0);
    style.spacing.button_padding = Vec2::new(14.0, 7.0);
    style.spacing.window_margin = Margin::same(16);

    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.interact_cursor = Some(egui::CursorIcon::PointingHand);
    v.window_fill = bg_main();
    v.panel_fill = bg_main();
    v.faint_bg_color = bg_sidebar();
    v.extreme_bg_color = bg_input();
    v.override_text_color = Some(text_primary());
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);

    v.widgets.noninteractive.bg_fill = bg_card();
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, border_light());
    v.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    v.widgets.inactive.bg_fill = bg_input();
    v.widgets.inactive.weak_bg_fill = if dark {
        Color32::from_rgb(34, 38, 48)
    } else {
        Color32::from_rgb(245, 247, 250)
    };
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, border_input());
    v.widgets.inactive.corner_radius = CornerRadius::same(6);

    v.widgets.hovered.bg_fill = if dark {
        Color32::from_rgb(40, 46, 58)
    } else {
        Color32::from_rgb(243, 246, 252)
    };
    v.widgets.hovered.weak_bg_fill = if dark {
        Color32::from_rgb(44, 51, 65)
    } else {
        Color32::from_rgb(236, 241, 249)
    };
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    v.widgets.hovered.corner_radius = CornerRadius::same(6);

    v.widgets.active.bg_fill = ACCENT_BLUE;
    v.widgets.active.weak_bg_fill = ACCENT_BLUE;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    v.widgets.active.corner_radius = CornerRadius::same(6);

    v.selection.bg_fill = accent_blue_light();
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_BLUE);

    style.visuals = v;
    ctx.set_style(style);
}

pub fn uu_card() -> egui::Frame {
    egui::Frame::NONE
        .fill(bg_card())
        .stroke(Stroke::new(1.0_f32, border_light()))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(18))
}

pub fn uu_setting_row() -> egui::Frame {
    egui::Frame::NONE
        .fill(bg_card())
        .stroke(Stroke::new(1.0_f32, border_light()))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(18, 14))
}

pub fn primary_button(text: impl Into<String>, min_size: Vec2) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text.into())
            .color(Color32::WHITE)
            .strong()
            .size(14.0),
    )
    .fill(ACCENT_BLUE)
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(6))
    .min_size(min_size)
}

pub fn disabled_button(text: impl Into<String>, min_size: Vec2) -> egui::Button<'static> {
    let fill = if is_dark() {
        Color32::from_rgb(64, 70, 82)
    } else {
        Color32::from_rgb(185, 191, 200)
    };
    egui::Button::new(
        RichText::new(text.into())
            .color(Color32::WHITE)
            .strong()
            .size(14.0),
    )
    .fill(fill)
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(6))
    .min_size(min_size)
}

pub fn danger_button(text: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text.into())
            .color(Color32::WHITE)
            .strong()
            .size(12.0),
    )
    .fill(ACCENT_RED)
    .stroke(Stroke::NONE)
    .corner_radius(CornerRadius::same(6))
}

/// UU-Remote style pill with green dot (`● 在线`) or grey pill (`离线`).
pub fn status_pill(ui: &mut egui::Ui, online: bool) {
    let (bg, txt_col, label) = if online {
        if is_dark() {
            (Color32::from_rgb(31, 56, 44), ACCENT_GREEN, "在线")
        } else {
            (text_primary(), Color32::WHITE, "在线")
        }
    } else if is_dark() {
        (Color32::from_rgb(44, 49, 60), text_secondary(), "离线")
    } else {
        (Color32::from_rgb(229, 231, 235), text_secondary(), "离线")
    };
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if online {
                    let (r, _) = ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
                    ui.painter().circle_filled(r.center(), 3.5, ACCENT_GREEN);
                }
                ui.label(RichText::new(label).size(12.0).strong().color(txt_col));
            });
        });
}

/// UU-Remote style blue rounded toggle switch with `开`/`关` label.
pub fn uu_toggle_with_label(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let mut resp_out = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(
            RichText::new(if *on { "开" } else { "关" })
                .size(13.0)
                .color(text_primary()),
        );
        resp_out = Some(uu_toggle(ui, on));
    });
    resp_out.unwrap()
}

pub fn uu_toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let desired_size = Vec2::new(40.0, 22.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, egui::Sense::click());
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
    let radius = 0.5 * rect.height();
    let bg = if *on {
        ACCENT_BLUE
    } else if is_dark() {
        Color32::from_rgb(64, 71, 86)
    } else {
        Color32::from_rgb(209, 213, 219)
    };
    ui.painter().rect_filled(rect, radius, bg);
    let circle_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
    let center = egui::pos2(circle_x, rect.center().y);
    ui.painter()
        .circle_filled(center, 0.76 * radius, Color32::WHITE);
    response
}

/// UU-Remote style light-blue keyboard shortcut keycap pill (`Ctrl`, `Alt`, `F`).
pub fn keycap_pill(ui: &mut egui::Ui, key: &str) {
    egui::Frame::NONE
        .fill(accent_blue_light())
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(key).size(12.0).color(ACCENT_BLUE).strong());
        });
}

/// Vector-painted crisp chevron (^ / v) — never produces missing-glyph tofu boxes.
pub fn paint_chevron(painter: &egui::Painter, center: egui::Pos2, up: bool, color: Color32) {
    let s = Stroke::new(1.5_f32, color);
    let dy = if up { -2.5 } else { 2.5 };
    let left = egui::pos2(center.x - 4.5, center.y - dy);
    let mid = egui::pos2(center.x, center.y + dy);
    let right = egui::pos2(center.x + 4.5, center.y - dy);
    painter.line_segment([left, mid], s);
    painter.line_segment([mid, right], s);
}

/// Vector-painted dual-monitor icon next to `我的设备`.
pub fn paint_devices_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let s = Stroke::new(1.3_f32, color);
    let r1 = egui::Rect::from_center_size(egui::pos2(center.x - 1.5, center.y - 1.5), Vec2::new(10.0, 7.5));
    painter.rect_stroke(r1, CornerRadius::same(1), s, egui::StrokeKind::Middle);
    painter.line_segment(
        [egui::pos2(center.x - 4.5, center.y + 4.5), egui::pos2(center.x + 1.5, center.y + 4.5)],
        s,
    );
    let r2 = egui::Rect::from_center_size(egui::pos2(center.x + 3.5, center.y + 1.5), Vec2::new(6.0, 5.5));
    painter.rect_filled(r2, CornerRadius::same(1), bg_sidebar());
    painter.rect_stroke(r2, CornerRadius::same(1), s, egui::StrokeKind::Middle);
}

/// Vector-painted 4-square icon next to `远程协助`.
pub fn paint_assist_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let s = Stroke::new(1.3_f32, color);
    for (dx, dy) in [(-3.2, -3.2), (3.2, -3.2), (-3.2, 3.2), (3.2, 3.2)] {
        let r = egui::Rect::from_center_size(egui::pos2(center.x + dx, center.y + dy), Vec2::splat(4.6));
        painter.rect_stroke(r, CornerRadius::same(1), s, egui::StrokeKind::Middle);
    }
}

/// Vector-painted gear icon next to `设置`.
pub fn paint_gear_icon(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    let s = Stroke::new(1.4_f32, color);
    painter.circle_stroke(center, 4.8, s);
    painter.circle_stroke(center, 1.8, s);
    for i in 0..6 {
        let a = (i as f32) * std::f32::consts::PI / 3.0;
        let p1 = egui::pos2(center.x + a.cos() * 4.8, center.y + a.sin() * 4.8);
        let p2 = egui::pos2(center.x + a.cos() * 6.8, center.y + a.sin() * 6.8);
        painter.line_segment([p1, p2], s);
    }
}

/// Vector-painted sun/moon theme toggle icon for titlebar.
pub fn paint_theme_icon(painter: &egui::Painter, center: egui::Pos2, dark: bool, color: Color32) {
    let s = Stroke::new(1.35_f32, color);
    if dark {
        // Sun icon (click to switch to Light)
        painter.circle_stroke(center, 3.2, s);
        for i in 0..8 {
            let a = (i as f32) * std::f32::consts::FRAC_PI_4;
            let p1 = egui::pos2(center.x + a.cos() * 5.0, center.y + a.sin() * 5.0);
            let p2 = egui::pos2(center.x + a.cos() * 6.6, center.y + a.sin() * 6.6);
            painter.line_segment([p1, p2], s);
        }
    } else {
        // Crescent moon icon (click to switch to Dark)
        painter.circle_filled(center, 5.2, color);
        painter.circle_filled(egui::pos2(center.x + 2.4, center.y - 1.8), 4.5, bg_sidebar());
    }
}

/// Original minimalist Remoto brand emblem: rounded electric-indigo badge with clean white link-bolt mark.
pub fn paint_brand_logo(painter: &egui::Painter, center: egui::Pos2) {
    let badge = egui::Rect::from_center_size(center, Vec2::splat(20.0));
    painter.rect_filled(badge, CornerRadius::same(6), Color32::from_rgb(37, 99, 235));
    let s = Stroke::new(1.8_f32, Color32::WHITE);
    painter.circle_stroke(egui::pos2(center.x - 1.0, center.y), 5.2, s);
    painter.circle_filled(
        egui::pos2(center.x + 4.8, center.y - 4.2),
        2.3,
        Color32::from_rgb(56, 224, 196),
    );
    painter.circle_filled(egui::pos2(center.x - 1.0, center.y), 1.8, Color32::WHITE);
}

/// Crisp Windows 11 4-pane tile icon variant for Windows device rows.
pub fn paint_device_badge(painter: &egui::Painter, center: egui::Pos2, online: bool) {
    let c1 = if online {
        Color32::from_rgb(0, 120, 212)
    } else {
        Color32::from_rgb(130, 138, 150)
    };
    let c2 = if online {
        Color32::from_rgb(28, 151, 234)
    } else {
        Color32::from_rgb(150, 158, 170)
    };
    let tile = Vec2::splat(6.8);
    let gap = 1.6;
    let half = tile.x * 0.5 + gap * 0.5;
    for (dx, dy, col) in [
        (-half, -half, c2),
        (half, -half, c1),
        (-half, half, c1),
        (half, half, c2),
    ] {
        let r = egui::Rect::from_center_size(egui::pos2(center.x + dx, center.y + dy), tile);
        painter.rect_filled(r, CornerRadius::same(1), col);
    }
}

/// Sidebar item with UU-style left blue vertical indicator bar when selected.
pub fn sidebar_item(
    ui: &mut egui::Ui,
    selected: bool,
    online_dot: Option<bool>,
    is_settings: bool,
    label: &str,
) -> egui::Response {
    let desired = Vec2::new(ui.available_width(), 36.0);
    let (rect, response) = ui.allocate_exact_size(desired, egui::Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    if selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), bg_sidebar_active());
        let bar = egui::Rect::from_min_size(
            egui::pos2(rect.left() - 6.0, rect.center().y - 9.0),
            Vec2::new(3.0, 18.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), ACCENT_BLUE);
    } else if hovered {
        let hover_bg = if is_dark() {
            Color32::from_rgba_unmultiplied(45, 52, 66, 180)
        } else {
            Color32::from_rgba_unmultiplied(220, 226, 236, 150)
        };
        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), hover_bg);
    }

    let mut x = rect.left() + 10.0;
    if let Some(is_on) = online_dot {
        let dot_col = if is_on {
            ACCENT_GREEN
        } else {
            Color32::from_rgb(150, 158, 170)
        };
        ui.painter()
            .circle_filled(egui::pos2(x + 3.0, rect.center().y), 3.0, dot_col);
        x += 12.0;
        paint_device_badge(ui.painter(), egui::pos2(x + 8.0, rect.center().y), is_on);
        x += 24.0;
    } else if is_settings {
        paint_gear_icon(ui.painter(), egui::pos2(x + 7.0, rect.center().y), text_primary());
        x += 22.0;
    } else {
        x += 6.0;
    }

    let txt_col = if selected {
        text_primary()
    } else if online_dot == Some(false) {
        text_muted()
    } else {
        text_primary()
    };
    ui.painter().text(
        egui::pos2(x, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(14.0),
        txt_col,
    );

    response
}

fn install_chinese_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
    ];
    for path in candidates {
        if let Ok(data) = std::fs::read(path) {
            fonts.font_data.insert(
                "cjk_font".to_owned(),
                Arc::new(egui::FontData::from_owned(data)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk_font".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, "cjk_font".to_owned());
            ctx.set_fonts(fonts);
            return;
        }
    }
}
