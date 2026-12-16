// The canvas window's scene logic (ui/scene.js), without a window:
//   node --test apps/canvas/tests/scene.test.cjs
const test = require("node:test");
const assert = require("node:assert/strict");
const S = require("../ui/scene.js");

const scene = {
  revision: 3,
  objects: [
    { id: 1, kind: "rect", geometry: { x: 0, y: 0, width: 100, height: 40 }, relations: null,
      style: { stroke: "#ff0000", fill: null, width: 2 }, text: "dispatcher" },
    { id: 2, kind: "ellipse", geometry: { x: 200, y: 0, width: 40, height: 40 }, relations: null,
      style: { stroke: "#202020", fill: "#00ff00", width: 1 }, text: "" },
    { id: 3, kind: "connector", geometry: null, relations: { from: 1, to: 2 },
      style: { stroke: "#202020", fill: null, width: 2 }, text: "" },
    { id: 4, kind: "stroke", geometry: { points: [[0, 100], [10, 110], [20, 100]] }, relations: null,
      style: { stroke: "#202020", fill: null, width: 2 }, text: "" },
    { id: 5, kind: "text", geometry: { x: 5, y: 200 }, relations: null,
      style: { stroke: "#0000ff", fill: null, width: 2 }, text: "two\nlines" },
    { id: 6, kind: "hologram", geometry: {}, relations: null, style: {}, text: "" },
  ],
};

test("every known kind is described in canvas units, bottom first", () => {
  const d = S.describe(scene);
  assert.deepEqual(d.map(e => [e.id, e.tag]), [
    [1, "rect"], [2, "ellipse"], [3, "line"], [4, "polyline"], [5, "text"],
  ]);
  assert.equal(d[0].attrs.fill, "none");
  assert.equal(d[0].attrs.stroke, "#ff0000");
  assert.deepEqual(d[0].lines, ["dispatcher"]);
  assert.deepEqual(d[0].labelAt, { x: 50, y: 20 });
  assert.equal(d[1].attrs.cx, 220);
  assert.equal(d[1].attrs.fill, "#00ff00");
  // The connector joins the middles of its ends.
  assert.deepEqual([d[2].attrs.x1, d[2].attrs.y1, d[2].attrs.x2, d[2].attrs.y2], [50, 20, 220, 20]);
  assert.equal(d[3].attrs.points, "0,100 10,110 20,100");
  assert.deepEqual(d[4].lines, ["two", "lines"]);
  assert.equal(d[4].attrs.fill, "#0000ff");
  // A connector whose end is gone draws nothing.
  const broken = { objects: [scene.objects[0], scene.objects[2]] };
  assert.deepEqual(S.describe(broken).map(e => e.id), [1]);
});

test("gestures make create operations, and clicks make none", () => {
  assert.deepEqual(S.createOp("rect", { x: 50, y: 60 }, { x: 10, y: 20 }), {
    op: "create", kind: "rect", geometry: { x: 10, y: 20, width: 40, height: 40 }, style: { stroke: "#ef4444", width: 3 },
  });
  assert.equal(S.createOp("ellipse", { x: 1, y: 1 }, { x: 2, y: 2 }), null);
  assert.deepEqual(S.createOp("stroke", null, null, [{ x: 0, y: 0 }, { x: 3, y: 4 }]).geometry,
    { points: [[0, 0], [3, 4]] });
  assert.equal(S.createOp("stroke", null, null, [{ x: 0, y: 0 }]), null);
  assert.equal(S.createOp("text", { x: 1, y: 2 }, null, null, "  "), null);
  assert.deepEqual(S.createOp("text", { x: 1, y: 2 }, null, null, "hi").geometry, { x: 1, y: 2 });
});

test("connectors join two objects, never connectors", () => {
  assert.deepEqual(S.connectOp(scene, 1, 2).relations, { from: 1, to: 2 });
  assert.equal(S.connectOp(scene, 1, 1), null);
  assert.equal(S.connectOp(scene, 1, 3), null);
  assert.equal(S.connectOp(scene, 1, 99), null);
});

test("moving keeps the size, and connectors follow their ends", () => {
  assert.deepEqual(S.moveOp(scene.objects[0], 5, -5), {
    op: "update", id: 1, kind: "rect", geometry: { x: 5, y: -5, width: 100, height: 40 },
  });
  assert.deepEqual(S.moveOp(scene.objects[3], 1, 1).geometry.points, [[1, 101], [11, 111], [21, 101]]);
  assert.deepEqual(S.moveOp(scene.objects[4], 1, 1).geometry, { x: 6, y: 201 });
  assert.equal(S.moveOp(scene.objects[2], 1, 1), null);
  assert.equal(S.moveOp(scene.objects[0], 0, 0), null);
});

test("deleting an object deletes the connectors holding it first", () => {
  assert.deepEqual(S.deleteOps(scene, 2), [{ op: "delete", id: 3 }, { op: "delete", id: 2 }]);
  assert.deepEqual(S.deleteOps(scene, 3), [{ op: "delete", id: 3 }]);
});

test("a stale change asks for the scene again", () => {
  assert.equal(S.refusal({ error: { kind: "stale_reference", current: 9 } }).refetch, true);
  const other = S.refusal({ error: { kind: "in_use", detail: "object 1 is held by connector 3" } });
  assert.deepEqual(other, { refetch: false, text: "object 1 is held by connector 3" });
});

test("overlapping refreshes read one after another, so nothing is shown twice", async () => {
  const messages = [1, 2];
  const shown = [];
  let seen = 0;
  const update = S.singleFlight(async () => {
    const since = seen;
    await new Promise((done) => setTimeout(done, 5));
    shown.push(...messages.filter((m) => m > since));
    seen = messages.length;
  });
  const first = update();
  update();
  update();
  messages.push(3);
  await first;
  assert.deepEqual(shown, [1, 2, 3]);
});

test("a failed refresh does not stop the next one", async () => {
  let runs = 0;
  const update = S.singleFlight(async () => {
    runs += 1;
    if (runs === 1) throw new Error("gone");
  });
  await assert.rejects(update());
  await update();
  assert.equal(runs, 2);
});

test("what the person draws is visible on a dark board and on a picture", () => {
  const op = S.createOp("rect", { x: 0, y: 0 }, { x: 50, y: 50 });
  assert.deepEqual(op.style, { stroke: "#ef4444", width: 3 });
  const given = { stroke: "#000000" };
  assert.equal(S.createOp("text", { x: 0, y: 0 }, null, null, "a", given).style, given);
  assert.deepEqual(S.pen("#22c55e"), { stroke: "#22c55e", width: 3 });
  // No colour chosen yet is the first one, and none is the model's blue.
  assert.deepEqual(S.pen(null), { stroke: S.PEN_COLORS[0].value, width: 3 });
  assert.ok(S.PEN_COLORS.every((c) => c.value !== "#3b82f6"));
});

test("clearing deletes connectors first, in changes the scene takes", () => {
  const scene = { objects: [{ id: 1, kind: "rect" }, { id: 2, kind: "connector" }] };
  assert.deepEqual(S.clearOps(scene), [[{ op: "delete", id: 2 }, { op: "delete", id: 1 }]]);
  assert.deepEqual(S.clearOps({ objects: [] }), []);
  const many = { objects: Array.from({ length: 300 }, (_, i) => ({ id: i + 1, kind: "rect" })) };
  assert.deepEqual(S.clearOps(many).map(c => c.length), [256, 44]);
});

test("text that would run off the drawing area is moved in", () => {
  const { shiftInto } = require("../ui/scene.js");
  const assert = require("node:assert");
  assert.strictEqual(shiftInto(100, 50, 868), 0);
  assert.strictEqual(shiftInto(780, 200, 868), -112);
  assert.strictEqual(shiftInto(-30, 100, 868), 30);
  // Wider than the area: its start stays readable.
  assert.strictEqual(shiftInto(20, 1000, 868), -20);
  // Outside altogether: left where it is.
  assert.strictEqual(shiftInto(900, 100, 868), 0);
});
