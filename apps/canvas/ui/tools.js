// The tool window above the observed window.
(function () {
  "use strict";
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;
  const { t } = window.I18n;
  const mode = document.getElementById("mode");
  const area = document.getElementById("area");
  let state = { drawing: true, hidden: false, tool: "rect" };
  const colors = document.getElementById("colors");
  window.Icons.swatches(colors, (color) => invoke("layer_change", { color }));

  async function show() {
    state = await invoke("layer_state");
    window.Icons.markColor(colors, state.color);
    const drawing = state.drawing && !state.hidden;
    window.Icons.set(mode, drawing ? "draw" : "app");
    mode.setAttribute("aria-label", t(drawing ? "Drawing mode" : "Using app"));
    mode.title = mode.getAttribute("aria-label") + " (Ctrl+Shift+D)";
    mode.setAttribute("aria-pressed", String(drawing));
    window.Icons.set(area, state.hidden ? "hide" : "show");
    area.setAttribute("aria-pressed", String(state.hidden));
    area.title = t(state.hidden ? "Show the drawing layer" : "Hide the drawing layer");
    area.setAttribute("aria-label", area.title);
    for (const b of document.querySelectorAll("[data-tool]")) {
      b.setAttribute("aria-pressed", String(drawing && b.dataset.tool === state.tool));
    }
  }
  mode.addEventListener("click", () => invoke("layer_change",
    state.hidden ? { hidden: false, drawing: true } : { drawing: !state.drawing }));
  // Hidden, nothing lies over the window: it is used as it is.
  area.addEventListener("click", () => invoke("layer_change", { hidden: !state.hidden }));
  document.getElementById("clear").addEventListener("click", async () => {
    const scene = await invoke("get_scene");
    let base = scene.revision;
    for (const ops of window.SceneDraw.clearOps(scene)) {
      // Refused when the scene changed meanwhile; what is left stays.
      const done = await invoke("edit_scene", { change: { base, ops } }).catch(() => null);
      if (!done) break;
      base = (await invoke("get_scene")).revision;
    }
  });
  for (const b of document.querySelectorAll("[data-tool]")) {
    b.addEventListener("click", () => invoke("layer_change", { tool: b.dataset.tool, hidden: false }));
  }
  document.getElementById("undo").addEventListener("click", async () => {
    const scene = await invoke("get_scene");
    // Refused when there is nothing of the person's to undo.
    invoke("undo_scene", { base: scene.revision }).catch(() => {});
  });
  document.getElementById("off").addEventListener("click", () => invoke("layer_on", { on: false }));
  document.addEventListener("contextmenu", (ev) => ev.preventDefault());
  listen("layer-changed", () => { show(); });
  show();
})();
