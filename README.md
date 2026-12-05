<img src="assets/icon.svg" width="64" height="64" alt="">

# Voice Browser

A web browser you drive with your voice. Put in an OpenRouter key, then just talk: "open YouTube", "search for flights to Lisbon", "scroll down", "open the second result", "what is this page about?", "go back".

It's a small native app (Rust, using the Mac's own WebKit), not Electron: about 10 MB and it opens instantly.

## Install (macOS)

1. Download `Voice-Browser-macOS.zip` from the latest [macOS build](../../actions/workflows/macos.yml) and unzip it.
2. Move **Voice Browser** to Applications. The first time, right-click it → **Open** → **Open** (it isn't notarized yet).
3. Allow the microphone when macOS asks.
4. Paste your [OpenRouter key](https://openrouter.ai/keys) in the bar at the top and hit Save.

## Using it

It's always listening. Speak normally, then pause: when you stop talking it acts.

| Say | It does |
| --- | --- |
| "open hacker news" / "go to gmail" | opens the site |
| "search for …" | Google search, or the site's own search box when you name it |
| "click sign in" / "open the second result" | clicks what you mean on the screen |
| "type hello world" / "search the page for…" | types into the field |
| "scroll down" / "go to the top" / "go back" | navigates |
| "what does this page say?" / "read the first headline" | answers out loud |
| "stop" / "cancel" | stops what it's doing |
| "stop listening" / "start listening" | pauses and resumes (also the mic button) |

### Filling forms by voice

Dictate fields by name, one or several per sentence; "next" saves:

> "Title code F A N" → searches the title dropdown and shows FAN1…FAN4, then waits: *"Which Fantastic Four?"*
> "Fantastic Four 1998" (or "fan two") → picks FAN2
> "Issue number twelve" · "grade nine point eight" · "price twenty five dollars"
> "Issue forty two, grade nine point four, price eighteen dollars fifty" (all at once works too)
> "Next" → clicks Save & next

When a partial code matches several titles it never guesses: it asks and leaves the list open until you name one. Spoken numbers become digits. Searchable dropdowns (select2) and plain dropdowns both work. If your site uses its own words (say "next" should click "Commit row"), write that under **Notes for the assistant** in settings.

`examples/stock-entry/` is a stand-in stock-entry form (select2 title search against a server, issue, grade, price) for trying this out: `python3 examples/stock-entry/server.py 8765`, then `cargo run -- --url http://127.0.0.1:8765/`. `tests/fixtures/stock/*.wav` replays a three-comic session against it.

Background talk it can tell isn't meant for it gets ignored. It never types passwords or card numbers; it asks you to do that part.

## How it works

```
mic ─► voice detection ─► speech to text ─► model picks actions ─► page
       (on device)        OpenRouter         OpenRouter            WebKit
                          parakeet-ultra     DeepSeek V4.1 Flash
```

- Voice detection runs locally and learns the room's noise, so only your speech is sent.
- Each request reads the page (the visible buttons, links and fields plus the visible text) and sends it with what you said. The model answers with tool calls (`navigate`, `click`, `type_text`, `scroll`, `say`…); most requests finish in a single call.
- The model request asks OpenRouter for the fastest provider right now (`provider.sort = throughput`). Measured: ~0.6–1 s to transcribe, ~0.5 s for the model to act.
- Settings live in `~/Library/Application Support/voice-browser/config.json` (readable only by you). `OPENROUTER_API_KEY` in the environment overrides the saved key. The model can be changed in settings (gear icon).

## Develop

```sh
cargo run                      # needs a mic
cargo test
cargo run -- --simulate tests/fixtures/*.wav   # feeds recorded commands instead of the mic, then quits
cargo run -- --url http://127.0.0.1:8765/ --simulate tests/fixtures/stock/*.wav   # the stock-entry session
scripts/bundle-macos.sh        # builds dist/Voice Browser.app (universal) on a Mac
```

On Linux it needs `libwebkit2gtk-4.1-dev` and `libgtk-3-dev`. If the window takes ~25 s to appear on a headless box, start it with `DBUS_SESSION_BUS_ADDRESS=disabled:`.
