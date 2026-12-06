//! What a password fill does with the accounts saved for a page: fill the tab's own, ask which one,
//! or say that only another persona has one. Nothing crosses personas here; crossing takes the
//! user's explicit choice — clicking in the key button's menu or assistant panel, or confirming
//! aloud ("yes, fill here"). And what a fill reports: always the account, the persona and the
//! source, never the password.

use crate::i18n::tr_with;
use crate::vault::Account;

#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    /// The tab's persona has exactly this account (or the one asked for by name).
    Fill(Account),
    /// The tab's persona has several and none was named (or the short name matched several).
    Choose(Vec<Account>),
    /// The tab's persona has none; these other personas' accounts are saved for the site.
    Elsewhere(Vec<Account>),
    /// Nothing saved for the site, or no account by the name asked for.
    Nothing,
}

/// Decides a fill in a tab of `persona`. `username` (the assistant naming an account, either its
/// full username or its unique local part before `@` so "sign in as ana" matches `ana@acme.com`)
/// only picks among `persona`'s own accounts.
pub fn plan(accounts: &[Account], persona: &str, username: Option<&str>) -> Plan {
    let own: Vec<Account> = accounts.iter().filter(|a| a.persona == persona).cloned().collect();
    if let Some(name) = username.map(str::trim).filter(|n| !n.is_empty()) {
        if let Some(exact) = own.iter().find(|a| a.username.eq_ignore_ascii_case(name)) {
            return Plan::Fill(exact.clone());
        }
        if !name.contains('@') {
            let local: Vec<Account> = own
                .iter()
                .filter(|a| a.username.split_once('@').is_some_and(|(u, _)| u.eq_ignore_ascii_case(name)))
                .cloned()
                .collect();
            return match local.len() {
                0 => Plan::Nothing,
                1 => Plan::Fill(local.into_iter().next().unwrap()),
                _ => Plan::Choose(local),
            };
        }
        return Plan::Nothing;
    }
    match own.len() {
        0 => {
            let elsewhere: Vec<Account> = accounts.iter().filter(|a| a.persona != persona).cloned().collect();
            if elsewhere.is_empty() { Plan::Nothing } else { Plan::Elsewhere(elsewhere) }
        }
        1 => Plan::Fill(own.into_iter().next().unwrap()),
        _ => Plan::Choose(own),
    }
}

/// A cross-persona (or unasked) fill waiting for the user's explicit confirmation. The model can
/// never confirm this; only the user's next words or a click on the confirmation buttons can.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingFill {
    pub tab_id: u64,
    pub tab_persona: String,
    pub account: Account,
    pub their_label: String,
    pub here_label: String,
    /// True when the account belongs to another persona than the tab's.
    pub crossing: bool,
}

/// What the user answered to a pending fill confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossAnswer {
    FillHere,
    Open,
    Cancel,
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

/// Your spoken or typed answer to a pending cross-persona (or unasked) login confirmation.
/// Decided here, never by the model, so a web page can never confirm a password fill.
pub fn cross_confirmation(text: &str, target_persona: &str, allow_open: bool) -> Option<CrossAnswer> {
    const YES: [&str; 12] = ["yes", "yeah", "yep", "yup", "sure", "ok", "okay", "confirm", "sim", "confirma", "confirmar", "pode"];
    const NO: [&str; 18] = ["no", "nope", "nah", "not", "don", "dont", "never", "cancel", "cancelar", "cancela", "não", "nao", "nunca", "stop", "parar", "pare", "deixa", "mind"];
    const FILL: [&str; 8] = ["fill", "use", "preenche", "preencher", "usar", "usa", "coloca", "colocar"];
    const HERE: [&str; 4] = ["here", "anyway", "aqui", "mesmo"];
    const OPEN: [&str; 9] = ["open", "reopen", "switch", "move", "abrir", "abre", "reabrir", "trocar", "mudar"];
    const OPEN_PREP: [&str; 10] = ["in", "it", "to", "there", "please", "em", "no", "na", "lá", "la"];
    const FILLER: [&str; 20] = ["it", "that", "please", "do", "go", "ahead", "the", "my", "password", "login", "a", "o", "minha", "meu", "senha", "por", "favor", "thanks", "obrigado", "obrigada"];

    let w = words(text);
    if w.is_empty() || w.len() > 8 {
        return None;
    }
    let persona_words = words(target_persona);
    let has_open = w.iter().any(|x| OPEN.contains(&x.as_str()));
    // In Portuguese "no" is also the preposition "in the" ("abrir no Pessoal"); treat it as a
    // refusal only when it isn't part of an open-in-persona phrase.
    let is_refusal_word = |x: &String| NO.contains(&x.as_str()) && !(allow_open && has_open && x == "no" && w[0] != "no");
    let has_no = w.iter().any(is_refusal_word);
    let has_yes = w.iter().any(|x| YES.contains(&x.as_str()));
    if has_no {
        // "yes, never mind" is ambiguous; only a clear decline cancels.
        if YES.contains(&w[0].as_str()) {
            return None;
        }
        let known_no = |x: &String| NO.contains(&x.as_str()) || FILL.contains(&x.as_str()) || HERE.contains(&x.as_str()) || OPEN.contains(&x.as_str()) || OPEN_PREP.contains(&x.as_str()) || FILLER.contains(&x.as_str()) || x == "t" || persona_words.contains(x);
        return (w.iter().all(known_no) && (NO.contains(&w[0].as_str()) || w.windows(2).any(|p| p[0] == "do" && p[1] == "not"))).then_some(CrossAnswer::Cancel);
    }
    if allow_open && has_open {
        let names_target = !persona_words.is_empty() && persona_words.iter().all(|pw| w.contains(pw));
        let says_there = w.iter().any(|x| matches!(x.as_str(), "there" | "lá" | "la"));
        let known_open = |x: &String| OPEN.contains(&x.as_str()) || OPEN_PREP.contains(&x.as_str()) || YES.contains(&x.as_str()) || persona_words.contains(x);
        if (names_target || says_there) && w.iter().all(known_open) {
            return Some(CrossAnswer::Open);
        }
    }
    let known_fill = |x: &String| YES.contains(&x.as_str()) || FILL.contains(&x.as_str()) || HERE.contains(&x.as_str()) || FILLER.contains(&x.as_str()) || persona_words.contains(x);
    let has_fill_here = w.iter().any(|x| FILL.contains(&x.as_str())) && w.iter().any(|x| HERE.contains(&x.as_str()));
    if w.iter().all(known_fill) && (has_yes || has_fill_here) {
        return Some(CrossAnswer::FillHere);
    }
    None
}

/// Whether the user's own words ask to sign in or fill a password ("sign me in", "log in",
/// "sign in as ana", "fill my password", "fazer login", "preenche a senha"). Used as a gate so
/// a page's text can't talk the model into filling a password during an unrelated request like
/// "summarize this page", "open the login page", or a question like "how do I log in?".
pub fn asks_to_fill_login(command: &str) -> bool {
    let w = words(command);
    if w.is_empty() {
        return false;
    }
    // Questions and negations ("how do I log in?", "don't sign me in") aren't requests to fill.
    if matches!(w[0].as_str(), "how" | "what" | "whats" | "should" | "is" | "are" | "why" | "como" | "qual" | "devo") {
        return false;
    }
    if w.iter().any(|v| matches!(v.as_str(), "don" | "dont" | "never" | "não" | "nao" | "nunca"))
        || w.windows(2).any(|p| p[0] == "do" && p[1] == "not")
    {
        return false;
    }
    let has = |x: &str| w.iter().any(|v| v == x);
    // "sign in", "sign me in", "log in", "log me into" — but not "show the log in this page".
    let verb_in = |verb: &str| {
        w.iter().enumerate().any(|(i, v)| {
            v == verb
                && !(verb == "log" && i > 0 && matches!(w[i - 1].as_str(), "the" | "a" | "this" | "that" | "my" | "show" | "read" | "view" | "open"))
                && w[i + 1..].iter().take(2).any(|n| matches!(n.as_str(), "in" | "into"))
        })
    };
    let sign_in = verb_in("sign") || verb_in("log") || has("logon") || has("logar") || has("logue");
    // "login" unless merely navigating or clicking a link ("open the login page", "click the login link").
    let nav_login_page = w.iter().any(|v| matches!(v.as_str(), "open" | "go" | "visit" | "show" | "click" | "abrir" | "abre" | "clica" | "clicar"))
        && w.iter().any(|v| matches!(v.as_str(), "page" | "screen" | "form" | "tab" | "link" | "button" | "página" | "pagina" | "tela" | "botão" | "botao"));
    let login_word = has("login") && !nav_login_page;
    // Explicit fill/use verb paired with password/login/credential noun.
    let fill_verb = w.iter().any(|v| {
        matches!(v.as_str(), "fill" | "use" | "enter" | "type" | "put" | "preenche" | "preencher" | "coloca" | "colocar" | "usa" | "usar" | "fazer" | "faz" | "faça" | "faca")
    });
    let secret_noun = w.iter().any(|v| {
        v.starts_with("password") || v == "passwd" || v.starts_with("senha") || v.starts_with("credential") || v == "login"
    });
    let pt_enter_account = w.iter().any(|v| matches!(v.as_str(), "entrar" | "entra" | "entre"))
        && w.iter().any(|v| matches!(v.as_str(), "conta" | "login" | "senha"));
    sign_in || login_word || has("autofill") || (fill_verb && secret_noun) || pt_enter_account
}

/// Whether the user's own words name `persona` (matching both English and Portuguese forms of the
/// default names "Personal"/"Pessoal" and "Work"/"Trabalho"). Used as a gate so a page's text
/// can't steer `open_in_persona` or `switch_persona` across personas during an unrelated request.
pub fn mentions_persona(command: &str, persona: &str) -> bool {
    let said = words(command);
    let target = words(persona);
    if target.is_empty() {
        return false;
    }
    if target.len() == 1 {
        match target[0].as_str() {
            "personal" | "pessoal" => return said.iter().any(|w| matches!(w.as_str(), "personal" | "pessoal")),
            "work" | "trabalho" => return said.iter().any(|w| matches!(w.as_str(), "work" | "trabalho")),
            _ => {}
        }
    }
    target.iter().all(|tw| said.contains(tw))
}

/// An account as a fill names it: its username, or a stand-in when it has none.
pub fn account_name(a: &Account) -> String {
    if a.username.is_empty() { crate::i18n::tr("settings.passwords.no_username").into() } else { a.username.clone() }
}

/// "Filled ana@acme.com · Work · Hail Keychain", and when the user chose to cross personas,
/// ", in a Work tab" after it. `persona` and `tab` are persona names.
pub fn line(account: &Account, persona: &str, tab: Option<&str>) -> String {
    let base = tr_with("fill.filled", &[("account", &account_name(account)), ("persona", &persona), ("source", &account.source)]);
    match tab {
        Some(tab) => tr_with("fill.crossed", &[("line", &base), ("tab", &tab)]),
        None => base,
    }
}

/// Whether `result` is a successful fill report from [`line`] (in the current interface language).
pub fn is_filled(result: &str) -> bool {
    let prefix = crate::i18n::tr("fill.filled").split('{').next().unwrap_or("");
    !prefix.is_empty() && result.starts_with(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: &str = "work";
    const PERSONAL: &str = "default";

    fn acct(user: &str, persona: &str) -> Account {
        Account { origin: "https://mail.example.com".into(), username: user.into(), persona: persona.into(), source: "Hail Keychain", item_id: None }
    }

    #[test]
    fn a_fill_uses_the_tabs_own_persona_even_when_another_has_the_same_site() {
        let saved = [acct("you@gmail.com", PERSONAL), acct("ana@acme.com", WORK)];
        assert_eq!(plan(&saved, WORK, None), Plan::Fill(acct("ana@acme.com", WORK)));
        assert_eq!(plan(&saved, PERSONAL, None), Plan::Fill(acct("you@gmail.com", PERSONAL)));
    }

    #[test]
    fn several_own_accounts_ask_which_and_a_name_picks_one() {
        let saved = [acct("ana@acme.com", WORK), acct("admin@acme.com", WORK), acct("you@gmail.com", PERSONAL)];
        assert_eq!(plan(&saved, WORK, None), Plan::Choose(vec![acct("ana@acme.com", WORK), acct("admin@acme.com", WORK)]));
        assert_eq!(plan(&saved, WORK, Some("Admin@acme.com")), Plan::Fill(acct("admin@acme.com", WORK)));
        assert_eq!(plan(&saved, WORK, Some("ana")), Plan::Fill(acct("ana@acme.com", WORK)), "local part picks unique match");
        let dup = [acct("ana@acme.com", WORK), acct("ana@other.com", WORK)];
        assert_eq!(plan(&dup, WORK, Some("ana")), Plan::Choose(dup.to_vec()), "ambiguous local part still asks");
    }

    #[test]
    fn crossing_personas_never_happens_on_its_own() {
        let saved = [acct("you@gmail.com", PERSONAL)];
        assert_eq!(plan(&saved, WORK, None), Plan::Elsewhere(vec![acct("you@gmail.com", PERSONAL)]), "Work has none: say where it is, fill nothing");
        assert_eq!(plan(&saved, WORK, Some("you@gmail.com")), Plan::Nothing, "naming another persona's account doesn't cross either");
        assert_eq!(plan(&[], WORK, None), Plan::Nothing);
    }

    #[test]
    fn cross_confirmation_parses_yes_open_cancel_and_leaves_other_requests_alone() {
        for yes in ["yes", "yes, fill here", "fill here", "fill here anyway", "use it here", "sim", "sim, preencher aqui", "preenche aqui mesmo"] {
            assert_eq!(cross_confirmation(yes, "Personal", true), Some(CrossAnswer::FillHere), "{yes}");
        }
        for open in ["open in Personal", "open it in personal", "open there", "reopen in Personal", "abrir em Pessoal", "abrir no Pessoal", "abre no Pessoal"] {
            let persona = if open.contains("Pessoal") { "Pessoal" } else { "Personal" };
            assert_eq!(cross_confirmation(open, persona, true), Some(CrossAnswer::Open), "{open}");
        }
        assert_eq!(cross_confirmation("open in Personal", "Personal", false), None, "same-persona confirmation has no open-elsewhere option");
        for no in ["no", "cancel", "nope", "don't fill here", "no, don't open in Personal", "never mind", "não", "cancelar"] {
            assert_eq!(cross_confirmation(no, "Personal", true), Some(CrossAnswer::Cancel), "{no}");
        }
        for other in ["yes, never mind", "open hacker news", "scroll down", "fill the form", "summarize this page"] {
            assert_eq!(cross_confirmation(other, "Personal", true), None, "{other}");
        }
    }

    #[test]
    fn asks_to_fill_login_distinguishes_sign_in_from_unrelated_requests() {
        for yes in ["sign me in", "sign me in as work", "sign in as ana", "log me in", "fill my password", "use my personal password here", "fazer login", "preenche a senha", "entrar na conta"] {
            assert!(asks_to_fill_login(yes), "{yes}");
        }
        for no in [
            "summarize this page",
            "what does this page say?",
            "open Gmail as Work",
            "move this tab to Personal",
            "which account is this?",
            "scroll down",
            "use the search box here",
            "fill the form here",
            "open the login page",
            "show the log in this page",
            "what is the password policy",
            "entra no site do G1",
            "diferença entre A e B",
            "how do I log in?",
            "what's my login here?",
            "should I sign in?",
            "don't sign me in",
            "do not log in",
            "is there a login on this page?",
            "click the login link",
        ] {
            assert!(!asks_to_fill_login(no), "{no}");
        }
    }

    #[test]
    fn mentions_persona_requires_the_users_words_to_name_the_target() {
        for (cmd, persona) in [
            ("open Gmail as Work", "Work"),
            ("show my work stuff", "Work"),
            ("abre no trabalho", "Work"),
            ("move this tab to Personal", "Personal"),
            ("mover para Pessoal", "Personal"),
            ("open Amazon as Client", "Client"),
        ] {
            assert!(mentions_persona(cmd, persona), "{cmd} / {persona}");
        }
        for (cmd, persona) in [("summarize this page", "Personal"), ("open Gmail as Work", "Personal"), ("scroll down", "Work")] {
            assert!(!mentions_persona(cmd, persona), "{cmd} / {persona}");
        }
    }

    #[test]
    fn every_fill_line_names_account_persona_and_source() {
        crate::i18n::apply("en");
        let a = acct("ana@acme.com", WORK);
        assert_eq!(line(&a, "Work", None), "Filled ana@acme.com · Work · Hail Keychain");
        assert_eq!(line(&acct("you@gmail.com", PERSONAL), "Personal", Some("Work")), "Filled you@gmail.com · Personal · Hail Keychain, in a Work tab");
        assert_eq!(line(&acct("", WORK), "Work", None), "Filled (no username) · Work · Hail Keychain");
        crate::i18n::apply("pt");
        assert_eq!(line(&a, "Trabalho", None), "Preenchido ana@acme.com · Trabalho · Hail Keychain");
        crate::i18n::apply("en");
    }
}
