// Helpers evaluated inside the page. Each call from Rust wraps this file and one expression in
// a function, so nothing leaks into the page between calls except `window.__vb*`.
const INTERACTIVE = 'a[href], button, input:not([type=hidden]), textarea, select, summary, [contenteditable=""], [contenteditable=true], [role=button], [role=link], [role=tab], [role=menuitem], [role=checkbox], [role=radio], [role=switch], [role=option], [role=treeitem], [role=textbox], [role=searchbox], [role=combobox], [onclick], [tabindex]:not([tabindex="-1"]), .chosen-container .chosen-single, .chosen-container.chosen-with-drop .chosen-results li.active-result';

// Remember when the DOM last changed, so the agent can wait for searches and re-renders to land.
if (!window.__vbObserver) {
  window.__vbLastChange = performance.now();
  window.__vbObserver = new MutationObserver(() => { window.__vbLastChange = performance.now(); });
  window.__vbObserver.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
}

function inLayout(el) {
  const r = el.getBoundingClientRect();
  if (r.width < 2 || r.height < 2) return false;
  const s = getComputedStyle(el);
  return s.visibility !== 'hidden' && s.display !== 'none' && Number(s.opacity) !== 0;
}

function visible(el) {
  if (!inLayout(el)) return false;
  const r = el.getBoundingClientRect();
  if (r.bottom < 0 || r.top > innerHeight || r.right < 0 || r.left > innerWidth) return false;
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

// jQuery Chosen hides the real <select> and puts a .chosen-container right after it.
function chosenSelect(container) {
  if (!container) return null;
  const prev = container.previousElementSibling;
  if (prev && prev.tagName === 'SELECT') return prev;
  if (container.id && container.id.endsWith('_chosen')) {
    const byId = document.getElementById(container.id.slice(0, -7));
    if (byId && byId.tagName === 'SELECT') return byId;
  }
  return null;
}

function chosenOf(el) {
  const container = el.closest && el.closest('.chosen-container');
  if (!container) return null;
  // Only the field trigger (single box or multi-select input) maps back; not the open search box or options.
  if (el.classList.contains('chosen-single') || (el.matches && el.matches('.chosen-choices .search-field input'))) {
    return chosenSelect(container);
  }
  return null;
}

function realSelectOptions(select) {
  return [...select.options].filter((o) => o.value && !(o.value === '0' && /^select\b/i.test(o.text.trim())));
}

function isAjaxChosen(select) {
  if (!select) return false;
  if (select.classList.contains('chosen-ajax')) return true;
  return realSelectOptions(select).length === 0;
}

function chosenSearchInput(el) {
  return el.matches && el.matches('.chosen-search input') ? el : null;
}

function isPreserveCheckbox(el) {
  return el.type === 'checkbox' && (el.classList.contains('control-preserve') || el.classList.contains('group-preserve'));
}

function groupLabelOf(el) {
  const grp = el.closest && el.closest('.control-group, .form-group');
  if (!grp) return '';
  const lbl = grp.querySelector(':scope > label.control-label, :scope > label');
  return lbl ? clean(lbl.innerText.replace(/^\*\s*/, ''), 60) : '';
}

function fieldLabel(el) {
  const s2 = select2Of(el);
  const ch = chosenOf(el) || (chosenSearchInput(el) ? chosenSelect(el.closest('.chosen-container')) : null);
  const source = s2 || ch || el;
  if (source.labels && source.labels.length) return source.labels[0].innerText.replace(/^\*\s*/, '');
  const by = source.getAttribute('aria-labelledby');
  if (by && source === el) {
    const t = by.split(/\s+/).map((id) => document.getElementById(id)?.innerText || '').join(' ');
    if (t.trim()) return t;
  }
  const isField = !!(s2 || ch || /^(input|select|textarea)$/i.test(source.tagName));
  if (!isField) return '';
  const grpLabel = groupLabelOf(source);
  if (isPreserveCheckbox(source)) return grpLabel ? 'Preserve ' + grpLabel : '';
  const prev = source.previousElementSibling;
  if (prev && prev.classList.contains('add-on') && clean(prev.innerText, 40)) {
    const addon = clean(prev.innerText, 40);
    return grpLabel && !addon.toLowerCase().includes(grpLabel.toLowerCase()) ? grpLabel + ' ' + addon : addon;
  }
  if (grpLabel) {
    const grp = source.closest('.control-group, .form-group');
    const fields = grp ? [...grp.querySelectorAll('select, textarea, input:not([type=hidden])')].filter((f) => !isPreserveCheckbox(f) && !chosenSearchInput(f) && !(f.matches && f.matches('.chosen-choices .search-field input'))) : [];
    if (fields.length <= 1) return grpLabel;
  }
  return '';
}

function describe(el) {
  const tag = el.tagName.toLowerCase();
  const role = el.getAttribute('role');
  const type = el.getAttribute('type');
  const s2 = select2Of(el);
  const ch = chosenOf(el);
  const chSearch = chosenSearchInput(el);
  const chOpt = el.matches && el.matches('.chosen-results li.active-result');
  const chStatic = ch && !ch.multiple && !isAjaxChosen(ch);
  let kind = s2 ? 'dropdown-search'
    : ch ? (chStatic ? 'dropdown' : 'dropdown-search')
    : chOpt ? 'option'
    : role || (tag === 'a' ? 'link' : tag === 'input' ? 'input' + (type ? '[' + type + ']' : '') : tag === 'select' ? 'dropdown' : tag);
  if (el.classList.contains('select2-search__field') || chSearch) kind = 'dropdown-search-box';
  const label = clean(
    fieldLabel(el) || el.getAttribute('aria-label') || (s2 || ch || tag === 'select' ? '' : el.innerText) || el.getAttribute('placeholder') ||
      el.getAttribute('title') || el.getAttribute('alt') || (el.querySelector && el.querySelector('img[alt]')?.getAttribute('alt')) ||
      (ch && ch.getAttribute('name')) || (s2 && s2.getAttribute('name')) || el.getAttribute('name') || '',
    80,
  );
  let extra = '';
  if (s2) {
    const chosen = clean(el.querySelector('.select2-selection__rendered')?.innerText.replace(/^×/, ''), 60);
    const placeholder = el.querySelector('.select2-selection__placeholder');
    extra += placeholder || !chosen ? ' empty' : ' value="' + chosen + '"';
  } else if (ch) {
    if (chStatic) {
      const opt = ch.selectedOptions[0];
      const hasVal = opt && opt.value && !(opt.value === '0' && /^select\b/i.test(opt.text.trim()));
      extra += hasVal ? ' value="' + clean(opt.text, 40) + '"' : ' empty';
      extra += ' options: ' + clean(realSelectOptions(ch).map((o) => o.text).join(' | '), 160);
    } else if (ch.multiple) {
      const chosen = [...ch.selectedOptions].filter((o) => o.value).map((o) => o.text).join(', ');
      extra += chosen ? ' value="' + clean(chosen, 60) + '"' : ' empty';
    } else {
      const span = clean(el.querySelector('span')?.innerText, 60);
      const isDefault = el.classList.contains('chosen-default');
      extra += isDefault || !span ? ' empty' : ' value="' + span + '"';
    }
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
  // Not marking select2/chosen keyboard highlight: the model read it as a default choice and guessed.
  if (el.checked) extra += ' checked';
  if (el.readOnly && !s2 && !ch) extra += ' readonly';
  if (el.disabled || (s2 && s2.disabled) || (ch && ch.disabled)) extra += ' disabled';
  if (document.activeElement === el) extra += ' focused';
  return kind + ' "' + label + '"' + extra;
}

// What an action result calls the element: its label, or its kind when it has none.
function nameOf(el) {
  const m = describe(el).match(/^(\S+) "([^"]*)"/);
  return m && m[2] ? m[2] : m ? m[1] : el.tagName.toLowerCase();
}

function formOf(el) {
  const s2 = select2Of(el);
  if (s2) return s2.form;
  const ch = chosenOf(el);
  if (ch) return ch.form;
  return el.form || (el.closest && el.closest('form')) || null;
}

function snapshot() {
  const seen = new Set();
  const els = [];
  const activeForms = new Set();
  let openOpts = 0;
  for (const el of document.querySelectorAll(INTERACTIVE)) {
    if (els.length >= 180) break;
    // Open dropdown menus clip results inside a short scroll box (e.g. 240px); keep up to 40
    // options in layout so the model can see and click matches further down without scrolling first.
    const isOpenOpt = el.matches && el.matches('.chosen-container.chosen-with-drop .chosen-results li.active-result, .select2-container--open .select2-results__option[role=option]');
    if (isOpenOpt) {
      if (openOpts >= 40 || !inLayout(el)) continue;
      openOpts++;
    } else if (!visible(el)) {
      continue;
    }
    // The start page's suggestion chips are requests for the assistant itself, not page actions.
    if (el.href && el.href.startsWith('vb://command')) continue;
    // Skip elements nested in an already listed clickable parent with the same text.
    let p = el.parentElement, dup = false;
    while (p) { if (seen.has(p) && clean(p.innerText, 80) === clean(el.innerText, 80)) { dup = true; break; } p = p.parentElement; }
    if (dup) continue;
    seen.add(el);
    els.push(el);
    const f = formOf(el);
    if (f && (select2Of(el) || chosenOf(el) || /^(INPUT|SELECT|TEXTAREA)$/.test(el.tagName))) activeForms.add(f);
  }
  // Long forms (e.g. inventory entry) often keep later fields and submit buttons below the fold.
  // Surface them from forms already visible on screen (when no modal covers the page) so one voice
  // request can fill and save without blind scrolling; aim/click/typeText scroll them into view.
  const modalOpen = !!document.querySelector('.modal.in, .modal.show, [aria-modal="true"]');
  if (!modalOpen && activeForms.size && els.length < 180) {
    const submitSel = 'button[type=submit], button:not([type]), input[type=submit]';
    const fieldSel = 'input:not([type=hidden]):not([type=checkbox]):not([type=radio]):not([type=file]), textarea, select, .chosen-container .chosen-single, [role=combobox]';
    let added = 0;
    for (const form of activeForms) {
      for (const sel of [submitSel, fieldSel]) {
        for (const el of form.querySelectorAll(sel)) {
          if (els.length >= 180 || added >= 40) break;
          if (seen.has(el) || !inLayout(el) || chosenSearchInput(el)) continue;
          if (el.matches && el.matches('.chosen-choices .search-field input') && !chosenOf(el)) continue;
          seen.add(el);
          els.push(el);
          added++;
        }
      }
    }
  }
  window.__vbEls = els;
  const text = clean(document.body ? document.body.innerText : '', 2500);
  const se = document.scrollingElement || document.documentElement;
  // Open select2 / chosen dropdowns list "Searching…" / "No results…" as non-selectable rows; surface them.
  const notes = [
    ...document.querySelectorAll('.select2-container--open .select2-results__message, .chosen-container.chosen-with-drop .chosen-results .no-results'),
  ].filter((m) => getComputedStyle(m).display !== 'none').map((m) => clean(m.innerText, 60)).filter(Boolean);
  return {
    url: location.href,
    title: document.title,
    scroll: Math.round(se.scrollTop) + '/' + Math.max(0, Math.round(se.scrollHeight - innerHeight)),
    elements: els.map((el, i) => '[' + i + '] ' + describe(el)),
    notes,
    text,
  };
}

function chosenSearching() {
  for (const input of document.querySelectorAll('.chosen-container.chosen-with-drop .chosen-search input, .chosen-container.chosen-with-drop .chosen-choices .search-field input')) {
    const bg = (input.style && (input.style.backgroundImage || input.style.background)) || '';
    if (/url\(/i.test(bg) || /(loading|loader|spinner)/i.test(bg)) return true;
  }
  return false;
}

// Whether the page is still busy: loading, an open dropdown still searching, or the DOM changed recently.
function pageState() {
  const jqueryBusy = !!(window.jQuery && window.jQuery.active > 0 && performance.now() < (window.__vbWaitJqueryUntil || 0));
  return {
    ready: document.readyState,
    quietMs: Math.round(performance.now() - window.__vbLastChange),
    searching: !!document.querySelector('.select2-container--open .loading-results, [aria-busy="true"]') || chosenSearching() || jqueryBusy,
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
  const isChosenOpt = !!(el.matches && el.matches('.chosen-results li.active-result'));
  if (!isChosenOpt) el.focus({ preventScroll: true });
  if (isChosenOpt || el.getAttribute('role') === 'option') {
    // Picking a dropdown option often triggers dependent AJAX loads (e.g. issues for a title).
    window.__vbWaitJqueryUntil = performance.now() + 3000;
  }
  // Some sites (select2, chosen among them) listen for pointer/mouse events rather than click.
  for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup']) {
    el.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, view: window }));
  }
  if (!isChosenOpt && el.isConnected) el.click();
  tap();
  return 'clicked "' + what + '"';
}

// ── The assistant's hands on the page ──────────────────────────────────────────
// While the assistant acts, the page glows at its edge and its own cursor glides onto what it
// clicks or types into, with a ring around it. All of it lives in one host node at the end of
// <html> with a closed shadow root: the pointer goes through it (pointer-events: none, held by an
// inline !important no page stylesheet outranks), so the user's clicks, elementFromPoint and the
// snapshot never meet it; it has no text; and after it's added nothing outside the shadow root
// changes, so pageState's MutationObserver never sees it move. It's built node by node and styled
// with a constructed sheet, so a strict style CSP or Trusted Types don't stop it; anything a page
// broke in the drawing never stops the action itself. Its state is in window.__vbHands.
const HANDS_CSS = `
* { pointer-events: none !important; box-sizing: border-box; }
.glow { position: fixed; inset: 0; opacity: 0; transition: opacity .25s ease;
  box-shadow: inset 0 0 0 2px rgba(123,92,255,.9), inset 0 0 0 4px rgba(127,227,255,.35),
    inset 0 0 34px 8px rgba(106,76,245,.32), inset 0 0 110px 16px rgba(79,141,255,.16); }
.glow.on { opacity: 1; animation: breathe 2.4s ease-in-out infinite; }
@keyframes breathe { 50% { opacity: .7; } }
.ring { position: fixed; left: 0; top: 0; opacity: 0; transition: opacity .18s ease;
  box-shadow: 0 0 0 2px rgba(127,227,255,.95), 0 0 0 6px rgba(123,92,255,.28), 0 0 22px 6px rgba(106,76,245,.35); }
.cursor { position: fixed; left: 0; top: 0; width: 26px; height: 26px; opacity: 0; transition: opacity .15s ease;
  filter: drop-shadow(0 2px 3px rgba(27,18,80,.4)); }
@media (prefers-reduced-motion: reduce) { .glow.on { animation: none; } }`;
const CURSOR_PATHS = [
  { d: 'M3 2.5V20l4.6-4.2 3.2 7.2 3.2-1.4-3.1-7 6.3-.4z', fill: '#5b5cff', stroke: '#fff', 'stroke-width': '1.6', 'stroke-linejoin': 'round' },
  { d: 'M5 6.6v9l2.4-2.2', fill: 'none', stroke: '#9fe8ff', 'stroke-width': '1.2', 'stroke-linecap': 'round' },
];

function hands() {
  const h = window.__vbHands;
  if (h && h.host.isConnected) return h;
  const host = document.createElement('vb-assistant');
  // Nowhere to draw (an SVG or XML document): the caller acts without the show.
  if (!document.documentElement || !(host instanceof HTMLElement)) throw new Error('no page to draw on');
  host.setAttribute('aria-hidden', 'true');
  host.style.cssText = 'all:initial!important;display:block!important;position:fixed!important;inset:0!important;z-index:2147483647!important;pointer-events:none!important;contain:strict!important';
  const root = host.attachShadow({ mode: 'closed' });
  try {
    const sheet = new CSSStyleSheet();
    sheet.replaceSync(HANDS_CSS);
    root.adoptedStyleSheets = [sheet];
  } catch (e) {
    const style = document.createElement('style');
    style.textContent = HANDS_CSS;
    root.append(style);
  }
  const div = (cls) => Object.assign(document.createElement('div'), { className: cls });
  const svgNode = (tag, attrs) => {
    const n = document.createElementNS('http://www.w3.org/2000/svg', tag);
    for (const k in attrs) n.setAttribute(k, attrs[k]);
    return n;
  };
  // Sized in its attributes too, so even unstyled it stays a cursor.
  const cursor = svgNode('svg', { class: 'cursor', viewBox: '0 0 26 26', width: '26', height: '26' });
  for (const p of CURSOR_PATHS) cursor.append(svgNode('path', p));
  const glow = div('glow');
  const ring = div('ring');
  root.append(glow, ring, cursor);
  document.documentElement.appendChild(host);
  // A page that dropped the old node (re-rendering <html>) doesn't undo you taking over.
  const fresh = { host, glow, ring, cursor, x: null, y: null, active: false, color: null, tookOver: !!(h && h.tookOver) };
  window.__vbHands = fresh;
  // So the end of a request can let go of every tab without loading these helpers into each one.
  window.__vbRelease = release;
  if (!window.__vbTakeOver) {
    // You take over: your own click or key press in the page (a pointer, the keyboard, or VoiceOver,
    // whose press is a click with no pointerdown; never the page's script or the assistant's
    // synthetic events) puts its hands down, and the request stops at its next step.
    window.__vbTakeOver = (e) => {
      const now = window.__vbHands;
      if (e.isTrusted && now && now.active) {
        now.tookOver = true;
        lift(now);
      }
    };
    for (const type of ['pointerdown', 'keydown', 'click']) addEventListener(type, window.__vbTakeOver, true);
  }
  return fresh;
}

function lift(h) {
  h.active = false;
  h.glow.classList.remove('on');
  h.ring.style.opacity = '0';
  h.cursor.style.opacity = '0';
}

function reducedMotion() {
  try {
    return matchMedia('(prefers-reduced-motion: reduce)').matches;
  } catch (e) {
    return true;
  }
}

function parseHex(hex) {
  if (typeof hex !== 'string') return null;
  const m = hex.trim().match(/^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i);
  return m ? [parseInt(m[1], 16), parseInt(m[2], 16), parseInt(m[3], 16)] : null;
}

// Colors the page glow, target ring and assistant cursor for the tab's persona (`#rrggbb`),
// or resets them to the default Skipper palette when there is only one persona.
function paintHands(h, color) {
  const rgb = parseHex(color);
  const next = rgb ? color.trim().toLowerCase() : null;
  if (h.color === next) return;
  h.color = next;
  const [body, glint] = h.cursor.children;
  if (!rgb) {
    h.glow.style.boxShadow = '';
    h.ring.style.boxShadow = '';
    h.cursor.style.filter = '';
    body.setAttribute('fill', CURSOR_PATHS[0].fill);
    glint.setAttribute('stroke', CURSOR_PATHS[1].stroke);
    return;
  }
  const [r, g, b] = rgb;
  const hi = rgb.map((c) => Math.round(c + (255 - c) * 0.55));
  const dk = rgb.map((c) => Math.round(c * 0.3));
  h.glow.style.boxShadow =
    'inset 0 0 0 2px rgba(' + r + ',' + g + ',' + b + ',.9),' +
    'inset 0 0 0 4px rgba(' + hi[0] + ',' + hi[1] + ',' + hi[2] + ',.4),' +
    'inset 0 0 34px 8px rgba(' + r + ',' + g + ',' + b + ',.32),' +
    'inset 0 0 110px 16px rgba(' + r + ',' + g + ',' + b + ',.16)';
  h.ring.style.boxShadow =
    '0 0 0 2px rgba(' + hi[0] + ',' + hi[1] + ',' + hi[2] + ',.95),' +
    '0 0 0 6px rgba(' + r + ',' + g + ',' + b + ',.28),' +
    '0 0 22px 6px rgba(' + r + ',' + g + ',' + b + ',.35)';
  h.cursor.style.filter = 'drop-shadow(0 2px 3px rgba(' + dk[0] + ',' + dk[1] + ',' + dk[2] + ',.45))';
  body.setAttribute('fill', next);
  glint.setAttribute('stroke', 'rgb(' + hi[0] + ',' + hi[1] + ',' + hi[2] + ')');
}

// Before each action: the glow, and for element i its cursor gliding there and a ring around it.
// `color` (optional `#rrggbb`) tints the glow, ring and cursor for the tab's persona.
// Returns how long to wait before acting, or -1 when you took over since the assistant began.
function aim(i, color) {
  if (tookOver()) return -1;
  let h;
  try {
    h = hands();
  } catch (e) {
    return 0;
  }
  paintHands(h, color);
  h.active = true;
  h.glow.classList.add('on');
  if (i == null) return 0;
  const el = target(i);
  try {
    return glide(h, el);
  } catch (e) {
    return 0;
  }
}

function glide(h, el) {
  el.scrollIntoView({ block: 'center', inline: 'center' });
  const r = el.getBoundingClientRect();
  const x = Math.min(Math.max(r.left + r.width / 2, 4), innerWidth - 4);
  const y = Math.min(Math.max(r.top + r.height / 2, 4), innerHeight - 4);
  const pad = 4;
  const radius = Math.min(parseFloat(getComputedStyle(el).borderTopLeftRadius) || 6, r.height / 2) + pad;
  Object.assign(h.ring.style, { width: r.width + 2 * pad + 'px', height: r.height + 2 * pad + 'px', borderRadius: radius + 'px',
    transform: 'translate(' + (r.left - pad) + 'px,' + (r.top - pad) + 'px)', transitionDelay: '0s', opacity: '1' });
  // The first time, it drifts in from below and to the right, toward where you are.
  const from = h.x == null ? [x + 60, y + 80] : [h.x, h.y];
  // 200 ms for the next field down a form, up to 320 ms across the page: short, so it stays fast.
  const ms = Math.round(200 + Math.min(120, Math.hypot(x - from[0], y - from[1]) * 0.3));
  const to = 'translate(' + x + 'px,' + y + 'px)';
  h.cursor.style.transform = to;
  h.cursor.style.opacity = '1';
  h.x = x;
  h.y = y;
  // With Reduce Motion it doesn't travel; the ring still fades in before the action.
  if (reducedMotion()) return 120;
  h.cursor.animate([{ transform: 'translate(' + from[0] + 'px,' + from[1] + 'px)' }, { transform: to }], { duration: ms, easing: 'cubic-bezier(.3,.7,.2,1)' });
  return ms;
}

// Whether you clicked or typed in the page since the assistant put its hands on it.
function tookOver() {
  return !!(window.__vbHands && window.__vbHands.tookOver);
}

// The click or keystroke landing: the cursor presses and the ring lets go. Only for show.
function tap() {
  const h = window.__vbHands;
  if (!h || !h.active) return;
  try {
    Object.assign(h.ring.style, { transitionDelay: '.45s', opacity: '0' });
    if (!reducedMotion()) h.cursor.animate([{ scale: '1' }, { scale: '.82' }, { scale: '1' }], { duration: 220, easing: 'ease-out' });
  } catch (e) {
    // A page that broke animate() just gets no press.
  }
}

// The request ended, or you stopped it: everything fades out and the next request starts fresh.
function release() {
  const h = window.__vbHands;
  if (h) {
    lift(h);
    h.tookOver = false;
    h.x = h.y = null;
  }
  return 'released';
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

function pickSelectOption(select, text, what) {
  const want = norm(text);
  const opts = realSelectOptions(select);
  const opt = opts.find((o) => norm(o.text) === want || norm(o.value) === want) ||
    opts.find((o) => norm(o.text).startsWith(want)) || opts.find((o) => norm(o.text).includes(want));
  if (!opt) throw new Error('no option matching "' + text + '" in ' + what);
  setValue(select, opt.value);
  return opt;
}

function triggerSearchKeyup(box, text) {
  const last = text.slice(-1) || 'a';
  const code = last.toUpperCase().charCodeAt(0);
  box.dispatchEvent(new KeyboardEvent('keyup', { bubbles: true, key: last, keyCode: code, which: code }));
}

function typeText(i, text, submit) {
  const el = target(i);
  const what = nameOf(el);
  el.scrollIntoView({ block: 'center' });
  tap();

  // select2: open it and type into its search box; the results show up in the next page state.
  const s2 = select2Of(el);
  if (s2) {
    if (window.jQuery) window.jQuery(s2).select2('open');
    else click(i);
    const box = document.querySelector('.select2-container--open .select2-search__field');
    if (!box) throw new Error('the dropdown did not open');
    box.focus();
    setValue(box, text);
    triggerSearchKeyup(box, text);
    return 'searched ' + what + ' for "' + text + '"; pick from the results';
  }

  // jQuery Chosen: static single-selects pick directly; AJAX and multi-selects open and search.
  const ch = chosenOf(el);
  if (ch) {
    if (ch.disabled) throw new Error(what + ' is disabled');
    if (!ch.multiple && !isAjaxChosen(ch)) {
      const opt = pickSelectOption(ch, text, what);
      if (window.jQuery) window.jQuery(ch).trigger('chosen:updated');
      window.__vbWaitJqueryUntil = performance.now() + 3000;
      return what + ': ' + opt.text;
    }
    const container = el.closest('.chosen-container');
    if (!container.classList.contains('chosen-with-drop')) {
      el.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, cancelable: true, view: window }));
      if (!container.classList.contains('chosen-with-drop') && window.jQuery) {
        window.jQuery(ch).trigger('chosen:open');
      }
    }
    const box = container.querySelector('.chosen-search input, .chosen-choices .search-field input');
    if (!box) throw new Error('the dropdown did not open');
    box.focus();
    setValue(box, text);
    triggerSearchKeyup(box, text);
    if (ch.classList.contains('chosen-ajax')) {
      window.__vbWaitJqueryUntil = performance.now() + 2500;
    }
    return 'searched ' + what + ' for "' + text + '"; pick from the results';
  }

  // Native dropdown: choose the option that best matches what was said.
  if (el instanceof HTMLSelectElement) {
    el.focus();
    const opt = pickSelectOption(el, text, what);
    return what + ': ' + opt.text;
  }

  el.focus();
  if (el.isContentEditable) {
    document.execCommand('selectAll');
    document.execCommand('insertText', false, text);
  } else {
    setValue(el, text);
  }
  // If the model typed directly into an already-open Chosen/Select2 search box, fire keyup so AJAX search runs.
  if (chosenSearchInput(el) || el.classList.contains('select2-search__field')) {
    triggerSearchKeyup(el, text);
    window.__vbWaitJqueryUntil = performance.now() + 2500;
    return 'searched ' + what + ' for "' + text + '"; pick from the results';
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
  const before = Math.round(box.scrollTop);
  const max = Math.max(0, Math.round(box.scrollHeight - box.clientHeight));
  box.scrollBy({ top: by, behavior: 'instant' });
  const after = Math.round(box.scrollTop);
  if (after === before) {
    if (direction === 'down' || direction === 'bottom') return 'already at the bottom of the page';
    if (direction === 'up' || direction === 'top') return 'already at the top of the page';
  }
  if ((direction === 'down' || direction === 'bottom') && after >= max - 2 && max > 0) {
    return 'scrolled to bottom';
  }
  if ((direction === 'up' || direction === 'top') && after <= 2) {
    return 'scrolled to top';
  }
  return 'scrolled ' + direction;
}

// Whether the visible page has a password field (a login form worth offering to fill), and
// whether all visible password fields are currently empty and free of error/invalid indicators
// (used to tell a cleared password-change form apart from a failed submission).
function loginForm() {
  const pws = visiblePasswords();
  const fieldInvalid = pws.some((el) => el.getAttribute('aria-invalid') === 'true');
  const formAlert = pws.length > 0 && hasVisibleFormError(document);
  return {
    hasPassword: pws.length > 0,
    allEmpty: pws.every((el) => !el.value),
    invalid: fieldInvalid || formAlert,
  };
}

function hasVisibleFormError(scope) {
  const sel = '[role="alert"], [aria-live="assertive"], .flash-error, .alert-danger, .form-error, .error';
  const ok = /\b(updated|changed|saved|success|atualizad[oa]s?|alterad[oa]s?|salv[oa]s?|sucesso)\b/i;
  const neg = /\b(not|couldn['’]?t|failed|unable|error|invalid|wrong|n[aã]o|erro|inv[aá]lid[oa]|incorret[oa])\b/i;
  for (const el of scope.querySelectorAll(sel)) {
    if (!visible(el)) continue;
    const txt = (el.innerText || '').trim();
    if (!txt) continue;
    if (el.matches('.flash-error, .alert-danger, .form-error, .error') || neg.test(txt) || !ok.test(txt)) return true;
  }
  return false;
}

function visiblePasswords() {
  return [...document.querySelectorAll('input')].filter((el) => (el.type === 'password' || el.__vbSecret) && !el.disabled && visible(el));
}

function visiblePassword() {
  return visiblePasswords()[0];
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
