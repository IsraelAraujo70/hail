// Helpers evaluated inside the page. Each call from Rust wraps this file and one expression in
// a function, so nothing leaks into the page between calls except `window.__vbEls`.
const INTERACTIVE = 'a[href], button, input:not([type=hidden]), textarea, select, summary, [contenteditable=""], [contenteditable=true], [role=button], [role=link], [role=tab], [role=menuitem], [role=checkbox], [role=radio], [role=switch], [role=option], [role=textbox], [role=searchbox], [role=combobox], [onclick], [tabindex]:not([tabindex="-1"])';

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

function describe(el) {
  const tag = el.tagName.toLowerCase();
  const role = el.getAttribute('role');
  const type = el.getAttribute('type');
  let kind = role || (tag === 'a' ? 'link' : tag === 'input' ? 'input' + (type ? '[' + type + ']' : '') : tag);
  const label = clean(
    el.getAttribute('aria-label') || el.innerText || el.getAttribute('placeholder') || el.getAttribute('title') ||
      el.getAttribute('alt') || (el.querySelector && el.querySelector('img[alt]')?.getAttribute('alt')) ||
      el.getAttribute('name') || '',
    80,
  );
  let extra = '';
  if ('value' in el && el.value && tag !== 'button' && type !== 'submit') extra += ' value="' + clean(el.value, 40) + '"';
  if (el.checked) extra += ' checked';
  if (el.disabled) extra += ' disabled';
  if (document.activeElement === el) extra += ' focused';
  return kind + ' "' + label + '"' + extra;
}

function snapshot() {
  const seen = new Set();
  const els = [];
  for (const el of document.querySelectorAll(INTERACTIVE)) {
    if (els.length >= 180) break;
    if (!visible(el)) continue;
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
  return {
    url: location.href,
    title: document.title,
    scroll: Math.round(se.scrollTop) + '/' + Math.max(0, Math.round(se.scrollHeight - innerHeight)),
    elements: els.map((el, i) => '[' + i + '] ' + describe(el)),
    text,
  };
}

function target(i) {
  const el = (window.__vbEls || [])[i];
  if (!el || !el.isConnected) throw new Error('element ' + i + ' is gone; the page changed');
  return el;
}

function click(i) {
  const el = target(i);
  const what = describe(el);
  el.scrollIntoView({ block: 'center', inline: 'center' });
  el.focus({ preventScroll: true });
  // Some sites listen for pointer events rather than click.
  for (const type of ['pointerdown', 'mousedown', 'pointerup', 'mouseup']) {
    el.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, view: window }));
  }
  el.click();
  return 'clicked ' + what;
}

function key(el, name) {
  const codes = { Enter: 13, Escape: 27, Tab: 9, ArrowDown: 40, ArrowUp: 38, ArrowLeft: 37, ArrowRight: 39, Backspace: 8, ' ': 32 };
  const init = { key: name, code: name, keyCode: codes[name] || 0, which: codes[name] || 0, bubbles: true, cancelable: true };
  const down = el.dispatchEvent(new KeyboardEvent('keydown', init));
  el.dispatchEvent(new KeyboardEvent('keypress', init));
  el.dispatchEvent(new KeyboardEvent('keyup', init));
  return down; // false when the page handled it
}

function typeText(i, text, submit) {
  const el = target(i);
  const what = describe(el);
  el.scrollIntoView({ block: 'center' });
  el.focus();
  if (el.isContentEditable) {
    document.execCommand('selectAll');
    document.execCommand('insertText', false, text);
  } else {
    // Go through the native setter so React and friends see the change.
    const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : el instanceof HTMLSelectElement ? HTMLSelectElement.prototype : HTMLInputElement.prototype;
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, text);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  }
  if (submit) {
    const unhandled = key(el, 'Enter');
    if (unhandled && el.form) {
      el.form.requestSubmit ? el.form.requestSubmit() : el.form.submit();
    }
  }
  return 'typed into ' + what + (submit ? ' and pressed Enter' : '');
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
