// The authored scene in the canvas window: what to draw for each object, and the scene
// operations the person's pointer gestures make. Pure functions, no DOM, so they can be
// tested without a window (apps/canvas/tests/scene.test.cjs). The page (index.html)
// turns the descriptions into SVG elements and sends the operations with the revision
// it read. Positions are canvas units; the page shows one unit as one CSS pixel, origin
// at the drawing area's top left. See docs/phase2-canvas-design.md, "Drawing and
// authored objects".
(function (root) {
  "use strict";

  // Below this size (in canvas units) a box drag is taken as a click, not a shape.
  const MIN_SIZE = 3;

  // The box from two corners of a drag, in any direction.
  function boxFrom(a, b) {
    return {
      x: Math.min(a.x, b.x), y: Math.min(a.y, b.y),
      width: Math.abs(b.x - a.x), height: Math.abs(b.y - a.y),
    };
  }

  // Where a connector meets an object: the middle of its box or points, or a text's
  // position. Null for a connector or an unknown shape.
  function anchor(o) {
    const g = o && o.geometry;
    if (!g) return null;
    if (o.kind === "rect" || o.kind === "ellipse") {
      return { x: g.x + g.width / 2, y: g.y + g.height / 2 };
    }
    if (o.kind === "stroke" && g.points && g.points.length) {
      const xs = g.points.map(p => p[0]), ys = g.points.map(p => p[1]);
      return {
        x: (Math.min(...xs) + Math.max(...xs)) / 2,
        y: (Math.min(...ys) + Math.max(...ys)) / 2,
      };
    }
    if (o.kind === "text") return { x: g.x, y: g.y };
    return null;
  }

  function paint(o) {
    const s = o.style || {};
    return {
      stroke: s.stroke || "#202020",
      fill: s.fill || "none",
      "stroke-width": s.width == null ? 2 : s.width,
    };
  }

  // One description per object, bottom first: { id, tag, attrs, lines } where lines is
  // the text to show (a label or a text object's text) split into lines. An object of
  // an unknown kind, or a connector whose end is missing, is described as nothing.
  // How far to move something `width` wide at `x` so that it lies within 0..`limit`,
  // or as much of it as fits. What lies outside altogether stays where it is.
  function shiftInto(x, width, limit) {
    if (x > limit || x + width < 0) return 0;
    if (x + width > limit) return -Math.min(x + width - limit, Math.max(0, x));
    return x < 0 ? Math.min(-x, Math.max(0, limit - x - width)) : 0;
  }

  function describe(scene) {
    const byId = new Map(scene.objects.map(o => [o.id, o]));
    const out = [];
    for (const o of scene.objects) {
      const g = o.geometry;
      const lines = o.text ? String(o.text).split("\n") : [];
      let d = null;
      if (o.kind === "rect") {
        d = { tag: "rect", attrs: { x: g.x, y: g.y, width: g.width, height: g.height, ...paint(o) } };
      } else if (o.kind === "ellipse") {
        d = {
          tag: "ellipse",
          attrs: { cx: g.x + g.width / 2, cy: g.y + g.height / 2, rx: g.width / 2, ry: g.height / 2, ...paint(o) },
        };
      } else if (o.kind === "stroke") {
        d = {
          tag: "polyline",
          attrs: { points: g.points.map(p => p[0] + "," + p[1]).join(" "), ...paint(o), fill: "none" },
        };
      } else if (o.kind === "text") {
        const p = paint(o);
        d = { tag: "text", attrs: { x: g.x, y: g.y, fill: p.stroke } };
      } else if (o.kind === "connector") {
        const a = anchor(byId.get(o.relations && o.relations.from));
        const b = anchor(byId.get(o.relations && o.relations.to));
        if (a && b) {
          d = { tag: "line", attrs: { x1: a.x, y1: a.y, x2: b.x, y2: b.y, ...paint(o), fill: "none" } };
        }
      }
      if (d) out.push({ id: o.id, kind: o.kind, lines, labelAt: o.kind === "text" ? null : anchor(o), ...d });
    }
    return out;
  }

  // The create operation of a drawing gesture, or null when it is too small to mean a
  // shape. `points` is the stroke's path; `text` the text tool's text.
  // What the person draws: visible on the dark board and on most captured images.
  // No blue: the model's drawings are blue unless it styles them.
  const PEN_COLORS = [
    { name: "Red", value: "#ef4444" },
    { name: "Orange", value: "#f59e0b" },
    { name: "Green", value: "#22c55e" },
    { name: "Black", value: "#111111" },
    { name: "White", value: "#ffffff" },
  ];
  const pen = (color) => ({ stroke: color || PEN_COLORS[0].value, width: 3 });
  const PEN = pen();

  function createOp(tool, start, end, points, text, style) {
    const st = style || PEN;
    if (tool === "rect" || tool === "ellipse") {
      const box = boxFrom(start, end);
      if (box.width < MIN_SIZE && box.height < MIN_SIZE) return null;
      return { op: "create", kind: tool, geometry: box, style: st };
    }
    if (tool === "stroke") {
      if (!points || points.length < 2) return null;
      return { op: "create", kind: "stroke", geometry: { points: points.map(p => [p.x, p.y]) }, style: st };
    }
    if (tool === "text") {
      if (!text || !text.trim()) return null;
      return { op: "create", kind: "text", geometry: { x: start.x, y: start.y }, text, style: st };
    }
    return null;
  }

  // A connector from one object to another, or null when that cannot be one.
  function connectOp(scene, from, to, style) {
    const kind = id => (scene.objects.find(o => o.id === id) || {}).kind;
    if (from === to || !kind(from) || !kind(to) || kind(from) === "connector" || kind(to) === "connector") {
      return null;
    }
    return { op: "create", kind: "connector", relations: { from, to }, style: style || PEN };
  }

  // The update that moves an object by (dx, dy), or null for a connector (it follows
  // its ends) or no movement.
  function moveOp(o, dx, dy) {
    if (!o || o.kind === "connector" || (dx === 0 && dy === 0)) return null;
    const g = o.geometry;
    let geometry;
    if (o.kind === "stroke") {
      geometry = { points: g.points.map(p => [p[0] + dx, p[1] + dy]) };
    } else if (o.kind === "text") {
      geometry = { x: g.x + dx, y: g.y + dy };
    } else {
      geometry = { x: g.x + dx, y: g.y + dy, width: g.width, height: g.height };
    }
    return { op: "update", id: o.id, kind: o.kind, geometry };
  }

  // Deleting an object deletes the connectors that hold it first, in the same batch,
  // since the scene refuses to delete an object a connector holds.
  function deleteOps(scene, id) {
    const holders = scene.objects.filter(o =>
      o.kind === "connector" && o.id !== id && o.relations &&
      (o.relations.from === id || o.relations.to === id));
    return holders.map(o => ({ op: "delete", id: o.id })).concat([{ op: "delete", id }]);
  }

  // Deleting everything, the connectors first since the scene refuses to delete an
  // object one holds, in as few changes as the scene takes (each is one undo).
  const MAX_OPS = 256;
  function clearOps(scene) {
    const ops = scene.objects.filter(o => o.kind === "connector")
      .concat(scene.objects.filter(o => o.kind !== "connector"))
      .map(o => ({ op: "delete", id: o.id }));
    const changes = [];
    for (let i = 0; i < ops.length; i += MAX_OPS) changes.push(ops.slice(i, i + MAX_OPS));
    return changes;
  }

  // What a refused change means for the person: a stale base asks for the scene again.
  function refusal(err) {
    const e = (err && err.error) || {};
    if (e.kind === "stale_reference") {
      return { refetch: true, text: "The scene changed meanwhile; your change was not applied. Look and try again." };
    }
    return { refetch: false, text: e.detail || e.kind || String(err) };
  }

  // Runs one call of an async task at a time. Calls made meanwhile are answered by one
  // more run after it, so that two runs never read from the same starting point.
  function singleFlight(task) {
    let running = null;
    let again = false;
    return () => {
      again = true;
      running = running || (async () => {
        try {
          while (again) {
            again = false;
            await task();
          }
        } finally {
          running = null;
        }
      })();
      return running;
    };
  }

  const api = { PEN_COLORS, pen, MIN_SIZE, boxFrom, anchor, shiftInto, describe, createOp, connectOp, moveOp, deleteOps, clearOps,
                refusal,
                singleFlight };
  if (typeof module !== "undefined" && module.exports) module.exports = api;
  else root.SceneDraw = api;
})(this);
