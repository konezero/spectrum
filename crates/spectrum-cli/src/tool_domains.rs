//! `spectrum mcp --tools window,see,input`: list and accept only the tools of the named
//! domains. Without the flag every tool is served. This narrows what a client is shown
//! and may call; it grants nothing (input still needs `--allow-input`) and does not
//! change how a served tool works, including its masking.

use serde_json::Value;

const DOMAINS: &[(&str, &[&str])] = &[
    (
        "window",
        &[
            "scope_status",
            "scope_end",
            "state",
            "focus",
            "target_list",
            "target_attach",
            "target_detach",
            "target_elements",
            "target_image",
            "wait_window",
        ],
    ),
    ("see", &["image", "elements", "wait_element", "wait_stable"]),
    (
        "input",
        &[
            "click",
            "hover",
            "drag",
            "scroll",
            "key",
            "type",
            "interaction_start",
            "interaction_batch",
            "interaction_finish",
            "interaction_cancel",
        ],
    ),
    (
        "display",
        &[
            "display_list",
            "display_attach",
            "display_image",
            "display_measure",
            "display_motion",
        ],
    ),
    ("ocr", &["text", "wait_text", "display_text"]),
    (
        "analysis",
        &[
            "motion",
            "history",
            "filmstrip",
            "measure",
            "response",
            "wait_response",
            "trace",
        ],
    ),
    (
        "launch",
        &["launch_status", "launch_start", "launch_close_window"],
    ),
    (
        "canvas",
        &[
            "canvas_changes",
            "canvas_draw",
            "canvas_filmstrip",
            "canvas_hide",
            "canvas_image",
            "canvas_point",
            "canvas_say",
            "canvas_scene",
            "canvas_state",
            "canvas_wait_message",
        ],
    ),
];

#[cfg(test)]
pub(crate) fn all_tools() -> impl Iterator<Item = &'static str> {
    DOMAINS.iter().flat_map(|(_, tools)| tools.iter().copied())
}

fn domain_of(tool: &str) -> Option<&'static str> {
    DOMAINS
        .iter()
        .find(|(_, tools)| tools.contains(&tool))
        .map(|(domain, _)| *domain)
}

#[derive(Debug, Default)]
pub(crate) struct Selection(Option<Vec<&'static str>>);

impl Selection {
    /// Parses the value of `--tools`: a comma-separated list of domain names.
    pub(crate) fn parse(value: Option<&str>) -> Result<Self, String> {
        let names = DOMAINS.iter().map(|(d, _)| *d).collect::<Vec<_>>();
        let usage = || {
            format!(
                "--tools needs a comma-separated list of: {}",
                names.join(", ")
            )
        };
        let mut chosen = Vec::new();
        for part in value.ok_or_else(usage)?.split(',') {
            let domain = *names
                .iter()
                .find(|d| **d == part.trim())
                .ok_or_else(usage)?;
            if !chosen.contains(&domain) {
                chosen.push(domain);
            }
        }
        Ok(Self(Some(chosen)))
    }

    fn serves(&self, tool: &str) -> bool {
        match (&self.0, domain_of(tool)) {
            (Some(chosen), Some(domain)) => chosen.contains(&domain),
            // An unknown name gets the server's ordinary answer for it.
            _ => true,
        }
    }

    /// For a `tools/call` of a tool outside the selection, why it is refused.
    pub(crate) fn refusal(&self, message: &Value) -> Option<String> {
        if message["method"] != "tools/call" {
            return None;
        }
        let tool = message["params"]["name"].as_str()?;
        if self.serves(tool) {
            return None;
        }
        Some(format!(
            "unsupported: {tool} is in the {} tool domain, and this server was started with --tools {}",
            domain_of(tool)?,
            self.0.as_deref()?.join(",")
        ))
    }

    /// Removes the tools outside the selection from a `tools/list` reply.
    pub(crate) fn filter_list(&self, reply: &mut Value) {
        if self.0.is_none() {
            return;
        }
        if let Some(tools) = reply
            .pointer_mut("/result/tools")
            .and_then(Value::as_array_mut)
        {
            tools.retain(|tool| tool["name"].as_str().is_none_or(|name| self.serves(name)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(tool: &str) -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool}})
    }

    #[test]
    fn only_the_named_domains_are_listed_and_called() {
        let selection = Selection::parse(Some("window,input")).unwrap();
        let mut reply = json!({"result":{"tools":[
            {"name":"click"}, {"name":"canvas_draw"}, {"name":"target_list"}, {"name":"text"}
        ]}});
        selection.filter_list(&mut reply);
        assert_eq!(
            reply["result"]["tools"],
            json!([{"name":"click"}, {"name":"target_list"}])
        );
        assert!(selection.refusal(&call("click")).is_none());
        assert!(selection.refusal(&call("no_such_tool")).is_none());
        let refused = selection.refusal(&call("canvas_draw")).unwrap();
        assert!(refused.contains("canvas tool domain"), "{refused}");
        assert!(refused.contains("--tools window,input"), "{refused}");
    }

    #[test]
    fn without_the_flag_nothing_is_filtered() {
        let selection = Selection::default();
        for (_, tools) in DOMAINS {
            for tool in *tools {
                assert!(selection.refusal(&call(tool)).is_none(), "{tool}");
            }
        }
    }

    #[test]
    fn unknown_and_empty_domains_are_rejected() {
        for bad in [None, Some(""), Some("window,"), Some("screen")] {
            assert!(Selection::parse(bad).is_err(), "{bad:?}");
        }
    }
}
