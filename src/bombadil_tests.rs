//! Autonomous Bombadil property-based UI exploration over Hail's real Rune views
//! (both the main browser window and all 10 Settings panes).
//!
//! Run easily via `./scripts/bombadil.sh` (or `--stress`, `--seed <n>`, `--main`, `--settings`).

use rune_bombadil::{AutoConfig, Bombadil, Property, invariants};
use serde_json::json;

use crate::groups;
use crate::settings::{self, Pane, SavedLogin};
use crate::ui::{self, Ui};
use crate::{DOWNLOADS, HISTORY};

fn seed_main_ui() -> Ui {
    crate::i18n::apply("en");
    let mut ui = Ui::headless();
    ui.allow_headless_tabs = true;
    ui::demo_groups(&mut ui);
    ui.prefs.layout = "side".into();
    ui.prefs.sidebar = true;
    ui.prefs.panel = true;
    *ui.shared.config.lock().unwrap() = ui.prefs.clone();
    ui
}

#[test]
fn bombadil_explores_hail_main_window() {
    let mut cfg = AutoConfig::default();
    // Avoid spawning background audio/settings windows or external links in headless exploration.
    cfg.ignore_keys = vec![
        "settings".into(),
        "gear".into(),
        "composer-model".into(),
        "mic".into(),
        "pmic".into(),
        "send".into(),
        "back".into(),
        "forward".into(),
        "reload".into(),
    ];
    cfg.viewport_bounds = Some(((760.0, 1440.0), (540.0, 900.0)));

    let report = Bombadil::new(seed_main_ui, ui::view)
        .viewport(1280.0, 820.0)
        .seeds(8)
        .steps(50)
        .with_env_overrides()
        .auto_config(cfg)
        .action(
            "switch_layout",
            |_, _| true,
            |rt| {
                let next = if rt.state.prefs.layout == "side" { "top" } else { "side" };
                rt.update(|ui, tx| ui.set_pref("layout", json!(next), tx));
            },
        )
        .action(
            "toggle_sidebar",
            |_, _| true,
            |rt| rt.update(|ui, tx| ui.toggle_sidebar(tx)),
        )
        .action(
            "toggle_panel",
            |_, _| true,
            |rt| rt.update(|ui, tx| ui.toggle_panel(tx)),
        )
        .action(
            "focus_address",
            |ui, _| !ui.addr_focus,
            |rt| rt.update(|ui, tx| ui.focus_address(tx)),
        )
        .action(
            "open_web_tab",
            |ui, _| ui.tabs.len() < 12,
            |rt| {
                let n = rt.state.tabs.len();
                let url = format!("https://site-{n}.example.com/path/with/query?id={n}");
                rt.update(|ui, tx| ui.open_tab(Some(url), false, tx));
            },
        )
        .action(
            "open_history",
            |_, _| true,
            |rt| rt.update(|ui, tx| ui.open_internal(HISTORY, tx)),
        )
        .action(
            "open_downloads",
            |_, _| true,
            |rt| rt.update(|ui, tx| ui.open_internal(DOWNLOADS, tx)),
        )
        .action(
            "toggle_download_inflight",
            |_, _| true,
            |rt| {
                let active = rt.state.shared.downloads.lock().unwrap().active();
                if active == 0 {
                    rt.update(|ui, tx| ui.download_started("https://example.com/archive.zip".into(), "/tmp/archive.zip".into(), tx));
                } else {
                    rt.update(|ui, tx| ui.download_finished("https://example.com/archive.zip".into(), true, tx));
                }
            },
        )
        .action(
            "cross_origin_page_load",
            |ui, _| !ui.tabs.is_empty(),
            |rt| {
                let id = rt.state.active_id();
                rt.update(|ui, tx| ui.page_load(id, "https://x.com/home".into(), false, tx));
            },
        )
        .action(
            "pulse_load_line",
            |ui, _| !ui.tabs.is_empty(),
            |rt| {
                let active = rt.state.active;
                if let Some(t) = rt.state.tabs.get_mut(active) {
                    t.line.start(Some((true, 0.45)));
                }
            },
        )
        .watch_drag_jitter("sb-edge", "sheet", 1.0)
        .watch_drag_jitter("p-edge", "p-sheet", -1.0)
        .property(invariants::no_window_overflow(0.5))
        .property(invariants::text_inputs_in_parent_bounds(0.5))
        .property(invariants::caret_in_input_bounds(2.0))
        .property(invariants::contained_within("addr_children_in_bounds", "addr", |_| true, 0.5))
        .property(invariants::contained_within("toolbar_in_bounds", "toolbar", |_| true, 0.5))
        .property(invariants::no_overlap("sheet", "content", 0.5))
        .property(invariants::no_overlap("content", "p-sheet", 0.5))
        .property(invariants::no_overlap("sheet", "p-sheet", 0.5))
        .property(invariants::min_width("content", 180.0))
        .property(invariants::snapped_to_points("sheet", 0.05))
        .property(invariants::snapped_to_points("p-sheet", 0.05))
        .property(Property::always("active_tab_in_bounds", |ui: &Ui, _| {
            if ui.tabs.is_empty() || ui.active >= ui.tabs.len() {
                Err(format!("active={} out of bounds for {} tabs", ui.active, ui.tabs.len()))
            } else {
                Ok(())
            }
        }))
        .property(Property::always("pins_never_belong_to_a_group", |ui: &Ui, _| {
            if let Some(t) = ui.tabs.iter().find(|t| t.pinned && t.group.is_some()) {
                Err(format!("pinned tab {} belongs to group {:?}", t.id, t.group))
            } else {
                Ok(())
            }
        }))
        .property(Property::always("grouped_tabs_have_matching_open_group", |ui: &Ui, _| {
            for t in ui.tabs.iter().filter(|t| !t.pinned) {
                if let Some(gname) = t.group.as_deref() {
                    let pid = ui.persona(&t.persona).id.as_str();
                    let found = ui.groups.iter().any(|g| g.open && g.persona == pid && groups::same_name(&g.name, gname));
                    if !found {
                        return Err(format!("tab {} references group {:?} in persona {pid}, but no open group matches", t.id, gname));
                    }
                }
            }
            Ok(())
        }))
        .property(Property::always("internal_pages_unique_per_persona", |ui: &Ui, _| {
            for page in [HISTORY, DOWNLOADS] {
                for p in &ui.prefs.personas {
                    let count = ui.tabs.iter().filter(|t| t.persona == p.id && t.url.starts_with(page)).count();
                    if count > 1 {
                        return Err(format!("persona {} has {count} open tabs for {page}", p.id));
                    }
                }
            }
            Ok(())
        }))
        .assert_holds();

    assert!(report.total_steps > 0);
}

fn seed_settings_ui() -> Ui {
    crate::i18n::apply("en");
    let mut ui = Ui::headless();
    ui.allow_headless_tabs = true;
    ui::demo_personas(&mut ui);
    *ui.shared.config.lock().unwrap() = ui.prefs.clone();
    ui.settings.pane = Pane::Passwords;
    ui.settings.logins = Some(
        (0..15)
            .map(|i| SavedLogin {
                origin: format!("https://service-{i:02}.example.com"),
                username: format!("very.long.user.name.{i}@subdomain.example.com"),
                persona: ui.prefs.personas[i % 2].id.clone(),
            })
            .collect(),
    );
    ui
}

#[test]
fn bombadil_explores_hail_settings_window() {
    let mut cfg = AutoConfig::default();
    // Settings window is fixed-width (700pt) with fit_content_height; keep viewport realistic and
    // avoid external subprocess/file-picker buttons in headless tests.
    cfg.viewport_bounds = None;
    cfg.explore_context_menus = false;
    cfg.ignore_keys = vec![
        "bw-choose".into(),
        "bw-connect".into(),
        "import-go".into(),
        "up-check".into(),
        "up-install".into(),
        "rec".into(),
    ];
    cfg.ignore_prefixes = vec!["local-download-".into(), "local-test-".into(), "local-delete-".into(), "bw-".into()];

    let all_panes = [
        Pane::General,
        Pane::Appearance,
        Pane::Voice,
        Pane::Assistant,
        Pane::Memory,
        Pane::Personas,
        Pane::Passwords,
        Pane::Websites,
        Pane::Import,
        Pane::Updates,
    ];

    let mut b = Bombadil::new(seed_settings_ui, settings::view)
        .viewport(700.0, 720.0)
        .seeds(6)
        .steps(45)
        .with_env_overrides()
        .auto_config(cfg)
        .property(invariants::no_window_overflow(1.0))
        .property(invariants::no_bottom_padding_on_scroller("pane"))
        .property(invariants::scroll_bottom_padding("pane-inner", "pane-body-", 23.5))
        .property(invariants::text_inputs_in_parent_bounds(0.5))
        .property(invariants::caret_in_input_bounds(2.0))
        .property(invariants::contained_within("settings_controls_in_pane", "pane-inner", |e| !e.clips, 1.0))
        .property(Property::always("personas_never_empty", |ui: &Ui, _| {
            if ui.prefs.personas.is_empty() {
                Err("last persona was deleted".into())
            } else {
                Ok(())
            }
        }));

    for pane in all_panes {
        b = b.action(
            format!("pane:{pane:?}"),
            move |ui: &Ui, _| ui.settings.pane != pane,
            move |rt| rt.state.settings.pane = pane,
        );
    }

    let report = b.assert_holds();
    assert!(report.total_steps > 0);
}
