// The card that asks the person about one tool call of the Desktop chat: what it shows
// and which key means what. Everything from the provider is shown as text.
((root) => {
  // Control, direction and zero-width characters can make a command read as another
  // one, so they are written out. New lines and tabs stay.
  const HIDDEN = /[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u00ad\u061c\u180e\u200b-\u200f\u2028-\u202e\u2060-\u206f\ufeff]/g;
  const visible = (text) => text.replace(HIDDEN,
    (c) => "\\u" + c.charCodeAt(0).toString(16).padStart(4, "0"));

  // In the person's language (see i18n.js); English where that is not loaded.
  const t = (text, values) => root.I18n ? root.I18n.t(text, values)
    : text.replace(/\{(\w+)\}/g, (all, k) => values[k]);

  // The question, the command or arguments, and whatever else the call carries.
  function describe(approval) {
    const input = approval.input;
    const json = (value) => visible(JSON.stringify(value, null, 2) ?? String(value));
    const tool = visible(approval.tool);
    if (input && typeof input.command === "string") {
      const { command, ...rest } = input;
      return {
        always: t("4. Always allow any {tool} command in this session", { tool }),
        question: t("Allow Claude to run this {tool} command?", { tool }),
        body: visible(command),
        more: Object.keys(rest).length ? json(rest) : "",
      };
    }
    return {
      question: t("Allow Claude to use {tool}?", { tool }),
      body: json(input),
      more: "",
      always: t("4. Always allow {tool} in this session", { tool }),
    };
  }

  // A number key answers only as a single, deliberate press.
  function choiceForKey(event) {
    if (event.repeat || event.isComposing || event.ctrlKey || event.altKey || event.metaKey ||
        event.shiftKey) return null;
    return { 1: "allow", 2: "deny", 3: "instead", 4: "always" }[event.key] || null;
  }

  const api = { visible, describe, choiceForKey };
  if (typeof module !== "undefined" && module.exports) module.exports = api;
  else root.Approval = api;
})(this);
