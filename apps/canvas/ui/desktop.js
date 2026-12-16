// The chat window's Desktop session partner: the picker, the session's state and the
// marks on messages that wait. Nothing of it shows without Universe Desktop. Every
// string from Desktop is shown as text.
(() => {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;
  const { t } = window.I18n;
  const $ = (id) => document.getElementById(id);
  const log = $("log");
  const input = $("text");
  const ordinaryHint = input.placeholder;
  let state = null;
  let picking = false;

  const fail = (e) => alert(t(String(e)));

  // A list is rebuilt only when it changed, so an open one is left alone.
  function fill(select, rows) {
    const signature = JSON.stringify(rows);
    if (select.dataset.rows === signature) return;
    select.dataset.rows = signature;
    const chosen = select.value;
    select.replaceChildren(...rows.map((r) => {
      const o = new Option(r.label, r.value);
      o.disabled = !!r.disabled;
      return o;
    }));
    if (rows.some((r) => r.value === chosen && !r.disabled)) select.value = chosen;
  }

  const provider = () => state && state.options.providers.find(
    (p) => p.catalog_id === $("desktop-provider").value);

  function renderChoices() {
    const projects = state.projects;
    fill($("desktop-project"), [{ label: t(projects.loading ? "Reading projects…" : "Project…"), value: "" }]
      .concat(projects.list.map((p) => ({ label: p.name, value: p.pwd }))));
    const pwd = $("desktop-project").value;
    const options = state.options.pwd === pwd && !state.options.loading ? state.options : null;
    fill($("desktop-provider"), (options ? options.providers : []).map(
      (p) => ({ label: p.provider + " (" + p.catalog_id + ")", value: p.catalog_id })));
    const p = options && provider();
    const plain = (s) => ({ label: s, value: s });
    fill($("desktop-model"), p ? p.models.map(plain) : []);
    fill($("desktop-effort"), p ? p.efforts.map(plain) : []);
    fill($("desktop-persona"), [{ label: t("No persona"), value: "" }].concat(
      (options ? options.personas : []).map((x) => ({
        label: (x.name || x.persona_id) + (x.available === false ? " " + t("(unavailable)") : ""),
        value: x.persona_id,
        disabled: x.available === false,
      }))));
    $("desktop-start").disabled = !(pwd && p && $("desktop-model").value && $("desktop-effort").value);
    $("desktop-picker-note").textContent =
      t(projects.error || (pwd && state.options.pwd === pwd
        ? (state.options.loading ? "Reading the choices…" : state.options.error || "")
        : ""));
  }

  function markMessages() {
    const chat = state && state.chat;
    const queued = new Set(chat ? chat.queued : []);
    const unsent = new Set(state ? state.unsent : []);
    for (const div of log.querySelectorAll(".msg.human")) {
      const revision = Number(div.dataset.revision);
      const word = unsent.has(revision) ? "not sent"
        : queued.has(revision) ? "queued"
        : chat && chat.answering === revision ? "waiting for the reply" : "";
      let tag = div.querySelector(".tag");
      if (!word) { if (tag) tag.remove(); continue; }
      if (!tag) {
        tag = document.createElement("span");
        tag.className = "where tag";
        div.appendChild(tag);
      }
      if (tag.textContent !== t(word)) tag.textContent = t(word);
    }
  }

  function renderLeftovers() {
    const box = $("desktop-leftovers");
    const signature = JSON.stringify(state.leftovers);
    if (box.dataset.rows === signature) return;
    box.dataset.rows = signature;
    box.replaceChildren(...state.leftovers.map((l) => {
      const row = document.createElement("div");
      row.textContent = t("A Desktop session was not closed ({pwd}). ", l);
      const button = (label, close) => {
        const b = document.createElement("button");
        b.type = "button";
        b.textContent = t(label);
        b.disabled = close && state.available !== "ready";
        b.addEventListener("click", () =>
          invoke("desktop_leftover", { session_id: l.session_id, close }).catch(fail));
        row.appendChild(b);
      };
      button("Close it", true);
      button("Forget", false);
      return row;
    }));
  }

  function render() {
    const panel = $("desktop");
    const chat = state.chat;
    // Without Desktop the chat window is as it was.
    panel.hidden = state.available === "absent" || state.available === "checking";
    if (chat) picking = false;
    let line = "";
    if (state.available === "too_old") line = t("Universe Desktop is too old for a chat session.");
    else if (state.available === "unavailable") line = t("Universe Desktop is unavailable: {why}", { why: state.why });
    if (chat) {
      const words = {
        starting: "starting…",
        open: chat.answering !== null ? "thinking…" : "ready",
        failed: "not reachable",
        ended: "ended",
      };
      line = t("Desktop session: {project} · {model} ({effort}) — {state}",
        { ...chat, state: t(words[chat.phase]) });
    }
    $("desktop-status").textContent = line;
    $("desktop-detail").textContent = t((chat && chat.detail) || "");
    $("desktop-notice").textContent = t(state.notice || "");
    $("desktop-approval-note").textContent = !chat ? ""
      : t(chat.approvals_unsupported ? "Tool approvals are not available for this provider."
      : chat.approval_note || "");
    const allowed = (chat && chat.always_allowed) || [];
    $("desktop-allowed").hidden = !allowed.length;
    $("desktop-allowed").firstElementChild.textContent =
      t("Not asking for: {tools}", { tools: allowed.map(window.Approval.visible).join(", ") });
    renderApproval((chat && chat.approval) || null);
    const ready = state.available === "ready";
    $("desktop-open").hidden = !ready || picking || (!!chat && chat.phase !== "ended");
    $("desktop-open").textContent = t(chat ? "New Desktop session" : "Desktop session");
    $("desktop-picker").hidden = !picking;
    $("desktop-retry").hidden = !chat || chat.phase !== "failed";
    $("desktop-end").hidden = !chat;
    $("desktop-end").textContent = t(chat && chat.phase === "ended" ? "Leave Desktop" : "End");
    input.placeholder = chat ? t("Message the Desktop session") : ordinaryHint;
    if (picking) renderChoices();
    renderLeftovers();
    markMessages();
  }

  // The tool request on screen, and whether its choices take clicks and keys yet.
  const card = $("approval");
  const choices = [...card.querySelectorAll("button[data-choice]")];
  const instead = $("approval-instead");
  const insteadText = $("approval-text");
  let shown = null;
  let armed = false;
  let armTimer = null;
  let clock = null;

  function attention(on) {
    const tauriWindow = window.__TAURI__.window;
    if (!tauriWindow) return;
    tauriWindow.getCurrentWindow()
      .requestUserAttention(on ? tauriWindow.UserAttentionType.Critical : null)
      .catch(() => {});
  }

  function arm(on) {
    armed = on;
    for (const button of choices) button.disabled = !on;
  }

  function countdown() {
    const left = Math.ceil((shown.expires_at_ms - Date.now()) / 1000);
    const body = $("approval-body");
    const hidden = body.scrollHeight > body.clientHeight + 1 ? t(" Scroll to see all of it.") : "";
    $("approval-left").textContent = left > 0
      ? t("Refused in {s} s if not answered.", { s: left }) + hidden
      : t("Expired: refused.");
    if (left <= 0) arm(false);
  }

  function renderApproval(approval) {
    const ref = approval && approval.request_ref;
    if ((shown && shown.request_ref) === (ref || null)) return;
    clearTimeout(armTimer);
    clearInterval(clock);
    // What was being typed for a request that is gone is not thrown away.
    if (insteadText.value && !input.value) input.value = insteadText.value;
    insteadText.value = "";
    instead.hidden = true;
    shown = approval;
    card.hidden = !approval;
    arm(false);
    attention(!!approval);
    if (!approval) return;
    const text = window.Approval.describe(approval);
    $("approval-question").textContent = text.question;
    $("approval-body").textContent = text.body;
    $("approval-more").textContent = text.more;
    $("approval-always").textContent = text.always;
    $("approval-cwd").textContent = t("In {cwd}", { cwd: window.Approval.visible(approval.cwd) });
    $("approval-reason").textContent =
      approval.reason ? window.Approval.visible(approval.reason) : "";
    countdown();
    clock = setInterval(countdown, 250);
    // A card that appears under the pointer or a key press waits before it answers.
    armTimer = setTimeout(() => {
      arm(shown.expires_at_ms > Date.now());
      // Never while a message is being typed: its digits would answer.
      if (!input.value) card.focus();
    }, 1000);
  }

  function answer(allow, text, remember) {
    if (!armed || !shown) return;
    const request_ref = shown.request_ref;
    arm(false);
    insteadText.value = "";
    invoke("desktop_approval", { request_ref, allow, instead: text || null, remember: !!remember })
      .catch(fail);
  }

  function choose(choice) {
    if (!armed) return;
    if (choice === "allow") answer(true);
    else if (choice === "deny") answer(false);
    else if (choice === "always") answer(true, null, true);
    else {
      instead.hidden = false;
      insteadText.focus();
    }
  }

  for (const button of choices) button.addEventListener("click", () => choose(button.dataset.choice));
  card.addEventListener("keydown", (ev) => {
    if (ev.target === insteadText) {
      if (ev.key === "Escape") { instead.hidden = true; card.focus(); }
      return;
    }
    const choice = window.Approval.choiceForKey(ev);
    if (!choice) return;
    ev.preventDefault();
    choose(choice);
  });
  instead.addEventListener("submit", (ev) => {
    ev.preventDefault();
    const text = insteadText.value.trim();
    if (text) answer(false, text);
  });

  $("desktop-ask-again").addEventListener("click", () => invoke("desktop_ask_again").catch(fail));

  // One read at a time, so that an older answer never draws over a newer one.
  const update = window.SceneDraw.singleFlight(async () => {
    state = await invoke("desktop_state");
    render();
  });

  $("desktop-open").addEventListener("click", () => {
    picking = true;
    invoke("desktop_projects").catch(fail);
    render();
  });
  $("desktop-cancel").addEventListener("click", () => { picking = false; render(); });
  $("desktop-project").addEventListener("change", () => {
    const pwd = $("desktop-project").value;
    if (pwd) invoke("desktop_options", { pwd }).catch(fail);
    render();
  });
  $("desktop-provider").addEventListener("change", render);
  $("desktop-picker").addEventListener("submit", (ev) => {
    ev.preventDefault();
    const pwd = $("desktop-project").value;
    const persona = state.options.personas.find((x) => x.persona_id === $("desktop-persona").value);
    const project = $("desktop-project").selectedOptions[0];
    invoke("desktop_start", {
      pwd,
      project: project ? project.textContent : pwd,
      catalog_id: $("desktop-provider").value,
      model: $("desktop-model").value,
      effort: $("desktop-effort").value,
      persona_id: persona ? persona.persona_id : null,
      persona_revision: persona ? persona.revision : null,
    }).catch(fail);
  });
  $("desktop-retry").addEventListener("click", () => invoke("desktop_retry").catch(fail));
  $("desktop-end").addEventListener("click", () => invoke("desktop_end").catch(fail));

  new MutationObserver(() => { if (state) markMessages(); }).observe(log, { childList: true });
  listen("workspace-changed", () => { update(); });
  update();
})();
