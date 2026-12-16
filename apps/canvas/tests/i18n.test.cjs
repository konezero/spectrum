// Every word the pages show has its Korean (ui/i18n.js), without a window:
//   node --test apps/canvas/tests/i18n.test.cjs
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const { KO, translate } = require("../ui/i18n.js");

const ui = path.join(__dirname, "..", "ui");
const read = (name) => fs.readFileSync(path.join(ui, name), "utf8").replace(/\r\n/g, "\n");
const has = (text) => Object.prototype.hasOwnProperty.call(KO, text);
// Names that are the same in both languages.
const NAMES = new Set(["Canvas", "Canvas overlay", "LLM", "✕", "●"]);

test("what is written in the pages is translated", () => {
  for (const name of ["index.html", "sketch.html", "tools.html"]) {
    const page = read(name).replace(/<(script|style|title)[\s\S]*?<\/\1>/g, "").replace(/<!--[\s\S]*?-->/g, "");
    const words = [...page.matchAll(/(?:title|placeholder|aria-label|alt)="([^"]*)"/g)].map((m) => m[1])
      .concat([...page.matchAll(/>([^<>]+)</g)].map((m) => m[1].replace(/\s+/g, " ").trim()))
      .filter((w) => /[A-Za-z]/.test(w) && !NAMES.has(w) && !/^(Del|Esc|Ctrl\+.*)$/.test(w));
    for (const w of words) assert.ok(has(w), name + ": " + JSON.stringify(w));
  }
});

test("what the scripts say is translated", () => {
  for (const name of ["index.html", "sketch.js", "tools.js", "desktop.js", "approval.js"]) {
    for (const m of read(name).matchAll(/\bt\("((?:[^"\\]|\\.)*)"\s*[,)]/g)) {
      assert.ok(has(JSON.parse('"' + m[1] + '"')), name + ": " + m[1]);
    }
  }
});

test("the pen colours are named in Korean", () => {
  for (const { name } of require("../ui/scene.js").PEN_COLORS) assert.ok(has(name), name);
});

test("values are put in, and unknown words stay as they are", () => {
  assert.equal(translate("In {cwd}", { cwd: "C:\\a" }, true), "위치: C:\\a");
  assert.equal(translate("In {cwd}", { cwd: "x" }, false), "In x");
  assert.equal(translate("Drawing mode", null, false), "Drawing");
  assert.equal(translate("something new", null, true), "something new");
  assert.equal(translate("The session ended. gone", null, true), "세션이 끝났습니다. gone");
  assert.equal(translate("toString", null, true), "toString");
});
