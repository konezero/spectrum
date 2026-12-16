#!/usr/bin/env bash
# End to end, input to a designated window through the Canvas app (Linux, X11): a lease
# (`--input always`, as no person is there to answer), a click, text with Korean, Enter,
# the person taking control back by moving the pointer, and the next lease then waiting
# for them. The window is an xterm whose `cat` writes what it receives to a file, so the
# test reads exactly what arrived.
# Usage (from apps/canvas): tests/input-e2e.sh APP CLI
set -euo pipefail
app=$1
cli=$2
py=$(command -v python3 || command -v python)
work=$(mktemp -d)
export SPECTRUM_CANVAS_API=$work/canvas-api
pids=()
trap 'kill "${pids[@]}" 2>/dev/null || true' EXIT

if [ -z "${DISPLAY:-}" ]; then
  Xvfb :97 -screen 0 1280x800x24 -noreset > /dev/null 2>&1 & pids+=($!)
  export DISPLAY=:97
  sleep 1
fi
LANG=C.UTF-8 xterm -u8 -T typed -geometry 60x10+200+150 -e sh -c "stty -echo; cat > '$work/typed.txt'" & pids+=($!)
sleep 2

"$app" --observe window:typed --provider none --input always > "$work/app.out" 2> "$work/app.err" & pids+=($!)
for _ in $(seq 1 60); do [ -f "$SPECTRUM_CANVAS_API" ] && break; sleep 0.5; done
sleep 2

# Without a window manager keys go to the window under the pointer, and the canvas
# window may cover the xterm: move it off screen (only the test does this).
xdotool search --name '^Canvas$' | while read -r id; do xdotool windowmove "$id" 1300 900; done
sleep 0.5
"$cli" lease --seconds 30 | tee "$work/lease.json"
"$cli" state > "$work/state.json"
read -r w h < <("$py" -c "
import json, sys
s = json.load(open(sys.argv[1]))['surface']
print(s['width'], s['height'])" "$work/state.json")

"$cli" click $((w / 2)) $((h / 2)) > "$work/click.json"
printf 'hello 한글' | "$cli" type - > "$work/type.json"
"$cli" key enter > "$work/key.json"
sleep 1
action=$("$py" -c "import json,sys; print(json.load(open(sys.argv[1]))['action'])" "$work/click.json")
"$cli" receipt "$action" > "$work/receipt.json"

# The person moves the pointer: the lease ends before the next action.
xdotool mousemove 5 5
# A refused action exits 1 (and still prints its receipt).
rc=0
"$cli" click 10 10 > "$work/after.json" || rc=$?
[ "$rc" -eq 1 ] || { echo "the refused click exited with $rc" >&2; exit 1; }
"$cli" changes > "$work/changes.json"
"$cli" state > "$work/state2.json"
# Even with `--input always`, the next lease now waits for the person (nobody answers
# here, so stop waiting after a few seconds).
rc=0
timeout 3 "$cli" lease --seconds 30 > /dev/null 2>&1 || rc=$?
[ "$rc" -eq 124 ] || { echo "a lease after the person took back exited with $rc" >&2; exit 1; }
"$cli" state > "$work/state3.json"

"$py" - "$work" <<'PY'
import json, sys
work = sys.argv[1]
load = lambda n: json.load(open(f"{work}/{n}", encoding="utf-8"))
typed = open(f"{work}/typed.txt", encoding="utf-8").read()
print("typed:", repr(typed))
assert typed == "hello 한글\n", typed
click, kind, key = load("click.json"), load("type.json"), load("key.json")
for r in (click, kind, key):
    assert r["delivery"] == "sent", r
assert kind["text_chars"] == 8 and "text" not in kind, kind
receipt = load("receipt.json")
assert receipt["frame_after"] is not None and receipt["frame_after"] > (receipt["frame_before"] or 0), receipt
after = load("after.json")
assert after["delivery"] == "refused" and after["error"]["kind"] == "cancelled_by_person", after
assert load("state2.json")["input"]["lease"] is None
again = load("state3.json")["input"]
assert again["taken_back"] is True and again["lease"] is None, again
assert again["request"]["by"] == "harness" and not again["request"]["refused"], again
# Typed text appears nowhere the app reports.
for name in ("type.json", "receipt.json", "changes.json", "state2.json"):
    assert "한글" not in open(f"{work}/{name}", encoding="utf-8").read(), name
print("input end to end: ok", click["target"], receipt["frame_before"], receipt["frame_after"])
PY
