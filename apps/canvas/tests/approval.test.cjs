// What the tool approval card (ui/approval.js) shows, without a window:
//   node --test apps/canvas/tests/approval.test.cjs
const test = require("node:test");
const assert = require("node:assert/strict");
const A = require("../ui/approval.js");

test("a command is shown whole, with the rest of the call beside it", () => {
  const command = "echo a\n" + "x".repeat(5000);
  const shown = A.describe({ tool: "Bash", input: { command, timeout: 5 } });
  assert.equal(shown.question, "Allow Claude to run this Bash command?");
  assert.equal(shown.body, command);
  assert.match(shown.more, /"timeout": 5/);
  assert.equal(shown.always, "4. Always allow any Bash command in this session");
});

test("another tool shows all of its arguments", () => {
  const shown = A.describe({ tool: "Write", input: { file_path: "a.txt", content: "<b>hi</b>" } });
  assert.equal(shown.question, "Allow Claude to use Write?");
  assert.match(shown.body, /a\.txt/);
  assert.match(shown.body, /<b>hi<\/b>/);
  assert.equal(shown.more, "");
});

test("characters that hide or reorder text are written out", () => {
  const shown = A.describe({ tool: "Bash", input: { command: "rm \u202etxt.exe\u200b\r\n" } });
  assert.equal(shown.body, "rm \\u202etxt.exe\\u200b\\u000d\n");
  assert.match(A.describe({ tool: "W", input: { p: "\u2066x" } }).body, /\\u2066x/);
});

test("only a single plain number key answers", () => {
  assert.equal(A.choiceForKey({ key: "1" }), "allow");
  assert.equal(A.choiceForKey({ key: "2" }), "deny");
  assert.equal(A.choiceForKey({ key: "3" }), "instead");
  assert.equal(A.choiceForKey({ key: "4" }), "always");
  assert.equal(A.choiceForKey({ key: "5" }), null);
  assert.equal(A.choiceForKey({ key: "Enter" }), null);
  for (const held of ["repeat", "isComposing", "ctrlKey", "altKey", "metaKey", "shiftKey"]) {
    assert.equal(A.choiceForKey({ key: "1", [held]: true }), null, held);
  }
});
