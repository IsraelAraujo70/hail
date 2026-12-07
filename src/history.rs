//! The assistant panel's history: past conversations grouped by day and searchable. Open one to
//! read it, continue it (the assistant picks up its requests), or delete it, or clear them all.

use rune::{Align, Color, El, ScrollSpec, TextEdit, Tx, col, el, row, text, text_input};

use crate::i18n::{tr, tr_n};
use crate::memory::{self, Line, Session};
use crate::theme::{Theme, icons, size};
use crate::ui::{Entry, Role, Ui, entry, font, glyph, label};

#[derive(Default)]
pub struct History {
    /// The panel shows the history instead of the conversation.
    pub open: bool,
    pub search: TextEdit,
    /// The past conversation being read.
    pub reading: Option<u64>,
    /// "Clear All" was pressed once and waits for the second press.
    pub clearing: bool,
}

/// A conversation's lines as the panel draws them.
pub fn entries(lines: &[Line]) -> Vec<Entry> {
    lines.iter().enumerate().map(|(i, l)| Entry { id: i as u64 + 1, role: Role::parse(&l.role), text: l.text.clone(), voice: l.voice, steered: false }).collect()
}

impl Ui {
    pub fn show_history(&mut self, open: bool) {
        self.history = History { open, ..History::default() };
    }

    /// The panel starts empty and the next request starts a new conversation.
    pub fn new_conversation(&mut self) {
        self.stop_speaking();
        self.dismiss_resumable();
        self.expanded_groups.clear();
        self.log.clear();
        self.shared.pending_fill.lock().unwrap().take();
        self.shared.memory.lock().unwrap().new_conversation();
        self.show_history(false);
    }

    /// Back to the panel with this conversation in it; your next request goes on from it.
    pub fn continue_session(&mut self, id: u64) {
        let Some(s) = self.shared.memory.lock().unwrap().continue_session(id) else { return };
        self.set_log(entries(&s.lines));
        self.show_history(false);
    }

    pub fn delete_session(&mut self, id: u64) {
        let current = {
            let mut m = self.shared.memory.lock().unwrap();
            let current = m.current == Some(id);
            m.delete_session(id);
            current
        };
        if current {
            self.log.clear();
        }
        self.history.reading = None;
    }

    pub fn clear_sessions(&mut self) {
        self.shared.memory.lock().unwrap().clear_sessions();
        self.log.clear();
        self.history.reading = None;
        self.history.clearing = false;
    }
}

fn small_button(t: &Theme, key: &str, title: &str, primary: bool, f: impl Fn(&mut Ui, &mut Tx) + 'static) -> El {
    el().key(key)
        .role("button")
        .label(title)
        .h(24.0)
        .px(10.0)
        .radius(12.0)
        .center()
        .fill(if primary { t.accent } else { t.hover })
        .hover_brightness(1.06)
        .press(t.press)
        .on_press_tx(f)
        .child(text(title).font(font(size::SMALL, 500.0)).color(if primary { t.on_accent } else { t.text }))
}

fn icon_button(t: &Theme, key: &str, i: &'static rune::Icon, help: &str, f: impl Fn(&mut Ui, &mut Tx) + 'static) -> El {
    el().key(key).role("button").label(help).help(help).size(24.0, 24.0).radius(6.0).center().hover(t.hover).press(t.press).on_press_tx(f).child(glyph(i, 14.0, t.text2))
}

/// The panel's middle while the history is open: the list, or the conversation being read.
pub fn panel(ui: &Ui, t: &Theme) -> El {
    let m = ui.shared.memory.lock().unwrap();
    match ui.history.reading.and_then(|id| m.session(id)) {
        Some(s) => reading(t, s, m.current == Some(s.id)),
        None => list(ui, t, &m.sessions),
    }
}

fn list(ui: &Ui, t: &Theme, sessions: &[Session]) -> El {
    let search = text_input(&ui.history.search, font(size::BODY, 400.0))
        .key("hist-search")
        .label(tr("history.search"))
        .single_line()
        .align_y(Align::Center)
        .w_full()
        .min_w(0.0)
        .h(30.0)
        .px(10.0)
        .radius(8.0)
        .fill(t.field)
        .border(0.5, t.glass_edge)
        .focus_ring(3.0, 0.0, t.accent.alpha(0.4))
        .color(t.text)
        .placeholder(tr("history.search"), t.text3)
        .on_edit(|ui: &mut Ui| &mut ui.history.search);
    let now = memory::now();
    let shown: Vec<&Session> = sessions.iter().filter(|s| s.matches(&ui.history.search.text)).collect();
    let mut items = col().key("hist-list").w_full().gap(2.0).px(10.0).pb(10.0);
    if shown.is_empty() {
        let empty = if sessions.is_empty() { tr("history.empty") } else { tr("settings.passwords.no_match") };
        items = items.child(label(empty, size::SMALL, t.text2).key("hist-empty").wrap().w_full().align(Align::Center).pt(40.0));
    }
    let mut day = String::new();
    for s in shown {
        let d = memory::day_label(s.updated(), now);
        if d != day {
            items = items.child(text(d.clone()).key(format!("hist-day-{}", s.id)).font(font(size::CAPTION, 600.0)).color(t.text2).pt(10.0).pb(2.0).px(4.0));
            day = d;
        }
        let id = s.id;
        let site = s.site();
        let caption = if site.is_empty() { memory::clock(s.updated()) } else { format!("{} · {site}", memory::clock(s.updated())) };
        items = items.child(
            row()
                .key(format!("hist-{id}"))
                .role("button")
                .label(s.title())
                .w_full()
                .px(8.0)
                .py(6.0)
                .gap(6.0)
                .radius(8.0)
                .center_y()
                .hover(t.hover)
                .hover_group()
                .on_press(move |ui: &mut Ui| ui.history.reading = Some(id))
                .child(col().grow(1.0).min_w(0.0).gap(1.0).child(label(s.title(), size::BODY, t.text).truncate()).child(label(caption, size::CAPTION, t.text2).truncate()))
                .child(icon_button(t, &format!("hist-del-{id}"), &icons::TRASH, tr("settings.passwords.delete"), move |ui, _| ui.delete_session(id)).group_opacity(0.0, 1.0)),
        );
    }
    let foot = if sessions.is_empty() {
        row().key("hist-foot")
    } else if ui.history.clearing {
        row()
            .key("hist-foot")
            .w_full()
            .px(14.0)
            .py(8.0)
            .gap(6.0)
            .center_y()
            .child(label(tr_n("history.confirm_clear.one", "history.confirm_clear.other", sessions.len()), size::SMALL, t.text).grow(1.0))
            .child(small_button(t, "hist-clear-no", tr("fill.cancel"), false, |ui, _| ui.history.clearing = false))
            .child(small_button(t, "hist-clear-yes", tr("settings.memory.delete_all"), true, |ui, _| ui.clear_sessions()))
    } else {
        row().key("hist-foot").w_full().px(14.0).py(8.0).center_y().child(el().grow(1.0)).child(small_button(t, "hist-clear", tr("settings.memory.clear_all"), false, |ui, _| ui.history.clearing = true))
    };
    col()
        .key("hist")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(el().key("hist-top").w_full().px(10.0).pt(10.0).pb(4.0).child(search))
        .child(col().key("hist-scroll").grow(1.0).min_h(0.0).w_full().scroll(ScrollSpec::default()).child(items))
        .child(foot.border_sides([0.5, 0.0, 0.0, 0.0], t.sep))
}

fn reading(t: &Theme, s: &Session, current: bool) -> El {
    let id = s.id;
    let when = format!("{}, {}", memory::day_label(s.updated(), memory::now()), memory::clock(s.updated()));
    let bar = row()
        .key("read-bar")
        .w_full()
        .px(8.0)
        .py(6.0)
        .gap(4.0)
        .center_y()
        .border_sides([0.0, 0.0, 0.5, 0.0], t.sep)
        .child(icon_button(t, "read-back", &icons::BACK, tr("history.all"), |ui, _| ui.history.reading = None))
        .child(label(when, size::SMALL, t.text2).grow(1.0).min_w(0.0).truncate())
        .child(icon_button(t, "read-del", &icons::TRASH, tr("settings.passwords.delete"), move |ui, _| ui.delete_session(id)))
        .child(small_button(t, "read-continue", if current { tr("history.back_to_it") } else { tr("history.continue") }, true, move |ui, _| ui.continue_session(id)));
    let mut log = col().key("read-log").w_full().gap(14.0).px(14.0).pt(14.0).pb(6.0);
    for e in entries(&s.lines) {
        log = log.child(entry(t, &e));
    }
    col()
        .key("read")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .child(bar)
        .child(col().key("read-scroll").grow(1.0).min_h(0.0).w_full().scroll(ScrollSpec::default()).child(log))
        .child(label(tr("history.read_note"), size::CAPTION, t.text2).key("read-note").wrap().w_full().px(14.0).py(8.0).fill(Color::TRANSPARENT))
}

/// Sample conversations for the headless scenes, in a store of their own (never your files).
/// Returns the older one.
pub fn demo(ui: &mut Ui) -> u64 {
    crate::ui::demo_tabs(ui);
    ui.prefs.panel = true;
    let mut m = ui.shared.memory.lock().unwrap();
    *m = memory::Store::default();
    m.record("user", "open the History section", true, "en.wikipedia.org");
    m.record("done", "Opened en.wikipedia.org, “History” section", false, "");
    m.record("user", "what is this page about?", true, "en.wikipedia.org");
    m.record("said", "The history of Lisbon, from its Phoenician founding to the 1755 earthquake.", false, "");
    let older = m.current.unwrap_or_default();
    m.new_conversation();
    m.record("user", "title code fan two, issue twelve, grade nine point eight, price twenty five, next", true, "127.0.0.1:8765");
    m.record("done", "Saved Fantastic Four 12", false, "");
    older
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel_with(set: impl FnOnce(&mut Ui)) -> rune::Runtime<Ui> {
        let mut ui = Ui::headless();
        ui.prefs.panel = true;
        set(&mut ui);
        let mut rt = rune::Runtime::new(ui, crate::ui::view, (1320.0, 860.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn two_conversations(ui: &mut Ui) {
        ui.add_log(Role::User, "open hacker news".into(), true);
        ui.add_log(Role::Done, "Opened news.ycombinator.com".into(), false);
        ui.new_conversation();
        ui.add_log(Role::User, "summarize this page".into(), false);
    }

    fn ids(r: &rune::Runtime<Ui>) -> Vec<u64> {
        r.state.shared.memory.lock().unwrap().sessions.iter().map(|s| s.id).collect()
    }

    #[test]
    fn conversations_are_kept_and_listed_by_day_and_found_by_search() {
        let mut r = panel_with(two_conversations);
        let [newest, older] = ids(&r)[..] else { panic!("two conversations") };
        r.click("history");
        r.frame(0.1);
        assert!(r.find(&format!("hist-{newest}")).is_some() && r.find(&format!("hist-{older}")).is_some());
        assert!(r.find(&format!("hist-day-{newest}")).is_some() && r.find(&format!("hist-day-{older}")).is_none(), "one “Today” heading over both");
        r.update(|ui, _| ui.history.search = TextEdit::new("HACKER"));
        r.frame(0.2);
        assert!(r.find(&format!("hist-{older}")).is_some() && r.find(&format!("hist-{newest}")).is_none());
    }

    #[test]
    fn an_old_conversation_opens_to_read_and_continues_with_its_requests() {
        let mut r = panel_with(two_conversations);
        let older = ids(&r)[1];
        r.click("history");
        r.frame(0.1);
        r.click(&format!("hist-{older}"));
        r.frame(0.2);
        assert!(r.find("read-continue").is_some());
        assert_eq!(r.state.log.len(), 1, "reading it leaves the live conversation alone");
        assert_eq!(r.state.shared.memory.lock().unwrap().take_resume(), Some(Vec::new()), "nothing of it goes to the model yet");
        r.click("read-continue");
        r.frame(0.3);
        assert!(!r.state.history.open);
        assert_eq!(r.state.log.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), ["open hacker news", "Opened news.ycombinator.com"]);
        let mut m = r.state.shared.memory.lock().unwrap();
        assert_eq!(m.current, Some(older));
        assert_eq!(m.take_resume().unwrap(), ["- \"open hacker news\" → Opened news.ycombinator.com"]);
    }

    #[test]
    fn a_request_while_reading_goes_to_the_live_conversation() {
        let mut r = panel_with(two_conversations);
        let [newest, older] = ids(&r)[..] else { panic!() };
        r.update(|ui, _| {
            ui.show_history(true);
            ui.history.reading = Some(older);
            ui.add_log(Role::User, "scroll down".into(), false);
        });
        r.frame(0.1);
        assert!(!r.state.history.open);
        let m = r.state.shared.memory.lock().unwrap();
        assert_eq!(m.session(newest).unwrap().lines.len(), 2);
        assert_eq!(m.session(older).unwrap().lines.len(), 2);
    }

    #[test]
    fn deleting_one_or_clearing_all_from_the_panel() {
        let mut r = panel_with(two_conversations);
        let [newest, older] = ids(&r)[..] else { panic!() };
        r.click("history");
        r.frame(0.1);
        r.click(&format!("hist-del-{older}"));
        r.frame(0.2);
        assert_eq!(ids(&r), [newest]);
        assert_eq!(r.state.log.len(), 1, "deleting another conversation keeps this one on screen");
        r.click("hist-clear");
        r.frame(0.3);
        assert_eq!(ids(&r), [newest], "Clear All asks first");
        r.click("hist-clear-yes");
        r.frame(0.4);
        assert!(ids(&r).is_empty() && r.state.log.is_empty());
        assert!(r.find("hist-empty").is_some());
    }

    #[test]
    fn a_skill_question_gets_yes_and_no_buttons() {
        let mut r = panel_with(|ui| {
            ui.shared.memory.lock().unwrap().propose_save(crate::memory::Skill { name: "x".into(), when: "y".into(), site: String::new(), steps: "z".into(), enabled: true }).unwrap();
            ui.add_log(Role::Ask, "Save the skill “x”?".into(), false);
        });
        assert!(r.find("confirm-yes").is_some() && r.find("confirm-no").is_some());
        r.update(|ui, _| ui.new_conversation());
        r.frame(0.1);
        assert!(r.find("confirm-yes").is_none());
    }

    #[test]
    fn history_and_skill_confirmation_are_drawn_in_portuguese() {
        let strings = |r: &rune::Runtime<Ui>| -> Vec<String> {
            r.elements().into_iter().flat_map(|e| e.label.into_iter().chain(e.text)).collect()
        };
        crate::i18n::apply("pt");

        // Skill confirmation buttons in the assistant panel.
        let r = panel_with(|ui| {
            let q = ui.shared.memory.lock().unwrap().propose_save(crate::memory::Skill { name: "x".into(), when: "y".into(), site: String::new(), steps: "z".into(), enabled: true }).unwrap();
            assert!(q.starts_with("Salvar a habilidade “x”?"), "{q}");
            ui.add_log(Role::Ask, q, false);
        });
        let all = strings(&r);
        assert!(all.iter().any(|s| s == "Sim") && all.iter().any(|s| s == "Não"), "{all:?}");
        assert!(!all.iter().any(|s| s == "Yes" || s == "No"), "{all:?}");

        // History list, clear confirmation, reading view and empty state.
        let mut r = panel_with(two_conversations);
        let older = ids(&r)[1];
        r.click("history");
        r.frame(0.1);
        let all = strings(&r);
        for want in ["Buscar conversas", "Hoje", "Limpar Tudo…", "Excluir"] {
            assert!(all.iter().any(|s| s == want), "missing {want:?} in {all:?}");
        }
        r.click("hist-clear");
        r.frame(0.2);
        let all = strings(&r);
        for want in ["Excluir todas as 2 conversas?", "Cancelar", "Excluir Tudo"] {
            assert!(all.iter().any(|s| s == want), "missing {want:?} in {all:?}");
        }
        r.click("hist-clear-no");
        r.frame(0.3);
        r.click(&format!("hist-{older}"));
        r.frame(0.4);
        let all = strings(&r);
        for want in ["Todas as conversas", "Continuar", "Excluir"] {
            assert!(all.iter().any(|s| s == want), "missing {want:?} in {all:?}");
        }
        assert!(all.iter().any(|s| s.contains("Continue para retomar")), "{all:?}");
        r.click("read-back");
        r.frame(0.5);
        r.click("hist-clear");
        r.frame(0.6);
        r.click("hist-clear-yes");
        r.frame(0.7);
        let all = strings(&r);
        assert!(all.iter().any(|s| s.contains("Nenhuma conversa ainda")), "{all:?}");

        crate::i18n::apply("en");
    }
}
