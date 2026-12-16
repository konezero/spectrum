// The scene drawn as SVG and drawn on with the pointer: shared by the canvas window's
// board and the drawing layer over the observed window. One element per object, in
// canvas units (one unit is one CSS pixel, origin at the drawing area's top left). What
// is being drawn and the selection are drawn apart, in `draft`, and are never part of
// the scene. Every change is sent with the revision read; a stale one reads again.
(function (root) {
  "use strict";
  const D = root.SceneDraw;
  const SVG_NS = "http://www.w3.org/2000/svg";

  function el(tag, attrs) {
    const e = document.createElementNS(SVG_NS, tag);
    for (const [k, v] of Object.entries(attrs || {})) e.setAttribute(k, String(v));
    return e;
  }

  // `svg` takes the pointer; `objects` and `draft` are its layers. `say` shows a note.
  // `onText(point)` is called when the text tool is clicked: it gives the text, then or
  // later, to `addText`.
  root.SceneBoard = function ({ svg, objects, draft, invoke, say, onText }) {
    let scene = { revision: 0, objects: [] };
    let tool = "select";
    let color = null;
    let selected = null;
    let connectFrom = null;
    let gesture = null;

    function at(ev) {
      const p = new DOMPoint(ev.clientX, ev.clientY).matrixTransform(svg.getScreenCTM().inverse());
      return { x: Math.round(p.x * 10) / 10, y: Math.round(p.y * 10) / 10 };
    }
    function objectAt(ev) {
      const g = ev.target.closest && ev.target.closest("[data-id]");
      return g ? Number(g.getAttribute("data-id")) : null;
    }

    function showSelection(dx, dy) {
      draft.replaceChildren();
      for (const id of [selected, connectFrom]) {
        const g = id === null ? null : objects.querySelector('[data-id="' + id + '"]');
        if (!g) continue;
        const b = g.getBBox();
        draft.appendChild(el("rect", {
          x: b.x - 4 + (dx || 0), y: b.y - 4 + (dy || 0), width: b.width + 8, height: b.height + 8,
          fill: "none", stroke: "#2563eb", "stroke-width": 1, "stroke-dasharray": "4 3",
        }));
      }
    }

    function render() {
      const items = [];
      for (const d of D.describe(scene)) {
        const g = el("g", { "data-id": d.id });
        const shape = el(d.tag, d.attrs);
        if (d.tag === "text") {
          shape.setAttribute("dominant-baseline", "hanging");
          d.lines.forEach((line, i) => {
            const t = el("tspan", { x: d.attrs.x, dy: i ? "1.2em" : 0 });
            t.textContent = line;
            shape.appendChild(t);
          });
        }
        g.appendChild(shape);
        if (d.tag !== "text" && d.lines.length && d.labelAt) {
          const label = el("text", { x: d.labelAt.x, y: d.labelAt.y, class: "label", fill: d.attrs.stroke });
          label.textContent = d.lines.join(" ");
          g.appendChild(label);
        }
        items.push(g);
      }
      objects.replaceChildren(...items);
      keepTextInside();
      if (selected !== null && !scene.objects.some(o => o.id === selected)) selected = null;
      showSelection();
    }

    // A text or a label that would run off the drawing area is moved in far enough to
    // be read whole. Only how it is shown changes, not the object.
    function keepTextInside() {
      const view = svg.viewBox.baseVal;
      if (!view || !view.width) return;
      for (const text of objects.querySelectorAll("text")) {
        const b = text.getBBox();
        const dx = D.shiftInto(b.x, b.width, view.width);
        if (dx) text.setAttribute("transform", "translate(" + dx + " 0)");
      }
    }

    async function load() {
      try {
        scene = await invoke("get_scene");
        render();
      } catch (err) {
        say(String(err));
      }
    }

    async function send(ops) {
      try {
        await invoke("edit_scene", { change: { base: scene.revision, ops } });
        say("");
      } catch (err) {
        say(D.refusal(err).text);
      }
      await load();
    }

    svg.addEventListener("pointerdown", (ev) => {
      if (ev.button !== 0) return;
      const p = at(ev);
      const hit = objectAt(ev);
      if (tool === "select") {
        selected = hit;
        showSelection();
        if (hit !== null) gesture = { start: p, id: hit };
      } else if (tool === "connector") {
        if (hit === null) return;
        if (connectFrom === null) {
          connectFrom = hit;
          say("Click the object to connect it to.");
          showSelection();
        } else {
          const op = D.connectOp(scene, connectFrom, hit, D.pen(color));
          connectFrom = null;
          say(op ? "" : "A connector joins two different objects, not connectors.");
          if (op) send([op]); else showSelection();
        }
        return;
      } else if (tool === "text") {
        // Kept from moving the focus off a text field opened for it.
        ev.preventDefault();
        onText(p);
        return;
      } else {
        gesture = { start: p, points: [p] };
      }
      if (gesture) svg.setPointerCapture(ev.pointerId);
    });

    svg.addEventListener("pointermove", (ev) => {
      if (!gesture) return;
      const p = at(ev);
      if (tool === "select") {
        showSelection(p.x - gesture.start.x, p.y - gesture.start.y);
        const g = objects.querySelector('[data-id="' + gesture.id + '"]');
        if (g) g.setAttribute("transform", "translate(" + (p.x - gesture.start.x) + " " + (p.y - gesture.start.y) + ")");
        return;
      }
      gesture.points.push(p);
      const preview = { stroke: D.pen(color).stroke, fill: "none", "stroke-width": 1.5, "stroke-dasharray": "5 3" };
      if (tool === "stroke") {
        draft.replaceChildren(el("polyline", { points: gesture.points.map(q => q.x + "," + q.y).join(" "), ...preview, "stroke-dasharray": "" }));
      } else {
        const b = D.boxFrom(gesture.start, p);
        draft.replaceChildren(tool === "ellipse"
          ? el("ellipse", { cx: b.x + b.width / 2, cy: b.y + b.height / 2, rx: b.width / 2, ry: b.height / 2, ...preview })
          : el("rect", { ...b, ...preview }));
      }
    });

    function end(ev, cancelled) {
      if (!gesture) return;
      const g = gesture;
      gesture = null;
      draft.replaceChildren();
      // Without a change to send, read the scene again: changes made during the gesture
      // were not drawn.
      if (cancelled) { load(); return; }
      const p = at(ev);
      const op = tool === "select"
        ? D.moveOp(scene.objects.find(x => x.id === g.id), p.x - g.start.x, p.y - g.start.y)
        : D.createOp(tool, g.start, p, g.points.concat([p]), null, D.pen(color));
      if (op) send([op]); else load();
    }
    svg.addEventListener("pointerup", (ev) => end(ev, false));
    svg.addEventListener("pointercancel", (ev) => end(ev, true));

    return {
      at,
      load,
      busy: () => gesture !== null,
      setTool(name) {
        if (name === tool) return;
        tool = name;
        connectFrom = null;
        showSelection();
      },
      setColor(value) {
        color = value;
      },
      // The object under a pointer event becomes the selection.
      select(ev) {
        selected = objectAt(ev);
        showSelection();
      },
      // False when there is no text to add.
      addText(p, text) {
        const op = D.createOp("text", p, null, null, text, D.pen(color));
        if (op) send([op]);
        return !!op;
      },
      deleteSelected() {
        if (selected === null) { say("Select an object first."); return; }
        const id = selected;
        selected = null;
        send(D.deleteOps(scene, id));
      },
      // Every drawing, the model's too; undo brings them back.
      async clear() {
        selected = null;
        connectFrom = null;
        await load();
        for (const ops of D.clearOps(scene)) await send(ops);
      },
      async undo() {
        try {
          await invoke("undo_scene", { base: scene.revision });
          say("");
        } catch (err) {
          say(D.refusal(err).text);
        }
        await load();
      },
      clearSelection() {
        connectFrom = null;
        selected = null;
        showSelection();
      },
    };
  };
})(this);
