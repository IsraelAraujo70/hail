// Runs at document start in the main frame (web.rs). Watches login, sign-up and password-change
// submissions and reports the submitted username and password straight to the app over wry's IPC.
// The per-webview token filters accidental IPC noise; the real security boundary is that Rust
// derives the origin natively from WebKit and always requires explicit user confirmation to save.
// Nothing here writes to console, storage or window, so passwords never reach the model, the
// conversation or a log.
(() => {
  const TOKEN = '__VB_IPC_TOKEN__';
  const post = window.ipc && typeof window.ipc.postMessage === 'function' ? window.ipc.postMessage : null;
  if (!post) return;
  const stringify = JSON.stringify;
  let lastKey = '';
  let lastAt = 0;

  function isVisible(el) {
    if (!el || el.disabled) return false;
    const r = el.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) return false;
    const s = getComputedStyle(el);
    return s.visibility !== 'hidden' && s.display !== 'none' && Number(s.opacity) !== 0;
  }

  function isNewPassword(el) {
    const ac = (el.getAttribute('autocomplete') || '').toLowerCase();
    return ac.split(/\s+/).includes('new-password');
  }

  function passwordFields(scope) {
    return [...scope.querySelectorAll('input')].filter(
      (el) => (el.type === 'password' || el.__vbSecret) && isVisible(el) && typeof el.value === 'string' && el.value.length > 0,
    );
  }

  function pickPassword(fields) {
    if (!fields.length) return null;
    // Sign-up or change-password forms mark the new password with autocomplete="new-password".
    const newPw = fields.find(isNewPassword);
    return newPw || fields[fields.length - 1];
  }

  function pickUsername(scope, pw, allowUnowned) {
    const inputs = [...scope.querySelectorAll('input')].filter(
      (el) => !el.disabled && el !== pw && el.type !== 'password' && !el.__vbSecret && (allowUnowned ? el.form === null : el.form === pw.form),
    );
    const hasAc = (el) => {
      const ac = (el.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
      return ac.includes('username') || ac.includes('email');
    };
    const visibleAc = inputs.find((el) => isVisible(el) && hasAc(el) && el.value.trim());
    if (visibleAc) return visibleAc.value.trim();

    // Reverse of fillLogin (page.js): nearest visible text/email/tel/search/url input before the password.
    const before = inputs.filter(
      (el) => isVisible(el) && (el.compareDocumentPosition(pw) & Node.DOCUMENT_POSITION_FOLLOWING) && /^(text|email|tel|search|url)?$/i.test(el.type || ''),
    );
    const nearest = before.reverse().find((el) => el.value.trim());
    if (nearest) return nearest.value.trim();

    // Two-step sign-in pages often keep the username from step 1 in a hidden input.
    const hiddenAc = inputs.find((el) => hasAc(el) && el.value.trim());
    return hiddenAc ? hiddenAc.value.trim() : '';
  }

  function isCurrentPassword(el) {
    const ac = (el.getAttribute('autocomplete') || '').toLowerCase();
    return ac.split(/\s+/).includes('current-password');
  }

  function capture(scope) {
    if (location.protocol !== 'http:' && location.protocol !== 'https:') return;
    const fields = passwordFields(scope);
    const pw = pickPassword(fields);
    if (!pw) return;
    for (const f of fields) f.__vbSecret = true;
    // True only when the form has a new-password field AND a distinct current-password field
    // (not a sign-up form whose confirm-password input simply repeats the new password).
    const change =
      fields.some(isNewPassword) &&
      fields.some((el) => el !== pw && (isCurrentPassword(el) || (!isNewPassword(el) && el.value !== pw.value)));
    const username = pickUsername(scope, pw, false) || (pw.form ? pickUsername(document, pw, true) : '');
    const password = pw.value;
    const now = performance.now();
    const key = username + '\0' + password + '\0' + (change ? '1' : '0');
    if (key === lastKey && now - lastAt < 150) return;
    lastKey = key;
    lastAt = now;
    try {
      post(stringify({ token: TOKEN, kind: 'login_submit', username, password, change }));
    } catch (_) {}
  }

  const NON_SUBMIT_RE = /\b(cancel|close|dismiss|back|forgot|reset|show|hide|reveal|toggle|cancelar|fechar|voltar|esqueci|mostrar|ocultar)\b/i;

  function isNonSubmitButton(btn) {
    if (btn.hasAttribute('aria-pressed') || btn.getAttribute('aria-expanded') != null) return true;
    const label = [btn.getAttribute('aria-label'), btn.getAttribute('title'), btn.innerText, btn.value].filter(Boolean).join(' ');
    return NON_SUBMIT_RE.test(label);
  }

  function isSubmitClick(btn, form) {
    if (btn.matches('input[type=submit], input[type=image]')) return true;
    if (btn.tagName === 'BUTTON' && btn.type === 'submit') {
      // Explicit type="submit" always counts (e.g. "Reset password"); an implicit <button> without
      // a type attribute is often a Show/Cancel button in React that calls preventDefault().
      return btn.hasAttribute('type') || !isNonSubmitButton(btn);
    }
    if (isNonSubmitButton(btn)) return false;
    // Inside a <form> that already has a real submit control, secondary buttons are never submissions.
    if (form instanceof HTMLFormElement) {
      if (form.querySelector('button:not([type]), button[type=submit], input[type=submit], input[type=image]')) {
        return false;
      }
    }
    // SPA forms without a submit control: walk up from the password field to the nearest container
    // holding a labeled non-dismiss button after it, and accept the first such primary button
    // (so "[Continue] [Create account]" or "[Sign in] [Sign in with Google]" captures the primary one).
    const root = form instanceof Element ? form : document;
    const pws = passwordFields(root);
    if (!pws.length) return false;
    const lastPw = pws[pws.length - 1];
    if (!(lastPw.compareDocumentPosition(btn) & Node.DOCUMENT_POSITION_FOLLOWING)) return false;
    const hasLabel = (el) =>
      ((el.innerText || el.textContent || el.value || el.getAttribute('aria-label') || el.getAttribute('title') || '').trim().length > 0);
    const buttonsAfter = (el) =>
      [...el.querySelectorAll('button:not([type=reset]), input[type=button], [role=button]')].filter(
        (b) => isVisible(b) && !isNonSubmitButton(b) && hasLabel(b) && (lastPw.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING),
      );
    let scope = form instanceof Element ? form : lastPw.parentElement;
    while (scope && scope !== document.body && scope !== document.documentElement && buttonsAfter(scope).length === 0) {
      scope = scope.parentElement;
    }
    const after = buttonsAfter(scope || document);
    return after.length > 0 && after[0] === btn;
  }

  function abandon() {
    if (location.protocol !== 'http:' && location.protocol !== 'https:') return;
    try {
      post(stringify({ token: TOKEN, kind: 'login_abandoned' }));
    } catch (_) {}
  }

  // Mark typed password fields early so a "Show password" toggle (type -> text) stays masked in
  // page.js snapshot() and visiblePasswords() without needing a click capture.
  document.addEventListener(
    'input',
    (e) => {
      const t = e.target instanceof HTMLInputElement ? e.target : null;
      if (t && t.type === 'password') t.__vbSecret = true;
    },
    true,
  );

  document.addEventListener(
    'submit',
    (e) => {
      const form = e.target instanceof HTMLFormElement ? e.target : document;
      capture(form);
    },
    true,
  );

  document.addEventListener(
    'click',
    (e) => {
      const t = e.target instanceof Element ? e.target : null;
      if (!t) return;
      const btn = t.closest('button:not([type=reset]), input[type=submit], input[type=image], input[type=button], [role=button]');
      if (btn) {
        const form = btn.form || btn.closest('form') || document;
        if (isSubmitClick(btn, form)) {
          capture(form);
        }
        return;
      }
      const link = t.closest('a[href]');
      if (link && passwordFields(document).length > 0) {
        abandon();
      }
    },
    true,
  );

  document.addEventListener(
    'keydown',
    (e) => {
      if (e.key !== 'Enter') return;
      const t = e.target instanceof HTMLInputElement ? e.target : null;
      if (!t) return;
      capture(t.form || document);
    },
    true,
  );
})();
