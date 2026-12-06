#!/usr/bin/env python3
"""Lists the user-visible string literals in src/ that don't come from the catalog (src/i18n/).

A string is user-visible when it is passed straight to a call that draws or reports text: Rune's
`text(`, the `label(`, `.label(`, `.help(` and `.placeholder(` builders, the Settings helpers
(`heading(`, `note(`, `setting(`, `push_button(`, ...), menu items, `set_status(`, `.status(`,
`.log(` and `add_log(`, either as a literal or as the format string of a `format!`. Test modules
(from the first `#[cfg(test)]` on), comments and the model's prompts are skipped.

    scripts/i18n-audit.py            list them, exit 0
    scripts/i18n-audit.py --strict   exit 1 when there are any (for a CI step)

Intentionally English strings (a product name, a log line for developers) go in ALLOWED.
"""
import re
import sys
from pathlib import Path

SRC = Path(__file__).resolve().parent.parent / "src"

CALLS = [
    "text", "label", ".label", ".help", ".placeholder", "heading", "note", "setting", "push_button", "small_button",
    "icon_button", "button", "section_title", "choice", "popup", "field", "MenuItem::new", "MenuItem::about",
    "MenuItem::submenu", "MenuItem::with_action", "item", "set_status", "status", ".status", ".log", "add_log",
    "tool_button", "chip", "seg",
]

# Never shown to a person, or the same in every language. The menu names are English keys that
# `rune_label` (src/main.rs) shows in the interface language.
ALLOWED = {"Hail", "OpenRouter", "Skipper", "File", "Edit", "View", "History", "Voice", "Window"}

# `fn text(` etc. are definitions, not calls.
CALL_RE = re.compile(r"(?<![\w.])(?:%s)\(|\.(?:%s)\(" % ("|".join(re.escape(c) for c in CALLS if not c.startswith(".")), "|".join(re.escape(c[1:]) for c in CALLS if c.startswith("."))))


def strip_comments(src: str) -> str:
    """Blanks `//` comments and keeps everything else (including strings) at the same offsets."""
    out, i, n = [], 0, len(src)
    while i < n:
        c = src[i]
        if c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            out.append(src[i : j + 1])
            i = j + 1
        elif src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
        else:
            out.append(c)
            i += 1
    return "".join(out)


def args_of(src: str, open_at: int):
    """The top-level arguments of the call whose `(` is at `open_at`, as (offset, text)."""
    depth, i, start, args = 0, open_at, open_at + 1, []
    while i < len(src):
        c = src[i]
        if c == '"':
            i += 1
            while src[i] != '"':
                i += 2 if src[i] == "\\" else 1
        elif c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth == 0:
                args.append((start, src[start:i]))
                return args
        elif c == "," and depth == 1:
            args.append((start, src[start:i]))
            start = i + 1
        i += 1
    return args


LITERAL = re.compile(r'^\s*(?:Some\(\s*)?(?:format!\(\s*)?"((?:[^"\\]|\\.)*)"')


def visible(text: str) -> bool:
    words = re.sub(r"\{[^}]*\}", "", text)
    # `sidebar`, `prev-tab`, `provider/model`, `cmd+t`: element keys, ids, shortcuts and formats are not words.
    if re.fullmatch(r"[a-z0-9_./\-+]+", words):
        return False
    return bool(re.search(r"[A-Za-z]{2,}", words)) and words.strip() not in ALLOWED


def audit(path: Path):
    src = path.read_text(encoding="utf-8")
    cut = src.find("#[cfg(test)]")
    src = strip_comments(src if cut < 0 else src[:cut])
    for m in CALL_RE.finditer(src):
        # The Rust keyword position: skip `fn text(`.
        before = src[max(0, m.start() - 4) : m.start()]
        if before.endswith("fn "):
            continue
        for offset, arg in args_of(src, m.end() - 1):
            lit = LITERAL.match(arg)
            if lit and visible(lit.group(1)):
                line = src.count("\n", 0, offset + arg.index('"')) + 1
                yield line, lit.group(1)


def main() -> int:
    found = 0
    for path in sorted(SRC.rglob("*.rs")):
        if "i18n" in path.parts[-2:] or path.name == "i18n.rs":
            continue
        for line, text in audit(path):
            print(f"{path.relative_to(SRC.parent)}:{line}: {text!r}")
            found += 1
    print(f"{found} string(s) not in the catalog", file=sys.stderr)
    return 1 if found and "--strict" in sys.argv else 0


if __name__ == "__main__":
    sys.exit(main())
