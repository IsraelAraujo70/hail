#!/usr/bin/env node
// Checks the light and dark color tokens of the app's pages against WCAG 2.2 contrast minimums:
// body text 4.5:1, secondary text 4.5:1, tertiary text (placeholders, hints) 3:1.
// Translucent tokens are composited over the surface they sit on; the window's vibrancy is
// approximated by the measured color behind the chrome (light #e9e9eb, dark #262628).
// Run: node scripts/check-contrast.mjs   (exits 1 on a failure)
import { readFileSync } from 'node:fs';

const BEHIND = { light: [233, 233, 235], dark: [38, 38, 40] };

function tokens(css, dark) {
  const blocks = [...css.matchAll(/:root\s*{([^}]*)}/g)].map((m) => m[1]);
  const vars = {};
  const read = (b) => { for (const [, k, v] of b.matchAll(/--([\w-]+):\s*([^;]+);/g)) vars[k] = v.trim(); };
  read(blocks[0]);
  if (dark && blocks[1]) read(blocks[1]);
  return vars;
}

function color(v) {
  let m = v.match(/^#([0-9a-f]{6})$/i);
  if (m) return [...[0, 2, 4].map((i) => parseInt(m[1].slice(i, i + 2), 16)), 1];
  m = v.match(/^rgba?\(([^)]+)\)$/);
  if (m) { const p = m[1].split(',').map(Number); return [p[0], p[1], p[2], p[3] ?? 1]; }
  return null;
}

const over = (top, base) => top.slice(0, 3).map((c, i) => c * top[3] + base[i] * (1 - top[3]));
const lum = (rgb) => {
  const [r, g, b] = rgb.map((c) => { c /= 255; return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4; });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
};
const ratio = (a, b) => { const [x, y] = [lum(a), lum(b)].sort((p, q) => q - p); return (x + 0.05) / (y + 0.05); };

// Which text tokens sit on which surfaces, per page.
const PAGES = {
  'src/chrome.html': { surfaces: ['', 'panel', 'field', 'bubble', 'popover'], texts: { text: 4.5, 'text-2': 4.5, 'text-3': 3 } },
  'src/settings.html': { surfaces: ['', 'group', 'field'], texts: { text: 4.5, 'text-2': 4.5 } },
  'src/hud.html': { surfaces: ['bg'], texts: { text: 4.5, 'text-2': 4.5 } },
};

let failed = 0;
for (const [file, { surfaces, texts }] of Object.entries(PAGES)) {
  const css = readFileSync(new URL('../' + file, import.meta.url), 'utf8');
  for (const mode of ['light', 'dark']) {
    const v = tokens(css, mode === 'dark');
    // Dark pages tint the vibrancy behind them (html background) before anything else draws.
    const tint = mode === 'dark' && css.match(/html\s*{\s*background:\s*(rgba\([^)]+\))\s*!important/);
    const behind = tint ? over(color(tint[1]), BEHIND[mode]) : BEHIND[mode];
    for (const s of surfaces) {
      const surface = s && v[s] ? over(color(v[s]), behind) : behind;
      for (const [t, min] of Object.entries(texts)) {
        if (!v[t]) continue;
        const r = ratio(over(color(v[t]), surface), surface);
        const ok = r >= min;
        if (!ok) failed++;
        if (!ok || process.argv.includes('-v')) console.log(`${ok ? 'ok  ' : 'FAIL'} ${file} ${mode} --${t} on ${s || 'window'}: ${r.toFixed(2)} (min ${min})`);
      }
    }
  }
}
console.log(failed ? `${failed} contrast failure(s)` : 'all text tokens meet their contrast minimums');
process.exit(failed ? 1 : 0);
