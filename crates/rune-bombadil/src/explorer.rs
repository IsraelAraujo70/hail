//! Autonomous Bombadil exploration loop, frame-by-frame drag jitter detector, and
//! deterministic delta-debugging trace shrinker.

use std::collections::BTreeSet;
use std::fmt;

use rune::{Cx, El, Env, Runtime};

use crate::action::{AutoConfig, CustomAction, DragTrace, Step, choose_step, execute_step};
use crate::ltl::{Monitor, Property, Violation};
use crate::rng::Rng;
use crate::snapshot::Snapshot;

/// A watched drag-jitter invariant: when `separator_key` is dragged horizontally, `watched_key`'s
/// width must move monotonically (never oscillating backward mid-drag) and stay snapped to whole
/// logical points.
#[derive(Clone, Debug)]
pub struct JitterWatch {
    pub separator_key: String,
    pub watched_key: String,
    /// `+1.0` if dragging right increases `watched_key`'s width (left sidebar);
    /// `-1.0` if dragging left increases `watched_key`'s width (right panel).
    pub direction: f32,
    pub snap_eps: f32,
}

/// Summary of a passing Bombadil run across all seeds.
#[derive(Clone, Debug)]
pub struct RunReport {
    pub seeds_run: usize,
    pub total_steps: usize,
    pub unique_actions: usize,
}

/// Counterexample produced when a property fails, including the shrunk minimal trace.
#[derive(Clone, Debug)]
pub struct FailureReport {
    pub seed: u64,
    pub violation: Violation,
    pub original_len: usize,
    pub shrunk_trace: Vec<Step>,
}

impl fmt::Display for FailureReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Bombadil counterexample (seed = {}):", self.seed)?;
        writeln!(f, "  {}", self.violation)?;
        writeln!(
            f,
            "  Minimal trace ({} step(s), shrunk from {}):",
            self.shrunk_trace.len(),
            self.original_len
        )?;
        for (i, step) in self.shrunk_trace.iter().enumerate() {
            writeln!(f, "    {:>2}. {step}", i + 1)?;
        }
        writeln!(f, "  Replay with: BOMBADIL_SEED={}", self.seed)
    }
}

/// Autonomous property-based UI explorer for any `rune::Runtime<S>` application.
pub struct Bombadil<S: 'static> {
    init: Box<dyn Fn() -> S>,
    view: fn(&S, &mut Cx<S>) -> El,
    viewport: (f32, f32),
    scale: f32,
    dark: bool,
    seeds: Vec<u64>,
    steps_per_seed: usize,
    auto: AutoConfig,
    properties: Vec<Property<S>>,
    custom_actions: Vec<CustomAction<S>>,
    jitter_watches: Vec<JitterWatch>,
    shrink_enabled: bool,
}

impl<S: 'static> Bombadil<S> {
    pub fn new(init: impl Fn() -> S + 'static, view: fn(&S, &mut Cx<S>) -> El) -> Self {
        Self {
            init: Box::new(init),
            view,
            viewport: (1280.0, 800.0),
            scale: 1.0,
            dark: true,
            seeds: (1..=8).collect(),
            steps_per_seed: 45,
            auto: AutoConfig::default(),
            properties: Vec::new(),
            custom_actions: Vec::new(),
            jitter_watches: Vec::new(),
            shrink_enabled: true,
        }
    }

    pub fn viewport(mut self, w: f32, h: f32) -> Self {
        self.viewport = (w, h);
        self
    }

    pub fn seeds(mut self, count: usize) -> Self {
        self.seeds = (1..=count.max(1) as u64).collect();
        self
    }

    pub fn seed(mut self, seed: u64) -> Self {
        self.seeds = vec![seed];
        self
    }

    pub fn steps(mut self, steps: usize) -> Self {
        self.steps_per_seed = steps;
        self
    }

    pub fn auto_config(mut self, cfg: AutoConfig) -> Self {
        self.auto = cfg;
        self
    }

    pub fn property(mut self, prop: Property<S>) -> Self {
        self.properties.push(prop);
        self
    }

    pub fn properties(mut self, props: impl IntoIterator<Item = Property<S>>) -> Self {
        self.properties.extend(props);
        self
    }

    pub fn action(
        mut self,
        name: impl Into<String>,
        guard: impl Fn(&S, &Snapshot) -> bool + 'static,
        run: impl Fn(&mut Runtime<S>) + 'static,
    ) -> Self {
        self.custom_actions.push(CustomAction {
            name: name.into(),
            guard: Box::new(guard),
            run: Box::new(run),
        });
        self
    }

    /// Watches a split separator drag for frame-by-frame width jitter or subpixel wobble.
    pub fn watch_drag_jitter(
        mut self,
        separator_key: impl Into<String>,
        watched_key: impl Into<String>,
        direction: f32,
    ) -> Self {
        self.jitter_watches.push(JitterWatch {
            separator_key: separator_key.into(),
            watched_key: watched_key.into(),
            direction,
            snap_eps: 0.05,
        });
        self
    }

    /// Reads optional `BOMBADIL_SEED`, `BOMBADIL_SEEDS`, and `BOMBADIL_STEPS` env vars so tests
    /// can be replayed or scaled up from the CLI without editing code.
    pub fn with_env_overrides(mut self) -> Self {
        if let Ok(s) = std::env::var("BOMBADIL_SEED")
            && let Ok(seed) = s.parse::<u64>()
        {
            self.seeds = vec![seed];
        } else if let Ok(s) = std::env::var("BOMBADIL_SEEDS")
            && let Ok(n) = s.parse::<usize>()
        {
            self.seeds = (1..=n.max(1) as u64).collect();
        }
        if let Ok(s) = std::env::var("BOMBADIL_STEPS")
            && let Ok(steps) = s.parse::<usize>()
        {
            self.steps_per_seed = steps;
        }
        self
    }

    /// Runs autonomous exploration across all configured seeds and shrinks any failing trace.
    pub fn run(&self) -> Result<RunReport, FailureReport> {
        let mut total_steps = 0usize;
        let mut seen_kinds = BTreeSet::new();

        for &seed in &self.seeds {
            let mut rng = Rng::new(seed);
            let mut rt = self.fresh_runtime();
            let mut monitor = Monitor::new(&self.properties);
            let mut snap = Snapshot::capture(&rt, 0);
            if let Some(v) = monitor.observe(None, &rt.state, &snap) {
                return Err(FailureReport { seed, violation: v, original_len: 0, shrunk_trace: Vec::new() });
            }

            let mut trace: Vec<Step> = Vec::with_capacity(self.steps_per_seed);
            for step_idx in 1..=self.steps_per_seed {
                let Some(step) = choose_step(&mut rng, &rt.state, &snap, &self.auto, &self.custom_actions) else {
                    break;
                };
                seen_kinds.insert(step_label(&step));
                let prev = snap;
                let drag_trace = execute_step(&mut rt, &step, &prev, &self.custom_actions, step_idx);
                trace.push(step.clone());
                total_steps += 1;

                if let Some(dt) = drag_trace
                    && let Some(v) = self.check_drag_jitter(&dt, step_idx)
                {
                    return Err(self.build_failure(seed, v, trace));
                }

                snap = Snapshot::capture(&rt, step_idx);
                if let Some(v) = monitor.observe(Some((&prev, &step)), &rt.state, &snap) {
                    return Err(self.build_failure(seed, v, trace));
                }
            }

            if let Some(v) = monitor.finish(trace.len()) {
                return Err(self.build_failure(seed, v, trace));
            }
        }

        Ok(RunReport { seeds_run: self.seeds.len(), total_steps, unique_actions: seen_kinds.len() })
    }

    /// Runs Bombadil and panics with a formatted counterexample if any property fails.
    pub fn assert_holds(&self) -> RunReport {
        match self.run() {
            Ok(report) => report,
            Err(failure) => panic!("\n{failure}"),
        }
    }

    /// Replays a fixed sequence of `steps` from a fresh runtime and returns the first violation.
    pub fn replay(&self, steps: &[Step]) -> Option<Violation> {
        let mut rt = self.fresh_runtime();
        let mut monitor = Monitor::new(&self.properties);
        let mut snap = Snapshot::capture(&rt, 0);
        if let Some(v) = monitor.observe(None, &rt.state, &snap) {
            return Some(v);
        }
        for (i, step) in steps.iter().enumerate() {
            let step_idx = i + 1;
            let prev = snap;
            let drag_trace = execute_step(&mut rt, step, &prev, &self.custom_actions, step_idx);
            if let Some(dt) = drag_trace
                && let Some(v) = self.check_drag_jitter(&dt, step_idx)
            {
                return Some(v);
            }
            snap = Snapshot::capture(&rt, step_idx);
            if let Some(v) = monitor.observe(Some((&prev, step)), &rt.state, &snap) {
                return Some(v);
            }
        }
        monitor.finish(steps.len())
    }

    fn fresh_runtime(&self) -> Runtime<S> {
        let state = (self.init)();
        let mut rt = Runtime::new(state, self.view, self.viewport, Env::new(self.dark, self.scale));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt
    }

    fn check_drag_jitter(&self, trace: &DragTrace, step_idx: usize) -> Option<Violation> {
        for w in self.jitter_watches.iter().filter(|w| w.separator_key == trace.key) {
            let expected_sign = (trace.dx * w.direction).signum();
            if expected_sign == 0.0 {
                continue;
            }
            let widths: Vec<f32> = trace.frames.iter().filter_map(|s| s.rect(&w.watched_key).map(|r| r[2])).collect();
            if widths.len() < 2 {
                continue;
            }
            for (fi, &width) in widths.iter().enumerate() {
                if (width - width.round()).abs() > w.snap_eps {
                    return Some(Violation {
                        property: format!("drag_jitter({})", w.watched_key),
                        step: step_idx,
                        detail: format!(
                            "non-integer width {width:.4} on frame {fi} while dragging `{}` (dx={:.1})",
                            trace.key, trace.dx
                        ),
                    });
                }
            }
            for pair in widths.windows(2) {
                let delta = pair[1] - pair[0];
                // Allow zero movement (clamped at min/max), but reject backward oscillation > 0.5pt.
                if delta * expected_sign < -0.5 {
                    return Some(Violation {
                        property: format!("drag_jitter({})", w.watched_key),
                        step: step_idx,
                        detail: format!(
                            "width jittered backward from {:.2} to {:.2} while dragging `{}` (dx={:.1}); trace={widths:?}",
                            pair[0], pair[1], trace.key, trace.dx
                        ),
                    });
                }
            }
        }
        None
    }

    fn build_failure(&self, seed: u64, violation: Violation, trace: Vec<Step>) -> FailureReport {
        let original_len = trace.len();
        if !self.shrink_enabled || trace.len() <= 1 {
            return FailureReport { seed, violation, original_len, shrunk_trace: trace };
        }
        let target_prop = violation.property.clone();
        let (shrunk_trace, shrunk_violation) = self.shrink_trace(trace, violation, &target_prop);
        FailureReport { seed, violation: shrunk_violation, original_len, shrunk_trace }
    }

    /// Delta-debugging shrinker: repeatedly removes chunks and single steps while preserving a
    /// violation of `target_prop`.
    fn shrink_trace(&self, mut best: Vec<Step>, mut best_v: Violation, target_prop: &str) -> (Vec<Step>, Violation) {
        // First try coarse prefix/chunk removals for speed on long traces.
        let mut chunk = best.len() / 2;
        while chunk >= 1 {
            let mut i = 0;
            let mut improved = false;
            while i < best.len() {
                let end = (i + chunk).min(best.len());
                let mut candidate = Vec::with_capacity(best.len() - (end - i));
                candidate.extend_from_slice(&best[..i]);
                candidate.extend_from_slice(&best[end..]);
                if let Some(v) = self.replay(&candidate)
                    && v.property == target_prop
                {
                    best = candidate;
                    best_v = v;
                    improved = true;
                    continue;
                }
                i += chunk;
            }
            if !improved {
                chunk /= 2;
            }
        }
        (best, best_v)
    }
}

fn step_label(step: &Step) -> String {
    match step {
        Step::Click { target } => format!("click:{target}"),
        Step::SecondaryClick { target } => format!("rclick:{target}"),
        Step::DoubleClick { target } => format!("dblclick:{target}"),
        Step::ResolvePopup { item_id } => format!("popup:{}", item_id.as_deref().unwrap_or("dismiss")),
        Step::DragHorizontal { key, .. } => format!("drag:{key}"),
        Step::TypeText { .. } => "type".into(),
        Step::PressKey { key } => format!("key:{key:?}"),
        Step::Wheel { target, .. } => format!("wheel:{target}"),
        Step::ResizeViewport { .. } => "resize".into(),
        Step::SetDarkMode { dark } => format!("dark:{dark}"),
        Step::Custom { name, .. } => format!("custom:{name}"),
    }
}
