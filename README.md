<p align="center"><img src="packaging/icon.svg" width="128" height="128" alt=""></p>

<h1 align="center">Hail</h1>

<p align="center">A voice browser for the Mac. To hail a ship is to call out to it; you call this browser with your voice. You set the course; the assistant takes the helm.</p>

---

Say "open Hacker News", "search for flights to Lisbon", "open the second result", "what is this page about?" or "go back". It listens, reads the page you're on, and clicks, types and scrolls for you, or answers out loud.

It's a native Mac app, not Electron. It's written in Rust, its window is drawn on the GPU by [Rune](https://github.com/anomalyco/rune), and every page runs in the Mac's own WebKit. It looks like Safari on purpose: tabs on top or in a sidebar, a Start Page, a Settings window, light and dark themes. The assistant lives in the address bar while you talk, or in a chat panel on the right.

## Get it

1. Download `Hail-macOS.zip` from the [latest release](../../releases/latest) and unzip it.
2. Move **Hail** to Applications. The first time, right-click it → **Open** → **Open**, because it isn't notarized yet. After that it updates itself.
3. Allow the microphone when macOS asks.
4. Paste your [OpenRouter key](https://openrouter.ai/keys) in Settings → Assistant. Settings opens by itself the first time.
5. Optional: Settings → Import brings over your Chrome bookmarks, history, passwords and sign-ins.

## Talking to it

Out of the box it's always listening: speak normally, pause, and it acts when you stop. Settings → Voice has two other modes, both on a global shortcut (⌥Space by default, works from any app):

- **Toggle**: press the shortcut to start listening, press it again to stop.
- **Push to talk**: hold the shortcut while you speak. Letting go sends the request at once, without waiting for silence.

When it isn't listening, the mic is off and so is macOS's orange indicator.

There are two ways to follow along (Settings → Assistant):

- **Floating status**: while you talk, the address field shows one line: listening, what it heard, then the answer. Click it for the whole conversation.
- **Side panel** (⇧⌘A): a chat on the right where you can also type requests and read everything it heard, did and said.

| Say | It does |
| --- | --- |
| "open hacker news" / "go to gmail" | opens the site |
| "search for …" | a Google search, or the site's own search box when you name it |
| "click sign in" / "open the second result" | clicks what you mean |
| "type hello world" / "search the page for …" | types into the field |
| "scroll down" / "go to the top" / "go back" | moves around |
| "what does this page say?" / "read the first headline" | answers out loud |
| "open YouTube in a new tab" / "switch to tab two" / "close this tab" | tabs |
| "open Gmail as Work" / "open this in Personal" | opens it in a tab of that persona |
| "move this tab to Personal" | reopens the page there and closes this one; says "Reopened in Personal. You may need to sign in." |
| "switch to Work" / "show my work stuff" | goes to that persona's last tab |
| "which account is this?" | names the tab's persona and, when the page shows it, who you're signed in as |
| "sign me in" | fills from the tab's persona; says the account and source |
| "sign me in as work" (in a Personal tab) | opens the page in Work, fills there |
| "use my personal password here" | shows the cross-persona confirmation; "yes, fill here" confirms |
| "create a work persona" | opens Settings → Personas with the name filled in |
| "stop" / "cancel" | stops what it's doing |
| "stop listening" | turns the mic off; the mic button or the shortcut turns it back on, and a muted mic stays muted after a relaunch |

It ignores background talk that it can tell isn't meant for it.

### Filling forms by voice

Dictate fields by name, one or several per sentence; "next" saves:

> "Title code F A N" → searches the title dropdown, shows FAN1…FAN4 and asks *"Which Fantastic Four?"*
> "Fantastic Four 1998" (or "fan two") → picks FAN2
> "Issue number twelve" · "grade nine point eight" · "price twenty five dollars"
> "Issue forty two, grade nine point four, price eighteen dollars fifty" (all at once works too)
> "Next" → clicks Save & next

When a partial code matches several titles, it asks instead of guessing and leaves the list open until you pick one. Spoken numbers become digits. Searchable dropdowns (select2) and plain ones both work. If your site uses its own words (say "next" should click "Commit row"), write that under **Notes for the assistant** in Settings.

`examples/stock-entry/` is a stand-in stock-entry form to try this on: run `python3 examples/stock-entry/server.py 8765`, then `cargo run -- --url http://127.0.0.1:8765/`. `tests/fixtures/stock/*.wav` replays a three-comic session against it.

## Your passwords stay yours

- The assistant reads the page as its buttons, links, fields and visible text. A password field reaches it only as "filled" or "empty", never its value.
- It never types passwords or card numbers itself. "Sign me in" and the key button in the address bar fill the password saved for that exact site, from the macOS Keychain, straight into the page. The app and the page both check the site's origin first. The model only learns that a password was filled.
- Web pages can't send the assistant requests. Only the Start Page's own suggestion chips can.
- Voice detection runs on the Mac and learns the room's noise, so only your speech is sent off to be transcribed.
- Settings live in `~/Library/Application Support/voice-browser/config.json`, readable only by you, and saved passwords in one Keychain item (`dev.voicebrowser.app.logins`). `OPENROUTER_API_KEY` and `GEMINI_API_KEY` in the environment override the saved keys.

## The browser

- **Tabs** on top like Safari, or in a sidebar that folds into a strip of site icons, like Chrome (Settings → General). Drag tabs to reorder them, and reopen the last session's tabs on launch (configurable in Settings → General). ⌘T, ⌘W, ⌘1–9, ⌃Tab, ⌘L, and ⌘B for the sidebar.
- **Start Page** with your Favorites and the sites you visit most. The address bar suggests from history and favorites.
- **Import from Chrome** (Settings → Import): bookmarks, history, saved passwords (into the Keychain) and sign-ins (cookies), from any Chrome profile. macOS asks once before the app can read "Chrome Safe Storage".
- **Appearance**: follow the system, or always light or dark, with the macOS accent colors.
- **Language**: the interface (menus, toolbar, sidebar, assistant panel, Settings, Start Page) is in English or Português (Brasil). It follows the macOS language by default; Settings → General → Language picks one, and the window changes at once. The assistant keeps answering in the language you speak. Every word of the interface lives in one catalog, `src/i18n/en.rs` and `src/i18n/pt.rs`, looked up with `tr("key")`; `cargo test` fails on a key missing in either language or never used, and `scripts/i18n-audit.py` lists any string passed to the UI that isn't in the catalog yet.

## How it works

```
mic ─► voice detection ─► speech to text ─► model picks actions ─► page
       (on the Mac)       OpenRouter         OpenRouter            WebKit
                          parakeet-ultra     DeepSeek V4.1 Flash
```

- Each request sends what you said and a reading of the page. The model answers with tool calls (`navigate`, `click`, `type_text`, `scroll`, `say`…), and most requests finish in a single call. OpenRouter is asked for the fastest provider at that moment (`provider.sort = throughput`). Transcription takes about 0.6–1 s; the model takes about 0.5 s to act.
- The window is a Rune view (toolbar, tabs, sidebar, assistant panel, voice status) over the system's sidebar vibrancy. Each tab's WebKit view sits in the hole the view leaves for the page; `src/web.rs` keeps those views on the UI thread. Address suggestions open in a small panel above the page, and Settings is a second Rune window over the same state.
- Colors and type sizes live in `src/theme.rs`. A test holds every text color to the WCAG contrast minimums in light and dark.

## Providers

The model that drives the browser (Settings → Assistant) and the speech-to-text engine (Settings → Voice) each come from a list of providers, chosen independently. Today the list is OpenRouter (the default for both), Google (Gemini Developer API: Gemini 3.5 Flash-Lite, Gemini 4 Hydrogen, Gemini 3.8 Flash and Gemini 4 Neon for chat; Gemini 4 Live, Gemini 3.5 Transcribe Live and Gemini 3.5 Transcribe for speech), Antigravity (official `agy acp` CLI for chat, paired with local on-device `transcribe.cpp` + `@handy-computer/models` GGUF speech-to-text that downloads on demand and reuses T3 Code / Handy / Hugging Face caches), and Claude Code (local `claude` CLI for chat in an isolated scratch directory with host tools disabled; `CLAUDE_BIN` overrides the binary path). Provider keys sit in `config.json` under `providers.<id>`.

To add a provider, write `src/providers/<name>.rs` with a `PROVIDER`: its id, name and the settings it needs, plus a chat side, a speech side or both. Each side has a default model, a model list and a constructor. The chat side implements `ChatProvider` (OpenAI chat-completions shape in and out; translate inside the file) and the speech side `SpeechProvider` (WAV in, text out). Then add it to `REGISTRY` in `src/providers/mod.rs`. The agent loop and the Settings panes need no changes. Providers with an OpenAI-compatible endpoint, such as Vertex AI, can reuse `OpenAiCompat` from `openrouter.rs`.

## Develop

```sh
cargo run                      # needs a mic; signs the binary first (scripts/run-signed.sh) so permissions survive rebuilds
cargo run -- url1 url2         # opens each URL in a tab
cargo test
cargo run -- --simulate tests/fixtures/*.wav   # plays recorded commands instead of the mic, then quits
cargo run -- --url http://127.0.0.1:8765/ --simulate tests/fixtures/stock/*.wav   # the stock-entry session
cargo run -- --simulate tests/fixtures/personas/*.wav   # persona commands (add a Work persona in Settings → Personas first)
scripts/bundle-macos.sh        # builds dist/Hail.app (universal) and both release zips on a Mac
target/debug/voice-browser --rune --snap out.png --scene side-panel   # draws the window headless (debug builds; scenes in src/ui.rs)
scripts/render-icon.sh         # renders packaging/icon.svg to the PNG the app bundle uses
```

macOS only. The toolchain is pinned in `rust-toolchain.toml` to the version Rune needs. `VOICE_BROWSER_BACKGROUND=1` opens the window without taking focus from the app you're in; a `--simulate` run always does.

## Releases and auto-update

Every push to `main` publishes the next patch release (`.github/workflows/release.yml`) with `Hail-macOS.zip`. The app checks GitHub Releases and downloads the new zip next to the installed `Hail.app`. It verifies GitHub's SHA-256 and that the new app is signed by the **same identity** as the running one, then swaps it in and relaunches. The old app is kept until the new one confirms its window is up; if the new one quits first, the old one is put back.

### From Voice Browser to Hail

The app was called Voice Browser until 0.1.x, and those installs look for `Voice-Browser-macOS.zip` with `Voice Browser.app` inside. So every release also publishes that zip, holding the same signed app under the old folder name (the folder's name isn't part of the signature). Such an install updates in place and stays `Voice Browser.app`; a few seconds after it starts, the new version renames its own folder to `Hail.app`, once the update helper is done (it may still need that path to put the previous version back), and only when no `Hail.app` is already beside it and the folder is writable. Everything else keeps the old name on purpose: the bundle identifier `dev.voicebrowser.app` and the signing identity (microphone permission, Keychain, update trust), the executable, the settings folder, the Keychain item and the repository.

The code is in `src/updater.rs`. The hidden flags `--check-update` and `--self-update` drive it from a terminal, and `VOICE_BROWSER_UPDATE_TAG=v0.1.1-rc.N` opts a run into a specific prerelease. Update checks need no token. When `GH_TOKEN`, `GITHUB_TOKEN` or `gh auth token` provides one, it is sent only to api.github.com.

### Release signing

Releases are signed with a self-signed certificate, "Voice Browser Release", so the microphone permission and Keychain access survive updates. Ad-hoc signatures change on every build, and an ad-hoc app refuses to auto-update. CI imports the certificate from the secrets `VB_SIGNING_P12_BASE64` / `VB_SIGNING_P12_PASSWORD`. Local builds of `scripts/bundle-macos.sh` use `~/Library/Keychains/voice-browser-signing.keychain-db`, whose password sits in the login keychain (service `voice-browser-signing-keychain`), so signing never prompts.

**That keychain file is the only backup of the identity.** If it is lost, the next release is signed by a different identity, and existing installs can't auto-update to it; they have to be reinstalled by hand. Without the identity, the script falls back to ad-hoc signing with a warning.

## The icon

"Rumo" (Portuguese for *course*, *heading*): a sailboat inside a lit world, which is the web, sailing on the voice's wave. A browser is a navigator (in Portuguese, *navegador*), and the assistant is your captain. The source is `packaging/icon.svg`.
