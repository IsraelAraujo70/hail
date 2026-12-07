//! Self-tests proving `rune-bombadil` actually catches real UI bugs (input overflow, missing
//! scroll bottom padding, split-resize jitter, temporal liveness failures) and shrinks failing
//! action traces to minimal reproducible counterexamples.

use rune::tok::TextStyle;
use rune::{Align, Anim, Color, Cx, Drag, El, Phase, ScrollSpec, TextEdit, Tx, col, el, row, text, text_input};
use rune_bombadil::{AutoConfig, Bombadil, Property, invariants};

#[derive(Default)]
struct OverflowApp {
    edit: TextEdit,
    allow_shrink: bool,
}

fn overflow_view(s: &OverflowApp, _: &mut Cx<OverflowApp>) -> El {
    let mut input = text_input(&s.edit, TextStyle::new(14.0, 400.0))
        .key("url")
        .label("URL")
        .single_line()
        .align_y(Align::Center)
        .grow(1.0)
        .h_full()
        .on_edit(|s: &mut OverflowApp| &mut s.edit);
    if s.allow_shrink {
        input = input.min_w(0.0);
    }
    col()
        .key("root")
        .w_full()
        .h_full()
        .padding(16.0)
        .child(
            row()
                .key("addr")
                .w(240.0)
                .h(34.0)
                .px(8.0)
                .center_y()
                .child(input),
        )
}

#[test]
fn catches_single_line_input_overflow_and_shrinks_trace() {
    let cfg = AutoConfig {
        viewport_bounds: None,
        flip_theme: false,
        explore_context_menus: false,
        ..Default::default()
    };

    // Broken view (missing `.min_w(0.0)`): Bombadil must find a counterexample and shrink it.
    let err = Bombadil::new(|| OverflowApp { edit: TextEdit::new(""), allow_shrink: false }, overflow_view)
        .viewport(400.0, 200.0)
        .seeds(3)
        .steps(20)
        .auto_config(cfg.clone())
        .property(invariants::text_inputs_in_parent_bounds(0.5))
        .run()
        .expect_err("broken single-line input without min_w(0.0) must fail");
    assert_eq!(err.violation.property, "text_inputs_in_parent_bounds");
    assert!(
        err.shrunk_trace.len() <= 3,
        "shrinker should reduce counterexample to click + type (got {} steps): {err}",
        err.shrunk_trace.len()
    );

    // Fixed view (with `.min_w(0.0)`): same exploration passes cleanly.
    Bombadil::new(|| OverflowApp { edit: TextEdit::new(""), allow_shrink: true }, overflow_view)
        .viewport(400.0, 200.0)
        .seeds(3)
        .steps(20)
        .auto_config(cfg)
        .property(invariants::text_inputs_in_parent_bounds(0.5))
        .assert_holds();
}

struct SplitApp {
    panel_w: f32,
    jitter_bug: bool,
}

fn split_view(s: &SplitApp, _: &mut Cx<SplitApp>) -> El {
    let sheet = el().key("p-sheet").w_full().h_full().fill(Color::WHITE.alpha(0.1));
    let mut panel = col().key("panel").w(s.panel_w).h_full().child(if s.jitter_bug { sheet } else { sheet.frame_motion(Anim::INSTANT) });
    if !s.jitter_bug {
        panel = panel.frame_motion(Anim::INSTANT);
    }
    let edge = el()
        .key("p-edge")
        .role("separator")
        .w(8.0)
        .h_full()
        .on_drag(|s: &mut SplitApp, d: &mut Drag, tx: &mut Tx| {
            if !s.jitter_bug {
                tx.instant();
            }
            match d.phase {
                Phase::Down => d.data = s.panel_w,
                Phase::Move => {
                    let target = (d.data - d.dx).clamp(120.0, 360.0);
                    // Buggy variant skips snapping and lets Rune's spring interpolate mid-drag.
                    s.panel_w = if s.jitter_bug { target } else { target.round() };
                }
                Phase::Up => {}
            }
        });
    row()
        .key("root")
        .w_full()
        .h_full()
        .child(el().key("content").grow(1.0).min_w(0.0).h_full())
        .child(edge)
        .child(panel)
}

#[test]
fn catches_split_resize_jitter_and_passes_when_instant_and_snapped() {
    let cfg = AutoConfig {
        viewport_bounds: None,
        flip_theme: false,
        explore_context_menus: false,
        ..Default::default()
    };

    let err = Bombadil::new(|| SplitApp { panel_w: 220.0, jitter_bug: true }, split_view)
        .viewport(700.0, 400.0)
        .seeds(3)
        .steps(15)
        .auto_config(cfg.clone())
        .watch_drag_jitter("p-edge", "p-sheet", -1.0)
        .run()
        .expect_err("spring-interpolated drag without snapping must fail jitter watch");
    assert_eq!(err.violation.property, "drag_jitter(p-sheet)");

    Bombadil::new(|| SplitApp { panel_w: 220.0, jitter_bug: false }, split_view)
        .viewport(700.0, 400.0)
        .seeds(3)
        .steps(15)
        .auto_config(cfg)
        .watch_drag_jitter("p-edge", "p-sheet", -1.0)
        .assert_holds();
}

struct ScrollApp {
    pad_inside: bool,
}

fn scroll_view(s: &ScrollApp, _: &mut Cx<ScrollApp>) -> El {
    let body = col().key("pane-body-demo").w_full().h(400.0).child(text("content"));
    let inner = if s.pad_inside {
        col().key("pane-inner").w_full().pb(24.0).child(body)
    } else {
        col().key("pane-inner").w_full().child(body)
    };
    let mut scroller = col().key("pane").w_full().max_h(200.0).scroll(ScrollSpec::default());
    if !s.pad_inside {
        scroller = scroller.pb(24.0);
    }
    scroller.child(inner)
}

#[test]
fn catches_missing_scroll_bottom_padding() {
    let cfg = AutoConfig {
        viewport_bounds: None,
        flip_theme: false,
        explore_context_menus: false,
        ..Default::default()
    };

    let err = Bombadil::new(|| ScrollApp { pad_inside: false }, scroll_view)
        .viewport(400.0, 200.0)
        .seed(1)
        .steps(3)
        .auto_config(cfg.clone())
        .property(invariants::scroll_bottom_padding("pane-inner", "pane-body-", 23.5))
        .run()
        .expect_err("padding on scroll viewport instead of inner wrapper must fail");
    assert!(err.violation.property.starts_with("scroll_bottom_padding"));

    let err_viewport = Bombadil::new(|| ScrollApp { pad_inside: false }, scroll_view)
        .viewport(400.0, 200.0)
        .seed(1)
        .steps(3)
        .auto_config(cfg.clone())
        .property(invariants::no_bottom_padding_on_scroller("pane"))
        .run()
        .expect_err("bottom padding directly on .scroll() viewport must fail");
    assert_eq!(err_viewport.violation.property, "no_bottom_padding_on_scroller(pane)");

    Bombadil::new(|| ScrollApp { pad_inside: true }, scroll_view)
        .viewport(400.0, 200.0)
        .seed(1)
        .steps(3)
        .auto_config(cfg)
        .property(invariants::scroll_bottom_padding("pane-inner", "pane-body-", 23.5))
        .property(invariants::no_bottom_padding_on_scroller("pane"))
        .assert_holds();
}

#[derive(Default)]
struct CounterApp {
    n: usize,
}

fn counter_view(s: &CounterApp, _: &mut Cx<CounterApp>) -> El {
    row()
        .key("root")
        .w_full()
        .h_full()
        .child(
            el().key("inc")
                .role("button")
                .size(80.0, 30.0)
                .on_press(|s: &mut CounterApp| s.n += 1)
                .child(text(format!("{}", s.n))),
        )
}

#[test]
fn ltl_eventually_and_leads_to_detect_liveness_violations() {
    let cfg = AutoConfig {
        viewport_bounds: None,
        flip_theme: false,
        explore_context_menus: false,
        ..Default::default()
    };

    // Eventually holds when the button is clicked autonomously.
    Bombadil::new(CounterApp::default, counter_view)
        .viewport(200.0, 100.0)
        .seed(1)
        .steps(10)
        .auto_config(cfg.clone())
        .property(Property::eventually("counter_advances", |s: &CounterApp, _| s.n >= 2))
        .assert_holds();

    // Unreachable eventually fails cleanly at end of trace.
    let err = Bombadil::new(CounterApp::default, counter_view)
        .viewport(200.0, 100.0)
        .seed(1)
        .steps(5)
        .auto_config(cfg)
        .property(Property::eventually("unreachable_100", |s: &CounterApp, _| s.n >= 100))
        .run()
        .expect_err("unreachable liveness property must fail");
    assert_eq!(err.violation.property, "unreachable_100");
}
