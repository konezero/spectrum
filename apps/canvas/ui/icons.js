// The drawing tools' icons, shared by the tool window, the layer's menu and the board.
// A button names its icon with data-icon; its words stay in title and aria-label.
((root) => {
  const PATHS = {
    select: '<path d="M6 3l13 9-7 1.2L8.5 20z"/>',
    rect: '<rect x="4" y="6" width="16" height="12" rx="1.5"/>',
    ellipse: '<ellipse cx="12" cy="12" rx="9" ry="7"/>',
    stroke: '<path d="M4 20l1-4L16 5l3 3L8 19z"/><path d="M14 7l3 3"/>',
    text: '<path d="M5 7V5h14v2M12 5v14M9 19h6"/>',
    connector: '<circle cx="6" cy="18" r="2.5"/><circle cx="18" cy="6" r="2.5"/><path d="M8 16l8-8"/>',
    delete: '<path d="M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13M10 11v5M14 11v5"/>',
    undo: '<path d="M9 7L4 12l5 5"/><path d="M4 12h10a6 6 0 010 12"/>',
    // The tool window's state: drawing, using the app under the drawings, or hidden.
    draw: '<path d="M4 20l1-4L16 5l3 3L8 19z"/><path d="M13 20h7"/>',
    app: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M3 9h18M11 12l6 4-3 .5-1.5 2.5z"/>',
    show: '<path d="M2 12s4-7 10-7 10 7 10 7-4 7-10 7S2 12 2 12z"/><circle cx="12" cy="12" r="3"/>',
    clear: '<path d="M4 15l9-9 7 7-6 6H9z"/><path d="M9 10l7 7M9 19h11"/>',
    hide: '<path d="M2 12s4-7 10-7 10 7 10 7-4 7-10 7S2 12 2 12z"/><path d="M4 4l16 16"/>',
    close: '<path d="M6 6l12 12M18 6L6 18"/>',
  };
  function set(button, name) {
    button.innerHTML = '<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" ' +
      'stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' + PATHS[name] + "</svg>";
  }
  // The pen colours as round buttons, the same in the tool window, the layer's menu and
  // the board. Styled here so that each page's button rules do not repaint them.
  function swatches(container, pick) {
    for (const { name, value } of root.SceneDraw.PEN_COLORS) {
      const b = document.createElement("button");
      b.type = "button";
      b.dataset.color = value;
      b.title = root.I18n.t(name);
      b.setAttribute("aria-label", b.title);
      Object.assign(b.style, { width: "18px", height: "18px", flex: "0 0 auto", padding: "0",
        borderRadius: "50%", border: "1px solid #888", background: value, outlineOffset: "1px" });
      b.addEventListener("click", () => pick(value));
      container.appendChild(b);
    }
  }
  function markColor(container, color) {
    for (const b of container.querySelectorAll("[data-color]")) {
      const on = b.dataset.color === color;
      b.setAttribute("aria-pressed", String(on));
      b.style.outline = on ? "2px solid #2563eb" : "none";
    }
  }
  root.Icons = { set, PATHS, swatches, markColor };
  for (const button of document.querySelectorAll("[data-icon]")) set(button, button.dataset.icon);
})(this);
