//! Skipper, the assistant's face: a little round captain. Its body is the app icon's lit sphere
//! (sky over a purple sea with a pink crest) and it wears a captain's hat, because the browser is
//! the ship and the assistant steers it.
//!
//! One pose per mood, each with a short calm loop (timings after OpenBot's agents: blinks of about
//! 0.12 s closing and 0.16 s opening a few seconds apart, slow small bobs, glances that hold):
//! idle blinks and bobs; listening opens its eyes wide, leans in and swells with your voice;
//! thinking glances around; acting cocks its hat, narrows its eyes and turns the helm; done hops and
//! tips its hat with happy eyes; error shakes its head with squeezed eyes and a drop of spray.
//!
//! Everything is drawn on a 64-point stage and scaled to the size asked for, so each motion is
//! authored once. Under Reduce Motion Rune holds the loops on their first pose and skips the
//! one-shots; every mood still reads from its pose alone.

use std::f32::consts::PI;

use rune::shape::{LineCap, Shape};
use rune::{Beat, Easing, El, Sequence, Spring, el};

use crate::theme::Rgba;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mood {
    Idle,
    Listening,
    Thinking,
    Acting,
    Done,
    Error,
}

impl Mood {
    /// What VoiceOver says about Skipper.
    pub fn label(self) -> &'static str {
        match self {
            Mood::Idle => crate::i18n::tr("mascot.idle"),
            Mood::Listening => crate::i18n::tr("mascot.listening"),
            Mood::Thinking => crate::i18n::tr("mascot.thinking"),
            Mood::Acting => crate::i18n::tr("mascot.acting"),
            Mood::Done => crate::i18n::tr("mascot.done"),
            Mood::Error => crate::i18n::tr("mascot.error"),
        }
    }
}

const STAGE: f32 = 64.0;

// The icon's palette.
const SKY_TOP: Rgba = Rgba(0x9f, 0xe8, 0xff, 1.0);
const SKY_MID: Rgba = Rgba(0x4f, 0x8d, 0xff, 1.0);
const SKY_LOW: Rgba = Rgba(0x6a, 0x4c, 0xf5, 1.0);
const SEA: Rgba = Rgba(0x4a, 0x2c, 0xd0, 1.0);
const CREST: Rgba = Rgba(0xff, 0x7a, 0xd6, 1.0);
const BLUSH: Rgba = Rgba(0xff, 0x8a, 0xc4, 1.0);
const SAIL: Rgba = Rgba(0xf4, 0xf6, 0xfb, 1.0);
const SAIL_SHADE: Rgba = Rgba(0xd9, 0xde, 0xf0, 1.0);
const INK: Rgba = Rgba(0x1b, 0x12, 0x50, 1.0);
const BAND: Rgba = Rgba(0x2b, 0x22, 0x7a, 1.0);
const GLOW: Rgba = Rgba(0x4b, 0x5c, 0xff, 1.0);
const SPRAY: Rgba = Rgba(0x7f, 0xe3, 0xff, 1.0);

const fn white(a: f32) -> Rgba {
    Rgba(255, 255, 255, a)
}

// Geometry on the stage: the sphere, and the eyes' centers on it.
const BODY: [f32; 3] = [32.0, 38.0, 23.0];
const EYE_W: f32 = 5.6;
const EYE_H: f32 = 10.5;
const SQUINT_H: f32 = 4.6;
const EYES_X: [f32; 2] = [24.5, 39.5];
const EYES_Y: f32 = 37.0;

// ── Motion (stage points and radians; each beat's easing shapes the way into it) ─────────────

/// Idle and thinking: a 1.4 pt bob every 3.6 s.
const BOB: &[Beat] = &[Beat::new(0.0), Beat::new(1.8).translate(0.0, -1.4), Beat::new(3.6)];
/// Acting: quicker and smaller, riding a swell.
const SWELL: &[Beat] = &[Beat::new(0.0), Beat::new(0.55).translate(0.0, -1.0), Beat::new(1.1)];
/// Done: a hop with a small squash on landing.
const HOP: &[Beat] = &[
    Beat::new(0.0),
    Beat::new(0.16).translate(0.0, -5.0).scale(1.03).easing(Easing::EASE_OUT),
    Beat::new(0.34).translate(0.0, 0.6).scale(0.97).easing(Easing::EASE_IN),
    Beat::new(0.54).easing(Easing::EASE_OUT),
];
/// Done: the hat lifts and settles just after the hop, a tip of the hat.
const TIP: &[Beat] = &[
    Beat::new(0.0),
    Beat::new(0.1),
    Beat::new(0.3).translate(0.0, -3.5).rotate(-0.16).easing(Easing::EASE_OUT),
    Beat::new(0.62).easing(Easing::OVERSHOOT),
];
/// Error: a quick head shake.
const SHAKE: &[Beat] = &[
    Beat::new(0.0),
    Beat::new(0.09).rotate(-0.14),
    Beat::new(0.2).rotate(0.12),
    Beat::new(0.31).rotate(-0.08),
    Beat::new(0.42).rotate(0.04),
    Beat::new(0.52),
];
/// Error: a drop of spray runs down beside the hat.
const DROP: &[Beat] = &[
    Beat::new(0.0).opacity(0.0),
    Beat::new(0.15).opacity(1.0),
    Beat::new(0.5).opacity(1.0).translate(0.0, 2.0),
    Beat::new(1.0).opacity(0.0).translate(0.0, 6.0).easing(Easing::EASE_IN),
];
/// Thinking: looks up and around, holding each look.
const GLANCE: &[Beat] = &[
    Beat::new(0.0),
    Beat::new(0.4).translate(-2.6, -2.2),
    Beat::new(1.2).translate(-2.6, -2.2),
    Beat::new(1.65).translate(2.4, -2.6),
    Beat::new(2.35).translate(2.4, -2.6),
    Beat::new(2.75).translate(0.0, -3.0),
    Beat::new(3.25).translate(0.0, -3.0),
    Beat::new(3.65),
];
/// Idle: now and then a look to the side.
const WANDER: &[Beat] = &[
    Beat::new(0.0),
    Beat::new(5.5),
    Beat::new(6.0).translate(2.2, 0.4),
    Beat::new(7.4).translate(2.2, 0.4),
    Beat::new(8.0),
    Beat::new(11.0),
];
/// Acting: the helm turns one way and back.
const STEER: &[Beat] = &[Beat::new(0.0).rotate(-0.45), Beat::new(0.8).rotate(0.45), Beat::new(1.6).rotate(-0.45)];

/// A blink every 4.3 s for an eye `h` tall: the eye's window drops `h / 2` while the eye inside it
/// rises `h`, so what shows shrinks to a sliver at the middle and opens again.
const fn blink(h: f32, window: bool) -> [Beat; 5] {
    let shut = h - 1.4;
    let y = if window { shut / 2.0 } else { -shut };
    [
        Beat::new(0.0),
        Beat::new(4.0),
        Beat::new(4.12).translate(0.0, y).easing(Easing::EASE_IN),
        Beat::new(4.15).translate(0.0, y),
        Beat::new(4.31).easing(Easing::EASE_OUT),
    ]
}
const BLINK_WINDOW: &[Beat] = &blink(EYE_H, true);
const BLINK_EYE: &[Beat] = &blink(EYE_H, false);
const SQUINT_WINDOW: &[Beat] = &blink(SQUINT_H, true);
const SQUINT_EYE: &[Beat] = &blink(SQUINT_H, false);

fn repeat(beats: &'static [Beat]) -> Sequence {
    Sequence::new(beats).repeating()
}

fn once(beats: &'static [Beat]) -> Sequence {
    Sequence::new(beats).release()
}

/// Skipper, `size` points square. `id` keeps two Skippers in one window apart; `level` is the live
/// microphone level (it swells with your voice while listening).
pub fn skipper(id: &str, mood: Mood, level: f32, size: f32) -> El {
    let k = |part: &str| format!("{id}-{part}");
    let voice = (level * 30.0).min(1.0);

    // The parts that follow the figure: halo, sphere, face, cheeks, hat, and the mood's props.
    let mut scene = el().key(k(match mood {
        // A new key replays the entrance: a hop when a request lands, a shake when it fails.
        Mood::Done => "beat-done",
        Mood::Error => "beat-error",
        _ => "beat",
    }))
    .absolute(0.0, 0.0)
    .size(STAGE, STAGE)
    .origin(0.5, 0.9)
    .child(halo(&k("halo"), mood, voice))
    .child(sphere(&k("body")))
    .child(face(&k, mood))
    .child(cheeks(&k("cheeks"), mood))
    .child(hat(&k("hat"), mood));
    scene = match mood {
        Mood::Done => scene.sequence(once(HOP)),
        Mood::Error => scene.sequence(once(SHAKE)).child(spray(&k("spray"))),
        Mood::Acting => scene.child(helm(&k("helm"))),
        _ => scene,
    };

    let mut figure = el()
        .key(k("figure"))
        .absolute(0.0, 0.0)
        .size(STAGE, STAGE)
        .origin(0.5, 0.9)
        .motion(Spring::new(0.3, 0.15))
        .child(scene);
    figure = match mood {
        Mood::Idle | Mood::Thinking => figure.sequence(repeat(BOB)),
        Mood::Acting => figure.sequence(repeat(SWELL)).rotate(-0.05),
        // Leans in and swells with your voice.
        Mood::Listening => figure.rotate(-0.07).scale(1.0 + 0.08 * voice).scale_motion(Spring::new(0.12, 0.0)),
        Mood::Done | Mood::Error => figure,
    };

    el().key(k("skipper"))
        .role("image")
        .label(mood.label())
        .size(size, size)
        .child(el().key(k("stage")).absolute((size - STAGE) / 2.0, (size - STAGE) / 2.0).size(STAGE, STAGE).scale(size / STAGE).child(figure))
}

/// The soft light around the sphere, cyan and growing with your voice while listening.
fn halo(key: &str, mood: Mood, voice: f32) -> El {
    let [cx, cy, r] = BODY;
    let (blur, color) = match mood {
        Mood::Listening => (8.0 + 12.0 * voice, SPRAY.color().alpha(0.4 + 0.4 * voice)),
        Mood::Acting => (12.0, GLOW.color().alpha(0.6)),
        Mood::Done => (12.0, SPRAY.color().alpha(0.55)),
        Mood::Error => (10.0, CREST.color().alpha(0.45)),
        _ => (9.0, GLOW.color().alpha(0.38)),
    };
    el().key(key).absolute(cx - r, cy - r).size(2.0 * r, 2.0 * r).radius(r).fill(SKY_MID.color()).shadow(1.0, blur, color).motion(Spring::new(0.25, 0.0))
}

/// The lit sphere: sky over a purple sea with a pink crest, a gloss, and a thin bright rim.
fn sphere(key: &str) -> El {
    let [cx, cy, r] = BODY;
    let d = 2.0 * r;
    let wave = "M0 34.5 C8 32.5 14 30.5 23 31.5 C31 32.5 37 35.5 46 33.5";
    el().key(key)
        .absolute(cx - r, cy - r)
        .size(d, d)
        .radius(r)
        .fill(SKY_MID.color())
        .linear_gradient(PI, [(0.0, SKY_TOP.color()), (0.55, SKY_MID.color()), (1.0, SKY_LOW.color())])
        .clip_rounded(r)
        .child(
            el().absolute(0.0, 0.0)
                .size(d, d)
                .shape(Shape::new().fill_svg(&format!("{wave} L46 46 L0 46 Z"), SEA.color()).stroke_svg(wave, 1.6, LineCap::Round, CREST.color())),
        )
        .child(el().absolute(0.0, 0.0).size(d, d).radial_gradient([0.36, 0.2], 21.0, [(0.0, white(0.6).color()), (1.0, white(0.0).color())]))
        .child(el().absolute(0.0, 0.0).size(d, d).radius(r).border(0.8, white(0.4).color()))
}

/// The eyes, in the pose of the mood, on a face that glances around.
fn face(k: &impl Fn(&str) -> String, mood: Mood) -> El {
    let mut face = el().key(k("face")).absolute(0.0, 0.0).size(STAGE, STAGE).origin(0.5, EYES_Y / STAGE).motion(Spring::new(0.3, 0.1));
    face = match mood {
        Mood::Idle => face.sequence(repeat(WANDER)),
        Mood::Thinking => face.sequence(repeat(GLANCE)),
        // Wide awake.
        Mood::Listening => face.scale(1.12),
        // Eyes on the page, down to the left.
        Mood::Acting => face.offset(-1.8, 1.2),
        Mood::Done | Mood::Error => face,
    };
    match mood {
        Mood::Done => face.child(strokes(&k("eyes-happy"), 2.2, &["M21.6 39 Q24.5 34.4 27.4 39", "M36.6 39 Q39.5 34.4 42.4 39", "M29.6 44.2 Q32 46.6 34.4 44.2"])),
        Mood::Error => face.child(strokes(&k("eyes-oops"), 2.2, &["M22 34.4 L27 37.4 L22 40.4", "M42 34.4 L37 37.4 L42 40.4"])),
        // Narrowed under determined brows.
        Mood::Acting => face
            .child(eye(&k("eye-l"), EYES_X[0], SQUINT_H, SQUINT_WINDOW, SQUINT_EYE))
            .child(eye(&k("eye-r"), EYES_X[1], SQUINT_H, SQUINT_WINDOW, SQUINT_EYE))
            .child(strokes(&k("brows"), 1.7, &["M21.8 32.4 L27.2 33.2", "M42.2 32.4 L36.8 33.2"])),
        _ => face.child(eye(&k("eye-l"), EYES_X[0], EYE_H, BLINK_WINDOW, BLINK_EYE)).child(eye(&k("eye-r"), EYES_X[1], EYE_H, BLINK_WINDOW, BLINK_EYE)),
    }
}

/// A tall eye with a glint, blinking: its window and the eye inside move in opposite directions.
fn eye(key: &str, x: f32, h: f32, window: &'static [Beat], inner: &'static [Beat]) -> El {
    el().key(key)
        .absolute(x - EYE_W / 2.0, EYES_Y - h / 2.0 + (EYE_H - h) / 2.0)
        .size(EYE_W, h)
        .clip_rounded(EYE_W / 2.0)
        .sequence(repeat(window))
        .child(
            el().size(EYE_W, h)
                .radius(EYE_W / 2.0)
                .fill(INK.color())
                .sequence(repeat(inner))
                .child(el().absolute(EYE_W * 0.52, 1.5).size(1.8, 1.8).radius(0.9).fill(white(0.92).color())),
        )
}

/// Features drawn as ink strokes: happy arcs and a smile, squeezed > <, brows.
fn strokes(key: &str, width: f32, paths: &[&str]) -> El {
    let shape = paths.iter().fold(Shape::new(), |s, d| s.stroke_svg(d, width, LineCap::Round, INK.color()));
    el().key(key).absolute(0.0, 0.0).size(STAGE, STAGE).shape(shape)
}

fn cheeks(key: &str, mood: Mood) -> El {
    let a = if mood == Mood::Done { 0.9 } else { 0.72 };
    el().key(key)
        .absolute(0.0, 0.0)
        .size(STAGE, STAGE)
        .child(el().absolute(16.4, 43.0).size(7.0, 3.6).radius(1.8).fill(BLUSH.color().alpha(a)))
        .child(el().absolute(40.6, 43.0).size(7.0, 3.6).radius(1.8).fill(BLUSH.color().alpha(a)))
}

/// The captain's hat: a white crown with a pink badge, a navy band and a visor, cocked by mood.
fn hat(key: &str, mood: Mood) -> El {
    let shape = Shape::new()
        .fill_svg("M3 11 C2.5 5 11 2 19 2 C27 2 35.5 5 35 11 C34.8 13.8 31.5 16 29 16 L9 16 C6.5 16 3.2 13.8 3 11 Z", SAIL.color())
        .fill_svg("M4.2 13 C8 15 30 15 33.8 13 C33 15 31 16 29 16 L9 16 C7 16 5 15 4.2 13 Z", SAIL_SHADE.color())
        .fill_svg("M8.6 15.2 L29.4 15.2 C30.3 15.2 30.8 15.9 30.8 16.8 L30.8 19.6 L7.2 19.6 L7.2 16.8 C7.2 15.9 7.7 15.2 8.6 15.2 Z", BAND.color())
        .fill_svg("M6.4 19 L31.6 19 C31.6 22.4 26.4 25 19 25 C11.6 25 6.4 22.4 6.4 19 Z", INK.color())
        .stroke_svg("M10 20.6 C14 22.6 24 22.6 28 20.6", 0.9, LineCap::Round, white(0.28).color())
        .fill_svg("M16.4 10.6 A2.6 2.6 0 1 0 21.6 10.6 A2.6 2.6 0 1 0 16.4 10.6 Z", CREST.color())
        .fill_svg("M18.2 10.6 A0.8 0.8 0 1 0 19.8 10.6 A0.8 0.8 0 1 0 18.2 10.6 Z", white(0.95).color());
    let (tilt, dy) = match mood {
        Mood::Acting => (-0.26, 0.0),
        Mood::Listening => (-0.06, -0.6),
        Mood::Thinking => (0.06, 0.0),
        Mood::Error => (0.14, 1.4),
        _ => (0.0, 0.0),
    };
    let hat = el().key(key).absolute(13.0, 1.0).size(38.0, 25.0).origin(0.5, 0.75).shape(shape).rotate(tilt).offset(0.0, dy).motion(Spring::new(0.35, 0.2));
    if mood == Mood::Done { hat.sequence(once(TIP)) } else { hat }
}

/// The ship's wheel Skipper turns while it acts on the page.
fn helm(key: &str) -> El {
    let spokes = ["M0.6 8 L15.4 8", "M8 0.6 L8 15.4", "M2.8 2.8 L13.2 13.2", "M13.2 2.8 L2.8 13.2"];
    let rim = "M2.8 8 A5.2 5.2 0 1 0 13.2 8 A5.2 5.2 0 1 0 2.8 8 Z";
    let mut shape = Shape::new();
    // An ink outline under the white wheel keeps it readable on the sea and off the sphere.
    for (w, c) in [(2.9, INK.color()), (1.4, SAIL.color())] {
        shape = spokes.iter().fold(shape, |s, d| s.stroke_svg(d, w, LineCap::Round, c)).stroke_svg(rim, w, LineCap::Round, c);
    }
    shape = shape.fill_svg("M5.9 8 A2.1 2.1 0 1 0 10.1 8 A2.1 2.1 0 1 0 5.9 8 Z", INK.color()).fill_svg("M6.6 8 A1.4 1.4 0 1 0 9.4 8 A1.4 1.4 0 1 0 6.6 8 Z", SAIL.color());
    el().key(key).absolute(24.0, 46.0).size(16.0, 16.0).shape(shape).sequence(repeat(STEER))
}

/// A drop of spray beside the hat when something goes wrong.
fn spray(key: &str) -> El {
    el().key(key).absolute(50.0, 20.0).size(4.0, 6.0).shape(Shape::new().fill_svg("M2 0 C3 1.8 4 3 4 4 A2 2 0 0 1 0 4 C0 3 1 1.8 2 0 Z", SPRAY.color())).sequence(Sequence::new(DROP))
}
