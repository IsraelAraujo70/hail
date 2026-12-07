//! Colors, type sizes and icons for every window the app draws, in light and dark.
//!
//! Tokens are written as the sRGB values and alphas a designer reads (`Rgba`), composited the way
//! a browser does (Rune windows blend in sRGB). The contrast test at the bottom holds every text
//! token to WCAG 2.2 minimums on the surfaces it sits on.

use rune::{Color, El, Icon, SystemMaterial};

/// An sRGB color with straight alpha, as written in a design file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba(pub u8, pub u8, pub u8, pub f32);

impl Rgba {
    /// `top` composited over this opaque color, as a browser blends.
    pub fn mix_over(self, top: Rgba) -> Rgba {
        let m = |b: u8, t: u8| (t as f32 * top.3 + b as f32 * (1.0 - top.3)).round() as u8;
        Rgba(m(self.0, top.0), m(self.1, top.1), m(self.2, top.2), 1.0)
    }

    /// Porter-Duff source-over: `top` composited over `self` (both straight sRGB alpha).
    pub fn over(self, top: Rgba) -> Rgba {
        let a = top.3 + self.3 * (1.0 - top.3);
        if a <= 0.0 {
            return Rgba(0, 0, 0, 0.0);
        }
        let m = |b: u8, t: u8| ((t as f32 * top.3 + b as f32 * self.3 * (1.0 - top.3)) / a).round().clamp(0.0, 255.0) as u8;
        Rgba(m(self.0, top.0), m(self.1, top.1), m(self.2, top.2), a)
    }

    /// `#rrggbb` hex for CSS / page.js.
    pub fn hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }

    pub fn color(self) -> Color {
        let d = |c: u8| rune::color::srgb_decode(c as f32 / 255.0);
        Color { r: d(self.0), g: d(self.1), b: d(self.2), a: self.3 }
    }
}

const fn black(a: f32) -> Rgba {
    Rgba(0, 0, 0, a)
}
const fn white(a: f32) -> Rgba {
    Rgba(255, 255, 255, a)
}

/// One appearance's tokens, as sRGB.
#[derive(Clone, Copy, Debug)]
pub struct Tokens {
    /// What the window's vibrancy looks like behind everything (measured), then the window's own
    /// tint over it.
    pub behind: Rgba,
    pub tint: Rgba,
    pub text: Rgba,
    pub text2: Rgba,
    pub text3: Rgba,
    pub sep: Rgba,
    /// Toolbar capsules and chips.
    pub glass: Rgba,
    pub glass_edge: Rgba,
    pub glass_hi: Rgba,
    pub field: Rgba,
    pub hover: Rgba,
    pub press: Rgba,
    /// The sidebar and assistant sheets.
    pub panel: Rgba,
    /// Menus, the address suggestions and the voice HUD.
    pub popover: Rgba,
    pub tab_active: Rgba,
    pub bubble: Rgba,
    /// Settings: grouped rows and controls.
    pub group: Rgba,
    pub ctl: Rgba,
    pub shadow: Rgba,
    pub red: Rgba,
    pub orange: Rgba,
    pub green: Rgba,
    pub yellow: Rgba,
}

pub const LIGHT: Tokens = Tokens {
    behind: Rgba(233, 233, 235, 1.0),
    tint: white(0.0),
    text: black(0.86),
    text2: black(0.6),
    text3: black(0.44),
    sep: black(0.09),
    glass: white(0.62),
    glass_edge: black(0.075),
    glass_hi: white(0.9),
    field: white(0.78),
    hover: black(0.055),
    press: black(0.1),
    panel: Rgba(252, 252, 253, 0.7),
    popover: Rgba(252, 252, 253, 0.985),
    tab_active: white(0.92),
    bubble: Rgba(233, 233, 238, 1.0),
    group: white(0.7),
    ctl: black(0.06),
    shadow: black(0.12),
    red: Rgba(255, 59, 48, 1.0),
    orange: Rgba(255, 149, 0, 1.0),
    green: Rgba(40, 205, 65, 1.0),
    yellow: Rgba(255, 204, 0, 1.0),
};

pub const DARK: Tokens = Tokens {
    behind: Rgba(38, 38, 40, 1.0),
    tint: Rgba(18, 18, 20, 0.6),
    text: white(0.9),
    text2: Rgba(235, 235, 245, 0.64),
    text3: Rgba(235, 235, 245, 0.42),
    sep: white(0.09),
    glass: white(0.075),
    glass_edge: white(0.1),
    glass_hi: white(0.14),
    field: white(0.09),
    hover: white(0.075),
    press: white(0.13),
    panel: Rgba(36, 36, 38, 0.6),
    popover: Rgba(44, 44, 47, 0.985),
    tab_active: white(0.1),
    bubble: Rgba(58, 58, 60, 1.0),
    group: white(0.055),
    ctl: white(0.12),
    shadow: black(0.4),
    red: Rgba(255, 69, 58, 1.0),
    orange: Rgba(255, 159, 10, 1.0),
    green: Rgba(50, 215, 75, 1.0),
    yellow: Rgba(255, 214, 10, 1.0),
};

/// The macOS accent colors Settings offers; "multicolor" follows the system's.
pub const ACCENTS: [(&str, Rgba); 8] = [
    ("blue", Rgba(10, 122, 255, 1.0)),
    ("purple", Rgba(165, 80, 167, 1.0)),
    ("pink", Rgba(247, 79, 158, 1.0)),
    ("red", Rgba(255, 82, 87, 1.0)),
    ("orange", Rgba(247, 130, 27, 1.0)),
    ("yellow", Rgba(255, 198, 0, 1.0)),
    ("green", Rgba(98, 186, 70, 1.0)),
    ("graphite", Rgba(140, 140, 140, 1.0)),
];

/// Looks up one of the eight named accents in sRGB.
pub fn accent_rgba(name: &str) -> Option<Rgba> {
    ACCENTS.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
}

/// `#rrggbb` hex of one of the eight named accents.
pub fn accent_hex(name: &str) -> Option<String> {
    accent_rgba(name).map(Rgba::hex)
}

/// Accessible foreground ink for a persona color on its tinted chip or section header, in light or
/// dark mode (holds every color in [`ACCENTS`] to WCAG 4.5:1 on the chip and toolbar surfaces).
pub fn persona_ink(name: &str, dark: bool) -> Rgba {
    match (name, dark) {
        ("blue", false) => Rgba(0, 78, 182, 1.0),
        ("purple", false) => Rgba(116, 42, 120, 1.0),
        ("pink", false) => Rgba(170, 24, 96, 1.0),
        ("red", false) => Rgba(182, 28, 34, 1.0),
        ("orange", false) => Rgba(144, 64, 0, 1.0),
        ("yellow", false) => Rgba(118, 86, 0, 1.0),
        ("green", false) => Rgba(34, 108, 18, 1.0),
        ("graphite", false) => Rgba(74, 74, 78, 1.0),
        ("blue", true) => Rgba(106, 180, 255, 1.0),
        ("purple", true) => Rgba(220, 148, 222, 1.0),
        ("pink", true) => Rgba(255, 142, 198, 1.0),
        ("red", true) => Rgba(255, 148, 150, 1.0),
        ("orange", true) => Rgba(255, 166, 76, 1.0),
        ("yellow", true) => Rgba(255, 212, 54, 1.0),
        ("green", true) => Rgba(128, 216, 98, 1.0),
        ("graphite", true) => Rgba(190, 190, 196, 1.0),
        _ => accent_rgba(name).unwrap_or(if dark { white(0.9) } else { black(0.86) }),
    }
}

impl Tokens {
    /// Applies a faint wash of a persona's color behind the toolbar/window chrome and tints the
    /// active top-tab pill to match, while keeping every text surface above WCAG 2.2 minimums.
    pub fn tinted(self, dark: bool, accent: Rgba) -> Self {
        let wash = if dark {
            // Deep, low-luminance tint of the persona's hue so dark surfaces stay rich and legible.
            let deep = |c: u8| (c as f32 * 0.36).round() as u8;
            Rgba(deep(accent.0), deep(accent.1), deep(accent.2), 0.28)
        } else {
            Rgba(accent.0, accent.1, accent.2, 0.11)
        };
        let tab_active = if dark {
            Rgba(accent.0, accent.1, accent.2, 0.22)
        } else {
            white(0.88).over(Rgba(accent.0, accent.1, accent.2, 0.16))
        };
        Tokens { tint: self.tint.over(wash), tab_active, ..self }
    }
}

/// The tokens a view paints with, resolved for one appearance and accent.
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub dark: bool,
    pub accent: Color,
    pub on_accent: Color,
    pub tint: Color,
    /// The window's tint over its measured vibrancy, opaque: the fill when the user turns on
    /// Reduce Transparency.
    pub window: Color,
    pub text: Color,
    pub text2: Color,
    pub text3: Color,
    pub sep: Color,
    pub glass: Color,
    pub glass_edge: Color,
    pub glass_hi: Color,
    pub field: Color,
    pub hover: Color,
    pub press: Color,
    pub panel: Color,
    pub popover: Color,
    pub tab_active: Color,
    pub bubble: Color,
    pub group: Color,
    pub ctl: Color,
    pub shadow: Color,
    pub red: Color,
    pub orange: Color,
    pub green: Color,
    pub yellow: Color,
}

impl Theme {
    /// `accent` is a name from [`ACCENTS`]; anything else uses `system` (the user's macOS accent).
    pub fn new(dark: bool, accent: &str, system: Color) -> Self {
        Self::build(dark, if dark { DARK } else { LIGHT }, accent, system)
    }

    /// Resolves a theme for the active persona when several personas exist: its color replaces the
    /// configured accent and adds a faint toolbar wash (and tinted active tab fill).
    pub fn with_persona_tint(dark: bool, persona_color: &str, system: Color) -> Self {
        let base = if dark { DARK } else { LIGHT };
        let t = accent_rgba(persona_color).map_or(base, |c| base.tinted(dark, c));
        Self::build(dark, t, persona_color, system)
    }

    fn build(dark: bool, t: Tokens, accent: &str, system: Color) -> Self {
        let accent = accent_rgba(accent).map(Rgba::color).unwrap_or(system);
        Theme {
            dark,
            accent,
            on_accent: Color::WHITE,
            tint: t.tint.color(),
            window: t.behind.mix_over(t.tint).color(),
            text: t.text.color(),
            text2: t.text2.color(),
            text3: t.text3.color(),
            sep: t.sep.color(),
            glass: t.glass.color(),
            glass_edge: t.glass_edge.color(),
            glass_hi: t.glass_hi.color(),
            field: t.field.color(),
            hover: t.hover.color(),
            press: t.press.color(),
            panel: t.panel.color(),
            popover: t.popover.color(),
            tab_active: t.tab_active.color(),
            bubble: t.bubble.color(),
            group: t.group.color(),
            ctl: t.ctl.color(),
            shadow: t.shadow.color(),
            red: t.red.color(),
            orange: t.orange.color(),
            green: t.green.color(),
            yellow: t.yellow.color(),
        }
    }
}

impl Theme {
    /// AppKit's push and pop-up button face: white in light mode, the control fill in dark.
    pub fn button(&self) -> Color {
        if self.dark { self.ctl } else { Color::WHITE }
    }
}

/// A window's background: its tint over the system's sidebar vibrancy, or the same color opaque
/// under Reduce Transparency.
pub trait WindowFill {
    fn window_fill(self, t: &Theme, reduced_transparency: bool) -> Self;
}

impl WindowFill for El {
    fn window_fill(self, t: &Theme, reduced_transparency: bool) -> El {
        if reduced_transparency || !cfg!(target_os = "macos") {
            self.fill(t.window)
        } else {
            self.fill(t.tint).system_material(SystemMaterial::Sidebar)
        }
    }
}

/// macOS type ramp, in points.
pub mod size {
    /// Body text, labels and menus.
    pub const BODY: f32 = 13.0;
    /// Secondary lines under a label.
    pub const CAPTION: f32 = 11.0;
    /// Tab titles and pills.
    pub const SMALL: f32 = 12.0;
    pub const TITLE: f32 = 15.0;
}

// ── Icons ───────────────────────────────────────────────────────────────────
// 24-point line icons drawn in the element's color, matching SF Symbols' regular weight at 17 pt.

macro_rules! line_icon {
    ($name:ident, $body:literal) => {
        pub static $name: Icon = Icon {
            name: stringify!($name),
            view: 24.0,
            body: concat!(
                r#"<g fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">"#,
                $body,
                "</g>"
            ),
        };
    };
}

macro_rules! fill_icon {
    ($name:ident, $body:literal) => {
        pub static $name: Icon =
            Icon { name: stringify!($name), view: 24.0, body: concat!(r#"<g fill="currentColor" stroke="none">"#, $body, "</g>") };
    };
}

pub mod icons {
    use super::Icon;
    line_icon!(SIDEBAR, r#"<rect x="3" y="4.5" width="18" height="15" rx="3.5"/><path d="M9.5 4.5v15"/><path d="M5.6 8.2h1.6M5.6 11h1.6"/>"#);
    line_icon!(BACK, r#"<path d="M14.5 5.5 8 12l6.5 6.5"/>"#);
    line_icon!(FORWARD, r#"<path d="M9.5 5.5 16 12l-6.5 6.5"/>"#);
    line_icon!(RELOAD, r#"<path d="M19.2 12.6A7.3 7.3 0 1 1 17 7.1"/><path d="M17.6 3.6v4.1h-4.1"/>"#);
    line_icon!(CLOSE, r#"<path d="M7 7l10 10M17 7 7 17"/>"#);
    line_icon!(PLUS, r#"<path d="M12 5v14M5 12h14"/>"#);
    line_icon!(SEARCH, r#"<circle cx="10.8" cy="10.8" r="6.3"/><path d="m15.6 15.6 4.4 4.4"/>"#);
    line_icon!(GLOBE, r#"<circle cx="12" cy="12" r="8.5"/><path d="M3.5 12h17M12 3.5c2.4 2.6 3.5 5.4 3.5 8.5s-1.1 5.9-3.5 8.5c-2.4-2.6-3.5-5.4-3.5-8.5s1.1-5.9 3.5-8.5z"/>"#);
    line_icon!(SPARKLES, r#"<path d="M11 3.5c.6 3.9 2.6 5.9 6.5 6.5-3.9.6-5.9 2.6-6.5 6.5-.6-3.9-2.6-5.9-6.5-6.5 3.9-.6 5.9-2.6 6.5-6.5z"/><path d="M18 14.5c.3 1.9 1.1 2.7 3 3-1.9.3-2.7 1.1-3 3-.3-1.9-1.1-2.7-3-3 1.9-.3 2.7-1.1 3-3z"/>"#);
    line_icon!(GEAR, r#"<circle cx="12" cy="12" r="3"/><path d="M12 2.8v2.4M12 18.8v2.4M21.2 12h-2.4M5.2 12H2.8M18.5 5.5l-1.7 1.7M7.2 16.8l-1.7 1.7M18.5 18.5l-1.7-1.7M7.2 7.2 5.5 5.5"/><circle cx="12" cy="12" r="6.6"/>"#);
    line_icon!(MIC, r#"<rect x="9" y="3" width="6" height="11" rx="3"/><path d="M5.5 11a6.5 6.5 0 0 0 13 0M12 17.5V21M9 21h6"/>"#);
    line_icon!(MIC_OFF, r#"<rect x="9" y="3" width="6" height="11" rx="3"/><path d="M5.5 11a6.5 6.5 0 0 0 13 0M12 17.5V21M9 21h6M4 4l16 16"/>"#);
    fill_icon!(CAMERA_FILL, r#"<rect x="2.5" y="6" width="13" height="12" rx="3"/><path d="m16.8 10.4 4.7-3v9.2l-4.7-3z"/>"#);
    fill_icon!(MIC_FILL, r#"<rect x="8.5" y="2.5" width="7" height="12" rx="3.5"/><path d="M5 10.5a7 7 0 0 0 14 0h-1.8a5.2 5.2 0 0 1-10.4 0zM11.1 18.9h1.8V21h-1.8z"/>"#);
    line_icon!(UP, r#"<path d="M12 19V5M6 11l6-6 6 6"/>"#);
    line_icon!(STAR, r#"<path d="m12 3.8 2.5 5.1 5.6.8-4 3.9 1 5.6-5.1-2.7-5 2.7.9-5.6-4-3.9 5.6-.8z"/>"#);
    fill_icon!(STAR_FILL, r#"<path d="m12 3.8 2.5 5.1 5.6.8-4 3.9 1 5.6-5.1-2.7-5 2.7.9-5.6-4-3.9 5.6-.8z"/>"#);
    line_icon!(CLOCK, r#"<circle cx="12" cy="12" r="8.5"/><path d="M12 7.5V12l3 2"/>"#);
    line_icon!(DOWNLOAD, r#"<circle cx="12" cy="12" r="8.5"/><path d="M12 7.5v8.5M8.5 12.5 12 16l3.5-3.5"/>"#);
    line_icon!(CHECK, r#"<circle cx="12" cy="12" r="8.5"/><path d="m8.3 12.2 2.5 2.5 5-5"/>"#);
    line_icon!(TICK, r#"<path d="m6 12.5 4 4 8-9"/>"#);
    line_icon!(ARROW, r#"<circle cx="12" cy="12" r="8.5"/><path d="m11 8.5 3.5 3.5-3.5 3.5"/>"#);
    line_icon!(WARN, r#"<path d="M12 4 3 19.5h18z"/><path d="M12 10v4.2M12 16.8v.2"/>"#);
    line_icon!(ASK, r#"<circle cx="12" cy="12" r="8.5"/><path d="M9.6 9.5a2.5 2.5 0 1 1 3.3 2.4c-.6.2-.9.7-.9 1.3v.6M12 16.7v.2"/>"#);
    line_icon!(TRASH, r#"<path d="M5 7h14M10 7V5h4v2M7 7l1 12.5h8L17 7"/>"#);
    line_icon!(KEY, r#"<circle cx="8" cy="12" r="4"/><path d="M12 12h9M18 12v3M21 12v2"/>"#);
    // A login saved only in another persona: the same key, dashed.
    line_icon!(KEY_HOLLOW, r#"<circle cx="8" cy="12" r="4" stroke-dasharray="2.2 2"/><path d="M12 12h9M18 12v3M21 12v2" stroke-dasharray="2.2 2"/>"#);
    // Locked external password source (e.g. Bitwarden): key with a small padlock badge.
    line_icon!(KEY_LOCKED, r#"<circle cx="7.5" cy="10" r="3.5"/><path d="M11 10h8M17 10v2.2"/><rect x="13.5" y="14.5" width="7" height="5.5" rx="1.2"/><path d="M15 14.5v-1.2a2 2 0 0 1 4 0v1.2"/>"#);
    // Persona icons (Settings → Personas).
    line_icon!(PERSON, r#"<circle cx="12" cy="8.5" r="3.8"/><path d="M4.8 20c.8-3.9 3.6-6 7.2-6s6.4 2.1 7.2 6"/>"#);
    line_icon!(BRIEFCASE, r#"<rect x="3.5" y="7.5" width="17" height="12" rx="2.5"/><path d="M9 7.5V5.8c0-.7.6-1.3 1.3-1.3h3.4c.7 0 1.3.6 1.3 1.3v1.7M3.5 12.5h17"/>"#);
    line_icon!(HOME, r#"<path d="M4.5 10.5 12 4l7.5 6.5V19a1 1 0 0 1-1 1h-4v-5.5h-5V20h-4a1 1 0 0 1-1-1z"/>"#);
    line_icon!(HEART, r#"<path d="M12 19.5s-7.5-4.6-7.5-10A4.2 4.2 0 0 1 12 7a4.2 4.2 0 0 1 7.5 2.5c0 5.4-7.5 10-7.5 10z"/>"#);
    line_icon!(COMPOSE, r#"<path d="M19 13.5V18a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2h4.5"/><path d="M17.6 3.9a1.9 1.9 0 0 1 2.7 2.7L12.6 14.3 9 15l.7-3.6z"/>"#);
    line_icon!(EXPAND, r#"<path d="M9 6l6 6-6 6"/>"#);
    line_icon!(CHEVRON_DOWN, r#"<path d="M6 9l6 6 6-6"/>"#);
    line_icon!(GROUP, r#"<rect x="4" y="8" width="16" height="11.5" rx="2.5"/><path d="M7.5 4.8h9"/>"#);
    line_icon!(CHEVRONS, r#"<path d="M8.5 9.5 12 6l3.5 3.5M8.5 14.5 12 18l3.5-3.5"/>"#);
    line_icon!(APPEARANCE, r#"<circle cx="12" cy="12" r="8.5"/><path d="M12 3.5v17M12 7.5h4.6M12 11.5h7.4M12 15.5h5.6"/>"#);
    line_icon!(BOOK, r#"<path d="M12 6.5c-2.2-1.6-4.9-2-7.5-1.5v13c2.6-.5 5.3-.1 7.5 1.5 2.2-1.6 4.9-2 7.5-1.5V5c-2.6-.5-5.3-.1-7.5 1.5zM12 6.5v13"/>"#);
    line_icon!(IMPORT, r#"<path d="M12 4v11M7.5 10.5 12 15l4.5-4.5M5 19.5h14"/>"#);
    // Assistant controls & T3-style work log icons.
    fill_icon!(STOP, r#"<rect x="4.5" y="4.5" width="15" height="15" rx="2.8"/>"#);
    fill_icon!(PLAY, r#"<path d="M6 4.2v15.6L19.5 12z"/>"#);
    fill_icon!(PAUSE, r#"<rect x="5.5" y="4" width="4.4" height="16" rx="1.5"/><rect x="14.1" y="4" width="4.4" height="16" rx="1.5"/>"#);
    line_icon!(SPEAKER, r#"<path d="M11 5.5 6.5 9.2H3.5v5.6h3L11 18.5z"/><path d="M15.2 9.2a4.2 4.2 0 0 1 0 5.6"/><path d="M18 6.8a7.8 7.8 0 0 1 0 10.4"/>"#);
    line_icon!(REDIRECT, r#"<path d="m15 14 5-5-5-5"/><path d="M4 20v-7a4 4 0 0 1 4-4h12"/>"#);
    line_icon!(COPY, r#"<rect x="9" y="9" width="11" height="11" rx="2"/><path d="M5 15H4.5A1.5 1.5 0 0 1 3 13.5v-9A1.5 1.5 0 0 1 4.5 3h9A1.5 1.5 0 0 1 15 4.5V5"/>"#);
    line_icon!(CURSOR, r#"<path d="M5 4l6.2 15.2 2.4-5.4 5.4-2.4z"/><path d="M13.5 13.5l5.5 5.5"/>"#);
    line_icon!(SCROLL, r#"<path d="M12 4.5v15M8.5 8 12 4.5 15.5 8M8.5 16 12 19.5 15.5 16"/>"#);
    line_icon!(TYPE, r#"<rect x="3" y="6.5" width="18" height="11" rx="2.5"/><path d="M7.5 12h6"/>"#);
    line_icon!(CHAT_LIST, r#"<path d="M5 6.5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-6l-4 3v-3H7a2 2 0 0 1-2-2z"/><path d="M8.5 9h7M8.5 12h4.5"/>"#);
    pub static LOCK: Icon = Icon {
        name: "LOCK",
        view: 24.0,
        body: r#"<rect x="5.5" y="10.5" width="13" height="9.5" rx="2.2" fill="currentColor"/><path d="M8.5 10.5V8a3.5 3.5 0 0 1 7 0v2.5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn over(top: Rgba, base: [f64; 3]) -> [f64; 3] {
        let a = top.3 as f64;
        [top.0, top.1, top.2].map(f64::from).iter().zip(base).map(|(t, b)| t * a + b * (1.0 - a)).collect::<Vec<_>>().try_into().unwrap()
    }

    fn luminance(rgb: [f64; 3]) -> f64 {
        let l = rgb.map(|c| {
            let c = c / 255.0;
            if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        });
        0.2126 * l[0] + 0.7152 * l[1] + 0.0722 * l[2]
    }

    fn ratio(a: [f64; 3], b: [f64; 3]) -> f64 {
        let (x, y) = (luminance(a), luminance(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// Every text token on every surface it is drawn on, composited over the window as macOS
    /// draws it: WCAG 2.2 text 4.5:1, secondary text 4.5:1, tertiary text (placeholders, hints) 3:1.
    fn failures(t: &Tokens) -> Vec<String> {
        let window = over(t.tint, [t.behind.0, t.behind.1, t.behind.2].map(f64::from));
        let surfaces = [
            ("window", None),
            ("panel", Some(t.panel)),
            ("field", Some(t.field)),
            ("bubble", Some(t.bubble)),
            ("popover", Some(t.popover)),
            ("group", Some(t.group)),
            ("glass", Some(t.glass)),
        ];
        let texts = [("text", t.text, 4.5), ("text2", t.text2, 4.5), ("text3", t.text3, 3.0)];
        let mut out = Vec::new();
        for (name, surface) in surfaces {
            let s = surface.map_or(window, |c| over(c, window));
            for (tname, tc, min) in texts {
                let r = ratio(over(tc, s), s);
                if r < min {
                    out.push(format!("{tname} on {name}: {r:.2} (min {min})"));
                }
            }
        }
        out
    }

    #[test]
    fn text_meets_wcag_contrast_in_light_and_dark() {
        let light = failures(&LIGHT);
        let dark = failures(&DARK);
        assert!(light.is_empty() && dark.is_empty(), "light: {light:?}\ndark: {dark:?}");
    }

    #[test]
    fn every_persona_color_meets_wcag_contrast_on_the_tinted_toolbar_and_chip() {
        for (name, accent) in ACCENTS {
            for (mode, dark, base) in [("light", false, LIGHT), ("dark", true, DARK)] {
                let t = base.tinted(dark, accent);
                let bad = failures(&t);
                assert!(bad.is_empty(), "{name} ({mode}): {bad:?}");
                // Active top tab: primary text over tinted tab_active on the tinted window.
                let window = over(t.tint, [t.behind.0, t.behind.1, t.behind.2].map(f64::from));
                let active_tab = over(t.tab_active, window);
                let tab_ratio = ratio(over(t.text, active_tab), active_tab);
                assert!(tab_ratio >= 4.5, "{name} ({mode}) text on active tab: {tab_ratio:.2} (min 4.5)");
                // Sidebar active tab: primary text over accent@0.24 on the sidebar panel.
                let panel = over(t.panel, window);
                let vtab = over(Rgba(accent.0, accent.1, accent.2, 0.24), panel);
                let vtab_ratio = ratio(over(t.text, vtab), vtab);
                assert!(vtab_ratio >= 4.5, "{name} ({mode}) text on sidebar active tab: {vtab_ratio:.2} (min 4.5)");
                // Persona chip inside the address field: ink over accent@0.14 on the field.
                let field = over(t.field, window);
                let chip = over(Rgba(accent.0, accent.1, accent.2, 0.14), field);
                let ink = persona_ink(name, dark);
                let chip_ratio = ratio(over(ink, chip), chip);
                assert!(chip_ratio >= 4.5, "{name} ({mode}) chip ink: {chip_ratio:.2} (min 4.5)");
                // Persona icon on the HUD (address field) and sidebar section header (panel).
                let hud_ratio = ratio(over(ink, field), field);
                assert!(hud_ratio >= 4.5, "{name} ({mode}) hud icon ink: {hud_ratio:.2} (min 4.5)");
                let rail_chip = over(Rgba(accent.0, accent.1, accent.2, 0.14), panel);
                let rail_ratio = ratio(over(ink, rail_chip), rail_chip);
                assert!(rail_ratio >= 4.5, "{name} ({mode}) rail icon ink: {rail_ratio:.2} (min 4.5)");
                // Start Page persona pill (start.html): ink over accent wash on #f5f5f7 / #1c1c1e.
                let start_base = if dark { [28.0, 28.0, 30.0] } else { [245.0, 245.0, 247.0] };
                let start_wash = over(Rgba(accent.0, accent.1, accent.2, if dark { 0.11 } else { 0.14 }), start_base);
                let start_pill = over(Rgba(accent.0, accent.1, accent.2, if dark { 0.18 } else { 0.13 }), start_wash);
                let start_ratio = ratio(over(ink, start_pill), start_pill);
                assert!(start_ratio >= 4.5, "{name} ({mode}) start page pill ink: {start_ratio:.2} (min 4.5)");
            }
        }
    }

    #[test]
    fn the_gate_catches_a_faded_token() {
        let faded = Tokens { text2: black(0.4), ..LIGHT };
        assert!(failures(&faded).iter().any(|f| f.starts_with("text2 on window")));
    }
}
