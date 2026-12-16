#!/usr/bin/env bash
# End to end, the OpenAI connector against tests/mock_openai.py, observing one window (an
# xclock on Linux, Notepad on Windows) designated with `--observe window:TITLE`: a key
# stored in the OS credential store, a question from `--ask` that carries values and no
# image, a `look` at the window that sends a cropped image (allowed with `--look always`,
# as no person is there to answer; on Linux, which cannot read password fields, refused
# with no image sent), a `point` at the window's centre that lands there on the screen,
# and the answer in the conversation.
# Usage (from apps/canvas): tests/provider-e2e.sh APP CLI. On Linux run it inside
# `dbus-run-session` with gnome-keyring installed.
set -euo pipefail
app=$1
cli=$2
py=$(command -v python3 || command -v python)
work=$(mktemp -d)
export SPECTRUM_CANVAS_API=$work/canvas-api
pids=()
cleanup() {
  kill "${pids[@]}" 2>/dev/null || true
  "$app" key delete openai || true
}
trap cleanup EXIT

if [ "$(uname -s)" = Linux ]; then
  echo ci | gnome-keyring-daemon --unlock --components=secrets > /dev/null
  if [ -z "${DISPLAY:-}" ]; then
    Xvfb :98 -screen 0 1280x800x24 -noreset > /dev/null 2>&1 & pids+=($!)
    export DISPLAY=:98
    sleep 1
  fi
fi
# Windows only: user32 calls for the test script (the app never sends input).
user32() {
  powershell -NoProfile -Command "
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class U {
  [DllImport(\"user32.dll\")] public static extern bool SetCursorPos(int x, int y);
  [DllImport(\"user32.dll\", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string c, string t);
  [DllImport(\"user32.dll\")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
  [DllImport(\"user32.dll\")] public static extern bool ShowWindow(IntPtr h, int n);
  [DllImport(\"user32.dll\", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowEx(IntPtr p, IntPtr a, string c, string t);
  [DllImport(\"user32.dll\", CharSet = CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, string l);
}
'@
$1"
}

echo sk-test | "$app" key set openai
"$app" key status openai | grep -q "is stored"

# The window to observe.
if [ "$(uname -s)" = Linux ]; then
  xclock -geometry 240x180+200+120 & pids+=($!)
  title=xclock
else
  notepad.exe & pids+=($!)
  title=Notepad
fi
sleep 2
# Text for OCR, around the window's middle: a plain line and two secrets.
if [ "$(uname -s)" != Linux ]; then
  user32 "\$n = [U]::FindWindow([NullString]::Value, 'Untitled - Notepad')
\$e = [U]::FindWindowEx(\$n, [IntPtr]::Zero, 'Edit', [NullString]::Value)
if (\$e -eq [IntPtr]::Zero) { \$e = [U]::FindWindowEx(\$n, [IntPtr]::Zero, 'RichEditD2DPT', [NullString]::Value) }
\$text = ([string][char]13 + [char]10) * 9 + 'hello world password: hunter2' + [char]13 + [char]10 + 'key sk-abcdefghijklmnopqrstuvwx'
Write-Output ('notepad edit ' + \$e + ' set ' + [U]::SendMessage(\$e, 0x000C, [IntPtr]::Zero, \$text))"
fi
# The pointer starts outside the window, so `--ask` waits until it is moved in below.
if [ "$(uname -s)" != Linux ]; then
  user32 '[U]::SetCursorPos(1010, 750) | Out-Null'
fi

(cd "$work" && exec "$py" "$OLDPWD/tests/mock_openai.py" port) & pids+=($!)
for _ in $(seq 1 40); do [ -s "$work/port" ] && break; sleep 0.25; done
"$app" --observe "window:$title" --openai-base-url "http://127.0.0.1:$(cat "$work/port")/v1" \
  --model mock-model --look always --ask "what is this? key sk-abcdefghijklmnopqrstuvwx" > "$work/app.out" 2> "$work/app.err" & pids+=($!)

for _ in $(seq 1 60); do [ -f "$SPECTRUM_CANVAS_API" ] && break; sleep 0.5; done
sleep 1
# The person points at the window's centre: `--ask` waits for that. Only this test script
# moves the cursor (and on Windows puts Notepad on top, as the canvas window may cover it);
# the app never sends input.
"$cli" state > "$work/state0.json"
read -r cx cy < <("$py" -c "
import json, sys
b = json.load(open(sys.argv[1]))['observation']['window']['bounds']
print(b['x'] + b['width'] // 2, b['y'] + b['height'] // 2)" "$work/state0.json")
title_full=$("$py" -c "
import json, sys
print(json.load(open(sys.argv[1]))['observation']['window']['title'])" "$work/state0.json")
title_full=${title_full%$'\r'}
if [ "$(uname -s)" = Linux ]; then
  xdotool mousemove "$cx" "$cy"
else
  # The canvas window may cover Notepad: minimize it, and put Notepad above everything
  # (HWND_TOPMOST, no move or size), so nothing covers the point the person points at.
  # The canvas window shows a little after the API is up, so wait for it first.
  sleep 3
  user32 "\$c = [U]::FindWindow([NullString]::Value, 'Canvas'); \$n = [U]::FindWindow([NullString]::Value, '$title_full')
Write-Output ('canvas window ' + \$c + ' minimized ' + [U]::ShowWindow(\$c, 6))
Write-Output ('notepad window ' + \$n + ' topmost ' + [U]::SetWindowPos(\$n, [IntPtr](-1), 0, 0, 0, 0, 0x3))
Start-Sleep -Milliseconds 500
[U]::SetCursorPos($cx, $cy) | Out-Null"
fi
for _ in $(seq 1 60); do
  "$cli" changes > "$work/changes.json"
  grep -q '"text":"mock answer"' "$work/changes.json" && break
  sleep 0.5
done
"$cli" state > "$work/state.json"
cat "$work/state.json"; echo
if ! grep -q '"text":"mock answer"' "$work/changes.json"; then
  cat "$work/changes.json" "$work/app.err"
  exit 1
fi

trap 'cat "$work/app.err" >&2; cleanup' ERR
"$py" - "$work" <<'PY'
import json, sys
work = sys.argv[1]
state = json.load(open(f"{work}/state.json"))
assert state["provider"]["status"] == "idle", state["provider"]
assert state["provider"]["model"] == "mock-model"
assert state["masking"] is True and state["look_policy"] == "always", state
# The mock points at the window's centre, in its pixels; it lands there on the screen.
s, p = state["surface"], state["pointers"]["assistant"]
w = state["observation"]["window"]
assert w is not None and w["bounds"] is not None, state["observation"]
b = w["bounds"]
assert p["space"] == "screen", p
assert (b["width"], b["height"]) == (s["width"], s["height"]), (b, s)
assert p["x"] == b["x"] + s["width"] // 2 and p["y"] == b["y"] + s["height"] // 2, (p, b)
requests = [json.loads(l) for l in open(f"{work}/requests.jsonl", encoding="utf-8")]
assert len(requests) == 3, len(requests)
first, second, third = requests
assert first["model"] == "mock-model" and first["store"] is False
# The question: values, masked, and no pixels.
parts = first["input"][-1]["content"]
assert len(parts) == 1, parts
text = parts[0]["text"]
print("question as sent:", text)
assert text.startswith("what is this? key [masked: api key, 27 chars]"), text
assert "sk-abc" not in json.dumps(first), "a key left unmasked"
assert "Pointer at (" in text, text
if sys.platform == "win32" or "Notepad" in text:
    # What the window says is under the pointer (UI Automation), Windows only.
    assert "Under the pointer (accessibility):" in text, text
    # Text read by OCR near the pointer, with its secrets masked (Windows only).
    assert "Text read near the pointer (OCR" in text and "hello" in text, text
    assert "hunter2" not in json.dumps(first) and "[masked:" in text, text
    # The image `look` sent has the secrets painted over.
    look_text = second["input"][-1]["content"][0]["text"]
    print("look as sent:", look_text)
    assert "painted black" in look_text, look_text
assert f"{s['width']}x{s['height']} pixels" in text and "The window" in text, text
assert "input_image" not in json.dumps(first)
outputs = [i for i in second["input"] if i.get("type") == "function_call_output"]
assert [o["call_id"] for o in outputs] == ["look_1"], outputs
if sys.platform == "win32":
    # After `look`: its result, then the cropped image.
    assert outputs[0]["output"].startswith("ok: the image follows ("), outputs
    image = second["input"][-1]["content"][1]
    assert image["type"] == "input_image" and image["image_url"].startswith("data:image/png;base64,")
else:
    # Linux cannot read a window's password fields, and painting them is required even
    # with masking off: `look` at a window is refused, and no image is sent. The rest of
    # the connection (the question, `point`, the answer) still runs.
    assert outputs[0]["output"] == (
        "error: the image could not be checked: password and secret fields are not "
        "painted over: accessibility values are not supported on this platform yet"
    ), outputs
    assert "input_image" not in json.dumps(second) and "base64," not in json.dumps(second)
outputs = [i for i in third["input"] if i.get("type") == "function_call_output"]
assert outputs[-1] == {"type": "function_call_output", "call_id": "point_1", "output": "ok"}, outputs
print("provider end to end: ok", p, s["width"], s["height"])
PY
