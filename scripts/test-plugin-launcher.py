"""Run the plugin's real launcher on Windows against harmless stand-in programs.

    python -I scripts/test-plugin-launcher.py

Copies the plugin into a temporary folder, serves stand-in programs (compiled here
with rustc; they only print their arguments) from a local HTTP server, and checks
what spectrum-mcp.cmd and fetch.ps1 do. Nothing outside the folder is touched and
nothing is downloaded from the internet.
"""
import hashlib, http.server, json, os, shutil, subprocess, sys, tempfile, threading, time

if os.name != "nt":
    sys.exit("Windows only")
sys.stdout.reconfigure(encoding="utf-8")
repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
source = os.path.join(repo, "plugins", "claude-code", "spectrum")
work = tempfile.mkdtemp(prefix="spectrum-plugin-test-")
served = os.path.join(work, "served")
requests, failures_left = [], 0


class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **k):
        super().__init__(*a, directory=served, **k)

    def log_message(self, *a):
        pass

    def do_GET(self):
        global failures_left
        requests.append(self.path)
        if failures_left > 0:
            failures_left -= 1
            self.send_error(503)
        else:
            super().do_GET()


def build(label):
    src = os.path.join(work, label + ".rs")
    with open(src, "w") as f:
        f.write('fn main(){ let a = std::env::args().skip(1).collect::<Vec<_>>();'
                ' let mut p = std::env::current_exe().unwrap(); p.set_extension("ran");'
                ' std::fs::write(&p, a.join("|")).ok(); println!("%s {}", a.join(" ")); }' % label)
    out = os.path.join(work, label + ".exe")
    subprocess.run(["rustc", src, "-o", out], check=True)
    return out


def publish(tag, exe, pin=None, licences=True):
    os.makedirs(os.path.join(served, tag), exist_ok=True)
    files = {}
    if licences:
        text = b"stand-in licences"
        with open(os.path.join(served, tag, "THIRD_PARTY_LICENSES.txt"), "wb") as f:
            f.write(text)
        files["THIRD_PARTY_LICENSES.txt"] = hashlib.sha256(text).hexdigest().upper()
    for name in ("spectrum.exe", "spectrum-canvas.exe"):
        shutil.copy(exe, os.path.join(served, tag, name))
        with open(exe, "rb") as f:
            files[name] = pin or hashlib.sha256(f.read()).hexdigest().upper()
    with open(os.path.join(root, "release.json"), "w") as f:
        json.dump({"tag": tag, "base": base, "files": files}, f)


def command(args):
    return ["cmd", "/d", "/c", r"scripts\spectrum-mcp.cmd", *args]


def environment(extra):
    env = {k: v for k, v in os.environ.items() if k.upper() != "SPECTRUM_PLUGIN_INPUT"}
    env.update(extra)
    return env


def launch(*args, **extra):
    r = subprocess.run(command(args), cwd=root, env=environment(extra), capture_output=True,
                       text=True, errors="replace", timeout=180, stdin=subprocess.DEVNULL)
    return r.returncode, r.stdout.strip()


def tamper(path):
    # Windows or a scanner can hold a program for a moment after it has run.
    for _ in range(50):
        try:
            return shutil.copy(other, path)
        except PermissionError:
            time.sleep(0.2)
    shutil.copy(other, path)


def installed(name="spectrum.exe"):
    for folder, _, names in os.walk(os.path.join(root, "bin")):
        if name in names and ".staging" not in folder:
            yield os.path.join(folder, name)


failed = 0


def check(label, ok, detail=""):
    global failed
    failed += not ok
    print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f"   {detail}"), flush=True)


def fresh():
    shutil.rmtree(os.path.join(root, "bin"), ignore_errors=True)
    requests.clear()


try:
    # A space and Korean in the path, as in many user profiles.
    root = os.path.join(work, "플러그인 folder", "spectrum")
    shutil.copytree(source, root, ignore=shutil.ignore_patterns("bin"))
    os.makedirs(served)
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_address[1]}"
    one, two, other = build("one"), build("two"), build("other")

    publish("v1", one)
    r = launch()
    check("first run downloads the programs and their licences, and starts", r == (0, "one mcp") and len(requests) == 3, (r, requests))
    requests.clear()
    r = launch()
    check("second run downloads nothing", r == (0, "one mcp") and not requests, (r, requests))

    tamper(next(installed()))
    r = launch()
    check("a replaced program is not run; the right one is fetched again", r == (0, "one mcp") and requests == ["/v1/spectrum.exe"], (r, requests))

    tamper(next(installed("spectrum-canvas.exe")))
    requests.clear()
    r = launch()
    check("a replaced Canvas is fetched again", r == (0, "one mcp") and requests == ["/v1/spectrum-canvas.exe"], (r, requests))

    os.remove(next(installed("THIRD_PARTY_LICENSES.txt")))
    requests.clear()
    r = launch()
    check("a missing licence file is fetched again", r == (0, "one mcp") and requests == ["/v1/THIRD_PARTY_LICENSES.txt"], (r, requests))

    publish("v2", two)
    requests.clear()
    r = launch()
    check("a new release does not reuse the old programs", r == (0, "two mcp") and len(requests) == 3, (r, requests))

    fresh()
    publish("v3", one, pin="0" * 64)
    r = launch()
    check("a download with the wrong hash is not kept or run", r[0] != 0 and r[1] == "" and not list(installed()), r)

    fresh()
    publish("v3b", one, licences=False)
    r = launch()
    check("a release that names no licence file is refused", r[0] != 0 and r[1] == "" and not requests, (r, requests))

    fresh()
    publish("v4", one)
    shutil.rmtree(os.path.join(served, "v4"))
    r = launch()
    check("a missing release stops after three tries", r[0] != 0 and len(requests) == 3, (r, requests))

    fresh()
    publish("v5", one)
    failures_left = 2
    r = launch()
    check("two server errors are retried", r == (0, "one mcp"), (r, requests))

    fresh()
    os.makedirs(os.path.join(root, "bin", ".staging-99999"))
    with open(os.path.join(root, "bin", ".staging-99999", "spectrum.exe"), "w") as f:
        f.write("half a download")
    open(os.path.join(root, "bin", ".install-lock"), "w").close()
    r = launch()
    check("what a killed install left behind does not block the next",
          r == (0, "one mcp") and not os.path.exists(os.path.join(root, "bin", ".staging-99999")), r)

    fresh()
    procs = [subprocess.Popen(command(()), cwd=root, env=environment({}), stdin=subprocess.DEVNULL,
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True) for _ in range(4)]
    out = [(p.communicate(timeout=180)[0].strip(), p.returncode) for p in procs]
    check("four sessions at once all start, with one download of each file",
          out == [("one mcp", 0)] * 4 and len(requests) == 3, (out, requests))

    check("input is off by default", launch() == (0, "one mcp"))
    check("Claude's option turns input on", launch(SPECTRUM_PLUGIN_INPUT="true") == (0, "one mcp --allow-input"))
    check("Claude's option off keeps input off", launch(SPECTRUM_PLUGIN_INPUT="false") == (0, "one mcp"))
    with open(os.path.join(root, "codex-mcp.json"), encoding="utf-8") as f:
        codex = json.load(f)["mcpServers"]["spectrum"]["args"]
    r = subprocess.run(["cmd", *codex], cwd=root, env=environment({"SPECTRUM_PLUGIN_INPUT": "true"}),
                       capture_output=True, text=True, timeout=180, stdin=subprocess.DEVNULL)
    check("Codex's launch keeps input off whatever the environment says", r.stdout.strip() == "one mcp", r)

    os.remove(os.path.join(root, "release.json"))
    fresh()
    os.makedirs(os.path.join(root, "bin"))
    for name in ("spectrum.exe", "spectrum-canvas.exe"):
        shutil.copy(two, os.path.join(root, "bin", name))
    check("a package built from a checkout runs its own programs", launch() == (0, "two mcp") and not requests)
    ran = os.path.join(root, "bin", "spectrum-canvas.ran")
    subprocess.run(["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File",
                    os.path.join(root, "scripts", "canvas.ps1"), "-Title", "내 메모 - Notepad"],
                   timeout=60, stdin=subprocess.DEVNULL, capture_output=True)
    args = ""
    for _ in range(50):
        if os.path.exists(ran):
            with open(ran, encoding="utf-8") as f:
                args = f.read()
            if args:
                break
        time.sleep(0.2)
    check("Canvas opens on a title with spaces and Korean", args == "--observe|window:내 메모 - Notepad", args)
    time.sleep(0.5)

    fresh()
    r = launch()
    check("with neither a release nor programs nothing runs", r[0] != 0 and r[1] == "", r)
    server.shutdown()
finally:
    shutil.rmtree(work, ignore_errors=True)

sys.exit(f"{failed} failed" if failed else 0)
