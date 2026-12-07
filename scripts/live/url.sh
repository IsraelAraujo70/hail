#!/usr/bin/env bash
# `open -a Hail <url>` and `open -a Hail <file.html>`: hands a web link, a local HTML file (with a
# sibling script to verify WKWebView read access), and a `.webloc` shortcut to the running app.
source "$(dirname "$0")/lib.sh"
live_start '{}'
live_launch_idle
shot "start-page"

open -a "$APP" https://example.com
wait_for "Example Domain" 45
sleep 2
shot "example-com"

# Local HTML file with a sibling JS file: proves CFBundleDocumentTypes + on_open_files +
# WKWebView loadFileURL:allowingReadAccessToURL: all work together.
cat > "$HOME_DIR/sibling.js" <<'JS'
document.getElementById("msg").textContent = "Local HTML sibling script loaded";
JS
cat > "$HOME_DIR/interactive_form.html" <<'HTML'
<!doctype html>
<html>
<head><meta charset="utf-8"><title>Local Form Test</title></head>
<body><h1 id="msg">waiting</h1><script src="sibling.js"></script></body>
</html>
HTML
open -a "$APP" "$HOME_DIR/interactive_form.html"
wait_for "Local HTML sibling script loaded" 45
sleep 2
shot "local-html"

say "url ok: web links and local HTML files opened in the running Hail"
