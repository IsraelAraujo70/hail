// Helpers evaluated inside the page. Each call from Rust wraps this file and one expression in
// a function, so nothing leaks into the page between calls except `window.__vb*`.
const INTERACTIVE = 'a[href], button, input:not([type=hidden]), textarea, select, summary, [contenteditable=""], [contenteditable=true], [role=button], [role=link], [role=tab], [role=menuitem], [role=checkbox], [role=radio], [role=switch], [role=option], [role=treeitem], [role=textbox], [role=searchbox], [role=combobox], [onclick], [tabindex]:not([tabindex="-1"])';

// Remember when the DOM last changed, so the agent can wait for searches and re-renders to land.
if (!window.__vbObserver) {
  window.__vbLastChange = performance.now();
  window.__vbObserver = new MutationObserver(() => { window.__vbLastChange = performance.now(); });
  window.__vbObserver.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
}

function visible(el) {
  const r = el.getBoundingClientRect();
  if (r.width < 2 || r.height < 2) return false;
  if (r.bottom < 0 || r.top > innerHeight || r.right < 0 || r.left > innerWidth) return false;
  const s = getComputedStyle(el);
  if (s.visibility === 'hidden' || s.display === 'none' || Number(s.opacity) === 0) return false;
  // Covered by something else (modal, sticky header)? Check the element's center.
  const x = Math.min(Math.max(r.left + r.width / 2, 0), innerWidth - 1);
  const y = Math.min(Math.max(r.top + r.height / 2, 0), innerHeight - 1);
  const top = document.elementFromPoint(x, y);
  return !top || el.contains(top) || top.contains(el);
}

function clean(t, n) {
  t = (t || '').replace(/\s+/g, ' ').trim();
  return t.length > n ? t.slice(0, n - 1) + '…' : t;
}

// select2 hides the real <select> and draws its own box; map between the two.
function select2Of(el) {
  const container = el.closest && el.closest('.select2-container');
  // The open dropdown is a separate container appended to <body>; only the field box maps back.
  if (!container || container.querySelector('.select2-dropdown')) return null;
  const select = container.previousElementSibling;
  return select && select.tagName === 'SELECT' && select.classList.contains('select2-hidden-accessible') ? select : null;
}

function fieldLabel(el) {
  const source = select2Of(el) || el;
  if (source.labels && source.labels.length) return source.labels[0].innerText;
  const by = source.getAttribute('aria-labelledby');
  if (by && source === el) {
    const t = by.split(/\s+/).map((id) => document.getElementById(id)?.innerText || '').join(' ');
    if (t.trim()) return t;
  }
  return '';
}

function describe(el) {
  const tag = el.tagName.toLowerCase();
  const role = el.getAttribute('role');
  const type = el.getAttribute('type');
  const s2 = select2Of(el);
  let kind = s2 ? 'dropdown-search' : role || (tag === 'a' ? 'link' : tag === 'input' ? 'input' + (type ? '[' + type + ']' : '') : tag === 'select' ? 'dropdown' : tag);
  if (el.classList.contains('select2-search__field')) kind = 'dropdown-search-box';
  const label = clean(
    fieldLabel(el) || el.getAttribute('aria-label') || (s2 ? '' : el.innerText) || el.getAttribute('placeholder') ||
      el.getAttribute('title') || el.getAttribute('alt') || (el.querySelector && el.querySelector('img[alt]')?.getAttribute('alt')) ||
      el.getAttribute('name') || '',
    80,
  );
  let extra = '';
  if (s2) {
    const chosen = clean(el.querySelector('.select2-selection__rendered')?.innerText.replace(/^×/, ''), 60);
    const placeholder = el.querySelector('.select2-selection__placeholder');
    extra += placeholder || !chosen ? ' empty' : ' value="' + chosen + '"';
  } else if (tag === 'select') {
    const opt = el.selectedOptions[0];
    extra += opt && opt.value ? ' value="' + clean(opt.text, 40) + '"' : ' empty';
    extra += ' options: ' + clean([...el.options].filter((o) => o.value).map((o) => o.text).join(' | '), 160);
  } else if (el.type === 'password' || el.__vbSecret) {
    // A password never reaches the model, not even after the page turns the field into plain text.
    extra += el.value ? ' filled' : ' empty';
  } else if ('value' in el && tag !== 'button' && type !== 'submit' && type !== 'checkbox' && type !== 'radio') {
    extra += el.value ? ' value="' + clean(el.value, 40) + '"' : (tag === 'input' || tag === 'textarea' ? ' empty' : '');
  }
  // Not marking select2's keyboard highlight: the model read it as a default choice and guessed.
  if (el.checked) extra += ' checked';
  if (el.disabled) extra += ' disabled';
  if (document.activeElement === el) extra += ' focused';
  return kind + ' "' + label + '"' + extra;
}

// What an action result calls the element: its label, or its kind when it has none.
function nameOf(el) {
  const m = describe(el).match(/^(\S+) "([^"]*)"/);
  return m && m[2] ? m[2] : m ? m[1] : el.tagName.toLowerCase();
}

function snapshot() {
  const seen = new Set();
  const els = [];
  for (const el of document.querySelectorAll(INTERACTIVE)) {
    if (els.length >= 180) break;
    if (!visible(el)) continue;
    // The start page's suggestion chips are requests for the assistant itself, not page actions.
    if (el.href && el.href.startsWith('vb://command')) continue;
    // Skip elements nested in an already listed clickable parent with the same text.
    let p = el.parentElement, dup = false;
    while (p) { if (seen.has(p) && clean(p.innerText, 80) === clean(el.innerText, 80)) { dup = true; break; } p = p.parentElement; }
    if (dup) continue;
    seen.add(el);
    els.push(el);
  }
  window.__vbEls = els;
  const text = clean(document.body ? document.body.innerText : '', 2500);
  const se = document.scrollingElement || document.documentElement;
  // An open select2 lists "Searching…" / "No results found" as non-selectable rows; surface them.
  const notes = [...document.querySelectorAll('.select2-container--open .select2-results__message')].map((m) => clean(m.innerText, 60));
  return {
    url: location.href,
    title: document.title,
    scroll: Math.round(se.scrollTop) + '/' + Math.max(0, Math.round(se.scrollHeight - innerHeight)),
    elements: els.map((el, i) => '[' + i + '] ' + describe(el)),
    notes,
    text,
  };
}

// Whether the page is still busy: loading, an open dropdown still searching, or the DOM changed recently.
function pageState() {
  return {
    ready: document.readyState,
    quietMs: Math.round(performance.now() - window.__vbLastChange),
    searching: !!document.querySelector('.select2-container--open .loading-results, [aria-busy="true"]'),
  };
}

function target(i) {
  const el = (window.__vbEls || [])[i];
  if (!el || !el.isConnected) throw new Error('element ' + i + ' is gone; the page changed');
  return el;
}

function click(i) {
  const el = target(i);
  const what = nameOf(el);
  el.scrollIntoView({ block: 'center', inline: 'center' });
  el.focus({ preventScroll: true });
  // Some sites (select2 among them) listen for pointer events rather than click.
  for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup']) {
    el.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, view: window }));
  }
  if (el.isConnected) el.click();
  return 'clicked "' + what + '"';
}

function key(el, name) {
  const codes = { Enter: 13, Escape: 27, Tab: 9, ArrowDown: 40, ArrowUp: 38, ArrowLeft: 37, ArrowRight: 39, Backspace: 8, ' ': 32 };
  const init = { key: name, code: name, keyCode: codes[name] || 0, which: codes[name] || 0, bubbles: true, cancelable: true };
  const down = el.dispatchEvent(new KeyboardEvent('keydown', init));
  el.dispatchEvent(new KeyboardEvent('keypress', init));
  el.dispatchEvent(new KeyboardEvent('keyup', init));
  return down; // false when the page handled it
}

function setValue(el, text) {
  const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : el instanceof HTMLSelectElement ? HTMLSelectElement.prototype : HTMLInputElement.prototype;
  // Go through the native setter so React and friends see the change.
  Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, text);
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
}

function norm(s) {
  return (s || '').toLowerCase().replace(/[^a-z0-9.]/g, '');
}

function typeText(i, text, submit) {
  const el = target(i);
  const what = nameOf(el);
  el.scrollIntoView({ block: 'center' });

  // select2: open it and type into its search box; the results show up in the next page state.
  const s2 = select2Of(el);
  if (s2) {
    if (window.jQuery) window.jQuery(s2).select2('open');
    else click(i);
    const box = document.querySelector('.select2-container--open .select2-search__field');
    if (!box) throw new Error('the dropdown did not open');
    box.focus();
    setValue(box, text);
    box.dispatchEvent(new KeyboardEvent('keyup', { bubbles: true, key: text.slice(-1) }));
    return 'searched ' + what + ' for "' + text + '"; pick from the results';
  }

  // Native dropdown: choose the option that best matches what was said.
  if (el instanceof HTMLSelectElement) {
    const want = norm(text);
    const opts = [...el.options].filter((o) => o.value);
    const opt = opts.find((o) => norm(o.text) === want || norm(o.value) === want) ||
      opts.find((o) => norm(o.text).startsWith(want)) || opts.find((o) => norm(o.text).includes(want));
    if (!opt) throw new Error('no option matching "' + text + '" in ' + what);
    el.focus();
    setValue(el, opt.value);
    return what + ': ' + opt.text;
  }

  el.focus();
  if (el.isContentEditable) {
    document.execCommand('selectAll');
    document.execCommand('insertText', false, text);
  } else {
    setValue(el, text);
  }
  if (submit) {
    const unhandled = key(el, 'Enter');
    if (unhandled && el.form) {
      el.form.requestSubmit ? el.form.requestSubmit() : el.form.submit();
    }
  }
  return what + ': ' + text + (submit ? ' (submitted)' : '');
}

function pressKey(name) {
  key(document.activeElement || document.body, name);
  return 'pressed ' + name;
}

function scrollPage(direction) {
  // Scroll the page, or the biggest scrollable box when the page itself doesn't scroll.
  let box = document.scrollingElement || document.documentElement;
  if (box.scrollHeight <= innerHeight + 4) {
    let best = null, area = 0;
    for (const el of document.querySelectorAll('*')) {
      const s = getComputedStyle(el);
      if (!/(auto|scroll)/.test(s.overflowY) || el.scrollHeight <= el.clientHeight + 4) continue;
      const a = el.clientWidth * el.clientHeight;
      if (a > area) { area = a; best = el; }
    }
    if (best) box = best;
  }
  const page = box.clientHeight * 0.8;
  const by = { down: page, up: -page, top: -1e9, bottom: 1e9 }[direction] || page;
  box.scrollBy({ top: by, behavior: 'instant' });
  return 'scrolled ' + direction;
}

// Whether the visible page has a password field (a login form worth offering to fill).
function loginForm() {
  return { hasPassword: !!visiblePassword() };
}

function visiblePassword() {
  return [...document.querySelectorAll('input[type=password]')].find((el) => !el.disabled && visible(el));
}

// Fills the visible password field and the username/email field before it in the same form, only
// while the page is still on the origin the password was saved for. The result never contains the password.
function fillLogin(username, password, origin) {
  if (location.origin !== origin) throw new Error('the page changed site before the password was filled');
  const pw = visiblePassword();
  if (!pw) throw new Error('no password field on this page');
  const scope = pw.form || document;
  const before = [...scope.querySelectorAll('input')].filter((el) => !el.disabled && el !== pw && visible(el) && el.compareDocumentPosition(pw) & Node.DOCUMENT_POSITION_FOLLOWING);
  const user = before.reverse().find((el) => /^(text|email|tel|search|url)?$/i.test(el.type || ''));
  if (user && username) { user.focus(); setValue(user, username); }
  pw.focus();
  pw.__vbSecret = true;
  setValue(pw, password);
  return user && username ? 'filled login' : 'filled password only';
}
