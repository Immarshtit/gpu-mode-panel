//! Centralized visual tokens for the GPU mode panel.
//!
//! Light theme is the default (tool-hub style: cool light canvas, white
//! cards with thin borders, blue primary, red danger, soft status pills). All
//! colors, spacing, radii, and font sizes live here so UI code stays free of
//! scattered `Color32::from_rgb(...)` literals.

use eframe::egui::{self, Color32, CornerRadius, Margin, Stroke, Visuals};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
}

impl ThemeMode {
    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::Light => "라이트",
            ThemeMode::Dark => "다크",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            ThemeMode::Light => ThemeMode::Dark,
            ThemeMode::Dark => ThemeMode::Light,
        }
    }
}

/// Spacing, corner radii, button sizes, and font sizes shared across themes.
pub struct Metrics;

impl Metrics {
    pub const CARD_RADIUS: u8 = 6;
    pub const BTN_RADIUS: u8 = 4;
    pub const PILL_RADIUS: u8 = 12;

    pub const BTN_MIN_H: f32 = 30.0;
    pub const MODE_BTN_H: f32 = 34.0;
    pub const MODE_BTN_H_COMPACT: f32 = 32.0;

    pub const FONT_TITLE: f32 = 18.0;
    pub const FONT_TITLE_COMPACT: f32 = 16.0;
    pub const FONT_SECTION: f32 = 13.5;
    pub const FONT_BODY: f32 = 13.0;
    pub const FONT_SMALL: f32 = 11.5;
    pub const FONT_TINY: f32 = 10.5;
    pub const FONT_MONO: f32 = 11.5;

    pub const CARD_MARGIN: Margin = Margin::symmetric(10, 8);
    pub const CARD_MARGIN_COMPACT: Margin = Margin::symmetric(8, 6);
    pub const PILL_MARGIN: Margin = Margin::symmetric(8, 3);
    pub const BANNER_MARGIN: Margin = Margin::symmetric(10, 6);
    pub const BANNER_MARGIN_COMPACT: Margin = Margin::symmetric(8, 4);
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub bg_canvas: Color32,
    pub bg_bar: Color32,
    pub bg_card: Color32,
    pub bg_stripe: Color32,
    pub border: Color32,

    pub text: Color32,
    pub text_muted: Color32,

    pub primary_bg: Color32,
    pub primary_fg: Color32,
    pub danger_bg: Color32,
    pub danger_fg: Color32,

    pub btn_bg: Color32,
    pub btn_hover: Color32,
    pub btn_border: Color32,
    pub btn_fg: Color32,

    pub btn_disabled_bg: Color32,
    pub btn_disabled_border: Color32,
    pub btn_disabled_fg: Color32,

    pub success_bg: Color32,
    pub success_fg: Color32,
    pub warn_bg: Color32,
    pub warn_fg: Color32,
    pub info_bg: Color32,
    pub info_fg: Color32,
    pub error_bg: Color32,
    pub error_fg: Color32,
    pub neutral_bg: Color32,
    pub neutral_fg: Color32,

    pub link: Color32,
    pub timing_live: Color32,
    pub timing_ok: Color32,
    pub timing_fail: Color32,
}

pub const LIGHT: Palette = Palette {
    bg_canvas: Color32::from_rgb(242, 245, 249),
    bg_bar: Color32::from_rgb(255, 255, 255),
    bg_card: Color32::from_rgb(255, 255, 255),
    bg_stripe: Color32::from_rgb(248, 250, 252),
    border: Color32::from_rgb(214, 222, 232),

    text: Color32::from_rgb(30, 41, 59),
    text_muted: Color32::from_rgb(88, 102, 120),

    primary_bg: Color32::from_rgb(37, 99, 235),
    primary_fg: Color32::from_rgb(255, 255, 255),
    danger_bg: Color32::from_rgb(220, 38, 38),
    danger_fg: Color32::from_rgb(255, 255, 255),

    btn_bg: Color32::from_rgb(255, 255, 255),
    btn_hover: Color32::from_rgb(241, 245, 249),
    btn_border: Color32::from_rgb(196, 206, 220),
    btn_fg: Color32::from_rgb(30, 41, 59),

    btn_disabled_bg: Color32::from_rgb(229, 234, 241),
    btn_disabled_border: Color32::from_rgb(206, 214, 226),
    btn_disabled_fg: Color32::from_rgb(108, 122, 142),

    success_bg: Color32::from_rgb(220, 252, 231),
    success_fg: Color32::from_rgb(21, 128, 61),
    warn_bg: Color32::from_rgb(254, 243, 199),
    warn_fg: Color32::from_rgb(180, 83, 9),
    info_bg: Color32::from_rgb(219, 234, 254),
    info_fg: Color32::from_rgb(29, 78, 216),
    error_bg: Color32::from_rgb(254, 226, 226),
    error_fg: Color32::from_rgb(185, 28, 28),
    neutral_bg: Color32::from_rgb(226, 232, 240),
    neutral_fg: Color32::from_rgb(71, 85, 105),

    link: Color32::from_rgb(29, 78, 216),
    timing_live: Color32::from_rgb(37, 99, 235),
    timing_ok: Color32::from_rgb(21, 128, 61),
    timing_fail: Color32::from_rgb(185, 28, 28),
};

pub const DARK: Palette = Palette {
    bg_canvas: Color32::from_rgb(20, 24, 33),
    bg_bar: Color32::from_rgb(26, 31, 42),
    bg_card: Color32::from_rgb(31, 37, 50),
    bg_stripe: Color32::from_rgb(38, 45, 60),
    border: Color32::from_rgb(56, 66, 86),

    text: Color32::from_rgb(232, 238, 246),
    text_muted: Color32::from_rgb(154, 168, 188),

    primary_bg: Color32::from_rgb(37, 99, 235),
    primary_fg: Color32::from_rgb(255, 255, 255),
    danger_bg: Color32::from_rgb(220, 38, 38),
    danger_fg: Color32::from_rgb(255, 255, 255),

    btn_bg: Color32::from_rgb(40, 48, 64),
    btn_hover: Color32::from_rgb(52, 62, 82),
    btn_border: Color32::from_rgb(74, 86, 110),
    btn_fg: Color32::from_rgb(232, 238, 246),

    btn_disabled_bg: Color32::from_rgb(28, 33, 44),
    btn_disabled_border: Color32::from_rgb(48, 57, 74),
    btn_disabled_fg: Color32::from_rgb(126, 140, 162),

    success_bg: Color32::from_rgb(22, 62, 40),
    success_fg: Color32::from_rgb(110, 231, 150),
    warn_bg: Color32::from_rgb(72, 48, 18),
    warn_fg: Color32::from_rgb(250, 204, 100),
    info_bg: Color32::from_rgb(26, 52, 92),
    info_fg: Color32::from_rgb(147, 197, 253),
    error_bg: Color32::from_rgb(82, 26, 28),
    error_fg: Color32::from_rgb(252, 165, 165),
    neutral_bg: Color32::from_rgb(45, 54, 70),
    neutral_fg: Color32::from_rgb(180, 194, 212),

    link: Color32::from_rgb(120, 175, 248),
    timing_live: Color32::from_rgb(147, 197, 253),
    timing_ok: Color32::from_rgb(134, 239, 172),
    timing_fail: Color32::from_rgb(252, 165, 165),
};

pub fn palette(mode: ThemeMode) -> &'static Palette {
    match mode {
        ThemeMode::Light => &LIGHT,
        ThemeMode::Dark => &DARK,
    }
}

/// Apply theme visuals to the egui context so panels, cards, scrollbars, and
/// disabled buttons share a consistent palette.
pub fn apply_visuals(ctx: &egui::Context, mode: ThemeMode) {
    let p = palette(mode);
    let mut v = match mode {
        ThemeMode::Light => Visuals::light(),
        ThemeMode::Dark => Visuals::dark(),
    };
    v.panel_fill = p.bg_canvas;
    v.window_fill = p.bg_card;
    v.faint_bg_color = p.bg_stripe;
    v.extreme_bg_color = p.bg_canvas;
    v.override_text_color = Some(p.text);
    // Avoid double-dimming: `styled_button` already applies dedicated disabled colors
    // with readable contrast in both light and dark themes.
    v.disabled_alpha = 1.0;

    let r = CornerRadius::same(Metrics::BTN_RADIUS);
    v.widgets.noninteractive.bg_fill = p.bg_card;
    v.widgets.noninteractive.weak_bg_fill = p.bg_card;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    v.widgets.noninteractive.corner_radius = r;

    v.widgets.inactive.bg_fill = p.btn_bg;
    v.widgets.inactive.weak_bg_fill = p.btn_bg;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.btn_border);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.btn_fg);
    v.widgets.inactive.corner_radius = r;

    v.widgets.hovered.bg_fill = p.btn_hover;
    v.widgets.hovered.weak_bg_fill = p.btn_hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.primary_bg);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.btn_fg);
    v.widgets.hovered.corner_radius = r;

    v.widgets.active.bg_fill = p.info_bg;
    v.widgets.active.weak_bg_fill = p.info_bg;
    v.widgets.active.bg_stroke = Stroke::new(1.0, p.primary_bg);
    v.widgets.active.fg_stroke = Stroke::new(1.0, p.info_fg);
    v.widgets.active.corner_radius = r;

    ctx.set_visuals(v);
}

pub fn card_frame(p: &Palette, compact: bool) -> egui::Frame {
    egui::Frame::default()
        .fill(p.bg_card)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(Metrics::CARD_RADIUS))
        .inner_margin(if compact {
            Metrics::CARD_MARGIN_COMPACT
        } else {
            Metrics::CARD_MARGIN
        })
}

pub fn bar_frame(p: &Palette) -> egui::Frame {
    egui::Frame::default()
        .fill(p.bg_bar)
        .stroke(Stroke::new(1.0, p.border))
        .inner_margin(Margin::symmetric(10, 6))
}

pub fn pill_frame(bg: Color32) -> egui::Frame {
    egui::Frame::default()
        .fill(bg)
        .corner_radius(CornerRadius::same(Metrics::PILL_RADIUS))
        .inner_margin(Metrics::PILL_MARGIN)
}

pub fn banner_frame(bg: Color32, border: Color32, compact: bool) -> egui::Frame {
    egui::Frame::default()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(Metrics::BTN_RADIUS))
        .inner_margin(if compact {
            Metrics::BANNER_MARGIN_COMPACT
        } else {
            Metrics::BANNER_MARGIN
        })
}

/// Build a styled button whose enabled vs disabled appearance is unmistakable
/// in both light and dark themes.
pub fn styled_button(
    text: &str,
    font_size: f32,
    bold: bool,
    min_size: egui::Vec2,
    enabled: bool,
    fill: Color32,
    fg: Color32,
    stroke_color: Color32,
    p: &Palette,
) -> egui::Button<'static> {
    styled_button_ext(text, font_size, bold, min_size, enabled, false, false, fill, fg, stroke_color, p)
}

/// Extended button builder supporting fixed-width truncation and preserving an
/// active-mode border cue while disabled (e.g. during mode switch or config lock).
#[allow(clippy::too_many_arguments)]
pub fn styled_button_ext(
    text: &str,
    font_size: f32,
    bold: bool,
    min_size: egui::Vec2,
    enabled: bool,
    active_ring_when_disabled: bool,
    truncate: bool,
    fill: Color32,
    fg: Color32,
    stroke_color: Color32,
    p: &Palette,
) -> egui::Button<'static> {
    let (bg, text_color, border) = if enabled {
        (fill, fg, Stroke::new(1.0, stroke_color))
    } else if active_ring_when_disabled {
        (p.btn_disabled_bg, p.info_fg, Stroke::new(1.5, p.primary_bg))
    } else {
        (p.btn_disabled_bg, p.btn_disabled_fg, Stroke::new(1.0, p.btn_disabled_border))
    };
    let mut rt = egui::RichText::new(text.to_string())
        .size(font_size)
        .color(text_color);
    if bold {
        rt = rt.strong();
    }
    let mut btn = egui::Button::new(rt)
        .fill(bg)
        .stroke(border)
        .corner_radius(CornerRadius::same(Metrics::BTN_RADIUS))
        .min_size(min_size);
    if truncate {
        btn = btn.truncate();
    }
    btn
}
