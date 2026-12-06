//! What a password fill does with the accounts saved for a page: fill the tab's own, ask which one,
//! or say that only another persona has one. Nothing crosses personas here; crossing is the user's
//! explicit choice in the key button's menu (`Ui::cross_fill`). And what a fill reports: always the
//! account, the persona and the source, never the password.

use crate::i18n::tr_with;
use crate::vault::Account;

#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    /// The tab's persona has exactly this account (or the one asked for by name).
    Fill(Account),
    /// The tab's persona has several and none was named.
    Choose(Vec<Account>),
    /// The tab's persona has none; these other personas' accounts are saved for the site.
    Elsewhere(Vec<Account>),
    /// Nothing saved for the site, or no account by the name asked for.
    Nothing,
}

/// Decides a fill in a tab of `persona`. `username` (the assistant naming an account) only picks
/// among the tab's own accounts.
pub fn plan(accounts: &[Account], persona: &str, username: Option<&str>) -> Plan {
    let own: Vec<Account> = accounts.iter().filter(|a| a.persona == persona).cloned().collect();
    if let Some(name) = username {
        return own.into_iter().find(|a| a.username.eq_ignore_ascii_case(name)).map_or(Plan::Nothing, Plan::Fill);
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
    }

    #[test]
    fn crossing_personas_never_happens_on_its_own() {
        let saved = [acct("you@gmail.com", PERSONAL)];
        assert_eq!(plan(&saved, WORK, None), Plan::Elsewhere(vec![acct("you@gmail.com", PERSONAL)]), "Work has none: say where it is, fill nothing");
        assert_eq!(plan(&saved, WORK, Some("you@gmail.com")), Plan::Nothing, "naming another persona's account doesn't cross either");
        assert_eq!(plan(&[], WORK, None), Plan::Nothing);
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
