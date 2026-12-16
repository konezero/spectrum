// The drawing layer over the observed window. While drawing, the mouse draws here;
// while using the app (and while the model holds an input lease) the window lets the
// mouse through, so nothing here is reached.
(function () {
  "use strict";
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;
  const { t } = window.I18n;
  const svg = document.getElementById("scene");
  const typed = document.getElementById("typed");
  const menu = document.getElementById("menu");
  const note = document.getElementById("note");
  const say = (text) => { note.textContent = t(text || ""); };
  let textAt = null;
  let menuAt = null;

  const board = window.SceneBoard({
    svg,
    objects: document.getElementById("objects"),
    draft: document.getElementById("draft"),
    invoke,
    say,
    onText(p) {
      textAt = p;
      typed.value = "";
      typed.style.display = "block";
      typed.style.left = Math.min(p.x, innerWidth - typed.offsetWidth - 4) + "px";
      typed.style.top = Math.min(p.y, innerHeight - typed.offsetHeight - 4) + "px";
      typed.focus();
    },
  });

  function closeText(keep) {
    if (textAt && keep) board.addText(textAt, typed.value);
    textAt = null;
    typed.style.display = "none";
  }
  typed.addEventListener("keydown", (ev) => {
    ev.stopPropagation();
    if (ev.key === "Enter" && !ev.isComposing) closeText(true);
    else if (ev.key === "Escape") closeText(false);
  });
  typed.addEventListener("blur", () => closeText(true));

  const closeMenu = () => { menu.style.display = "none"; };
  const colors = menu.querySelector(".colors");
  window.Icons.swatches(colors, (color) => invoke("layer_change", { color }));
  svg.addEventListener("contextmenu", (ev) => {
    ev.preventDefault();
    closeText(true);
    board.select(ev);
    menuAt = board.at(ev);
    menu.style.display = "block";
    menu.style.left = Math.max(4, Math.min(ev.clientX, innerWidth - menu.offsetWidth - 4)) + "px";
    menu.style.top = Math.max(4, Math.min(ev.clientY, innerHeight - menu.offsetHeight - 4)) + "px";
  });
  document.addEventListener("contextmenu", (ev) => ev.preventDefault());
  svg.addEventListener("pointerdown", closeMenu);

  const actions = {
    ask: () => invoke("bring_chat", {
      text: t("About the spot at {x}, {y} of the drawing layer: ", { x: Math.round(menuAt.x), y: Math.round(menuAt.y) }),
    }),
    delete: () => board.deleteSelected(),
    clear: () => board.clear(),
    undo: () => board.undo(),
    use: () => invoke("layer_change", { drawing: false }),
    chat: () => invoke("bring_chat", { text: null }),
    hide: () => invoke("layer_change", { hidden: true }),
    off: () => invoke("layer_on", { on: false }),
  };
  menu.addEventListener("click", (ev) => {
    const b = ev.target.closest("button");
    if (!b) return;
    closeMenu();
    // A colour button has its own handler.
    if (b.dataset.color) return;
    if (b.dataset.tool) invoke("layer_change", { tool: b.dataset.tool });
    else Promise.resolve(actions[b.dataset.do]()).catch((err) => say(String(err)));
  });

  document.addEventListener("keydown", (ev) => {
    if (ev.target.closest && ev.target.closest("input")) return;
    if (ev.key === "Delete" || ev.key === "Backspace") { ev.preventDefault(); board.deleteSelected(); }
    else if ((ev.ctrlKey || ev.metaKey) && ev.key.toLowerCase() === "z") { ev.preventDefault(); board.undo(); }
    else if (ev.key === "Escape") {
      if (menu.style.display === "block") closeMenu();
      else invoke("layer_on", { on: false });
    }
  });

  async function showLayer() {
    const layer = await invoke("layer_state");
    board.setTool(layer.tool);
    board.setColor(layer.color);
    window.Icons.markColor(colors, layer.color);
    document.body.classList.toggle("drawing", layer.drawing && !layer.hidden);
    document.body.classList.toggle("hidden", layer.hidden);
    for (const b of menu.querySelectorAll("[data-tool]")) {
      b.setAttribute("aria-pressed", String(b.dataset.tool === layer.tool));
    }
    if (!layer.drawing || !layer.on) { closeMenu(); closeText(true); }
  }

  // The model's pointer when it was given a place on the drawing area; screen places
  // are drawn by the overlay.
  async function showPointer() {
    const state = await invoke("get_state");
    const p = state.board && state.board.assistant_pointer;
    const llm = document.getElementById("llm-pointer");
    llm.style.display = p ? "" : "none";
    if (p) llm.setAttribute("transform", "translate(" + p.x + " " + p.y + ")");
  }

  const update = window.SceneDraw.singleFlight(async () => {
    showPointer();
    if (!board.busy()) await board.load();
  });
  listen("layer-changed", () => { showLayer(); });
  listen("workspace-changed", () => { update(); });
  showLayer();
  update();
})();
