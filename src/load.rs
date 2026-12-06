//! The load line under the address field, as in Safari: it shows the moment a load starts (a
//! click, a typed address, the assistant), fills with WebKit's own estimate of how far the page
//! has got, and fades once the page is done.
//!
//! WebKit's `isLoading` and `estimatedProgress` decide it, not wry's load events: wry reports a
//! load as started only once the first response commits (`didCommitNavigation`), so a click showed
//! nothing until the server answered, and as finished only when it succeeds
//! (`didFinishNavigation`), so a load that failed or was cancelled (no server, a 204, a download)
//! never ended and the old sweeping line ran on as if the connection were bad. The events only
//! tell the line to look.

/// Where the line starts, so a load shows at once (Safari starts about here too).
const FIRST: f64 = 0.1;
/// How long a load the app asked for may go unreported by WebKit before it counts as never
/// started (WebKit refused the URL).
const GRACE: f64 = 1.0;
/// How long after a hint (a link followed, a load event) to look for a load WebKit may start: the
/// link may be a frame's, or be cancelled, and then nothing loads.
const WATCH: f64 = 0.6;
/// How long the full line of a finished load stays before it fades.
const HOLD: f64 = 0.3;

/// What WebKit says about a page: whether it is loading, and how far along it is (0 to 1).
/// `None` when there's no page to ask.
pub type Sample = Option<(bool, f64)>;

/// One tab's load line.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Line {
    load: Option<Load>,
    /// How much of the line shows (0 to 1), while it shows.
    shown: Option<f64>,
    /// When the full line of a finished load fades (frame clock).
    fade_at: Option<f64>,
    /// Until when to look for a load WebKit may have started.
    watch_until: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Load {
    /// When the line first followed this load (frame clock), for the grace period.
    since: Option<f64>,
    /// WebKit has reported this load loading.
    seen: bool,
}

impl Line {
    /// Whether the page is loading.
    pub fn loading(&self) -> bool {
        self.load.is_some()
    }

    /// How much of the line shows (0 to 1), or `None` when it's hidden.
    pub fn shown(&self) -> Option<f64> {
        self.shown
    }

    /// Whether the line needs WebKit's samples and frames: loading, looking, or fading.
    pub fn busy(&self, now: f64) -> bool {
        self.load.is_some() || self.shown.is_some() || self.watch_until > now
    }

    /// The app asked for a load (a typed address, the assistant, a new tab) and WebKit said
    /// `sample` right after: show it at once.
    pub fn start(&mut self, sample: Sample) {
        let idle = self.load.is_none();
        if idle {
            // A new load starts the line over, even mid-fade.
            self.shown = Some(FIRST);
            self.fade_at = None;
        }
        // Over a load still running too, it's a new load: WebKit pausing between the two mustn't
        // end it before the grace period (the assistant would read the old page), and WebKit
        // loading right then may still be the old one. From idle, WebKit loading is this load, so
        // one that finishes before the next frame ends at once, not after the grace period.
        self.load = Some(Load { since: None, seen: idle && matches!(sample, Some((true, _))) });
    }

    /// Something hints a load started or ended (a link followed, wry's load events): look at
    /// WebKit for a moment.
    pub fn watch(&mut self, now: f64) {
        self.watch_until = now + WATCH;
    }

    /// Follows WebKit's `sample` at frame time `now`; returns whether what shows changed (the line,
    /// or whether the page is loading).
    pub fn tick(&mut self, now: f64, sample: Sample) -> bool {
        let before = (self.loading(), self.shown);
        let webkit_loading = matches!(sample, Some((true, _)));
        if self.load.is_none() && webkit_loading && self.watch_until > now {
            self.start(sample);
        }
        if let Some(load) = &mut self.load {
            let since = *load.since.get_or_insert(now);
            match sample {
                Some((true, p)) => {
                    load.seen = true;
                    // The line never runs backwards within a load, nor shows empty.
                    self.shown = Some(p.clamp(FIRST, 1.0).max(self.shown.unwrap_or(0.0)));
                }
                Some((false, _)) if load.seen => {
                    self.load = None;
                    self.shown = Some(1.0);
                    self.fade_at = Some(now + HOLD);
                }
                // Nothing loaded: no full line, as if a page had.
                Some((false, _)) if now - since >= GRACE => {
                    self.load = None;
                    self.shown = None;
                    self.fade_at = None;
                }
                _ => {}
            }
        } else if self.fade_at.is_some_and(|t| now >= t) {
            self.shown = None;
            self.fade_at = None;
        }
        (self.loading(), self.shown) != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOADING: fn(f64) -> Sample = |p| Some((true, p));
    const IDLE: Sample = Some((false, 1.0));

    #[test]
    fn a_load_the_app_asks_for_shows_at_once_and_fills_with_webkit() {
        let mut l = Line::default();
        l.start(LOADING(0.0));
        assert!(l.loading());
        assert_eq!(l.shown(), Some(FIRST));
        assert!(!l.tick(0.0, LOADING(0.05)));
        assert_eq!(l.shown(), Some(FIRST), "the line never shows less than where it starts");
        l.tick(0.1, LOADING(0.5));
        assert_eq!(l.shown(), Some(0.5));
        l.tick(0.2, LOADING(0.3));
        assert_eq!(l.shown(), Some(0.5), "the line never runs backwards");
    }

    #[test]
    fn a_finished_load_shows_full_then_fades() {
        let mut l = Line::default();
        l.start(LOADING(0.0));
        l.tick(0.0, LOADING(0.7));
        assert!(l.tick(0.5, IDLE));
        assert!(!l.loading());
        assert_eq!(l.shown(), Some(1.0));
        assert!(!l.tick(0.5 + HOLD / 2.0, IDLE), "the full line holds for a moment");
        assert!(l.tick(0.5 + HOLD, IDLE));
        assert_eq!(l.shown(), None);
        assert!(!l.busy(1.0));
    }

    #[test]
    fn a_load_that_fails_or_is_cancelled_ends_too() {
        // wry never reports these (no didFinishNavigation): WebKit just stops loading.
        let mut l = Line::default();
        l.start(LOADING(0.0));
        l.tick(0.0, LOADING(0.1));
        l.tick(0.3, IDLE);
        assert!(!l.loading());
    }

    #[test]
    fn a_load_webkit_never_reports_ends_after_the_grace_period() {
        let mut l = Line::default();
        l.start(IDLE);
        l.tick(5.0, IDLE);
        assert!(l.loading(), "WebKit may not have started the load yet");
        l.tick(5.0 + GRACE / 2.0, IDLE);
        assert!(l.loading());
        l.tick(5.0 + GRACE, IDLE);
        assert!(!l.loading());
        assert_eq!(l.shown(), None, "no full line for a load that never happened");
    }

    #[test]
    fn a_load_that_finishes_before_the_next_frame_ends_at_once() {
        // The start page, about:blank, a cached page: done before the first poll.
        let mut l = Line::default();
        l.start(LOADING(0.0));
        assert!(l.tick(0.0, IDLE));
        assert!(!l.loading());
    }

    #[test]
    fn a_load_asked_for_over_a_running_one_gets_its_own_grace_period() {
        let mut l = Line::default();
        l.start(LOADING(0.0));
        l.tick(0.0, LOADING(0.6));
        // WebKit still loading right after the new request may be the old load.
        l.start(LOADING(0.6));
        l.tick(0.1, IDLE);
        assert!(l.loading(), "WebKit may not have started the new load yet");
        assert_eq!(l.shown(), Some(0.6), "the line doesn't jump back");
        l.tick(0.2, LOADING(0.2));
        l.tick(0.3, IDLE);
        assert!(!l.loading());
    }

    #[test]
    fn a_followed_link_shows_as_soon_as_webkit_loads_it() {
        let mut l = Line::default();
        l.watch(1.0);
        assert!(l.busy(1.0));
        assert!(!l.tick(1.1, IDLE), "nothing loads yet");
        assert!(l.tick(1.2, LOADING(0.1)));
        assert!(l.loading());
        assert_eq!(l.shown(), Some(FIRST));
    }

    #[test]
    fn a_hint_with_no_load_shows_nothing() {
        // A frame's link, or one the site cancelled: the page itself never loads.
        let mut l = Line::default();
        l.watch(1.0);
        for i in 0..20 {
            assert!(!l.tick(1.0 + i as f64 * 0.05, IDLE));
        }
        assert!(!l.busy(1.0 + WATCH));
        assert_eq!(l.shown(), None);
    }

    #[test]
    fn a_load_event_for_a_page_already_done_shows_nothing() {
        // wry's events arrive after the fact: a page that committed and finished between two
        // frames must not flash a line.
        let mut l = Line::default();
        l.watch(2.0);
        assert!(!l.tick(2.0, IDLE));
        assert_eq!(l.shown(), None);
    }

    #[test]
    fn a_new_load_during_the_fade_starts_the_line_over() {
        let mut l = Line::default();
        l.start(LOADING(0.0));
        l.tick(0.0, LOADING(0.9));
        l.tick(0.1, IDLE);
        l.start(LOADING(0.0));
        assert!(l.loading());
        assert_eq!(l.shown(), Some(FIRST));
        l.tick(0.1 + HOLD, LOADING(0.2));
        assert_eq!(l.shown(), Some(0.2), "the old fade doesn't hide the new load");
    }

    #[test]
    fn with_no_page_to_ask_the_line_keeps_what_it_knows() {
        let mut l = Line::default();
        l.start(LOADING(0.0));
        assert!(!l.tick(0.0, None));
        assert!(!l.tick(10.0, None));
        assert!(l.loading());
    }
}
