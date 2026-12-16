//! Shared input action parsing and receipt reporting.
use serde_json::{Value, json};
use spectrum_contracts::{Button, DeliveryStatus, InputAction, Key, Receipt};

/// A receipt as JSON: never the typed text.
pub fn receipt_json(r: &Receipt) -> Value {
    let (status, kind, detail) = match &r.delivery {
        DeliveryStatus::Sent => ("sent", None, None),
        DeliveryStatus::Partial { kind, detail } => {
            ("partial", Some(kind.as_str()), Some(detail.as_str()))
        }
        DeliveryStatus::Refused { kind, detail } => {
            ("refused", Some(kind.as_str()), Some(detail.as_str()))
        }
    };
    json!({
        "action": r.action.0,
        "kind": r.kind,
        "target": r.target.map(|(x, y)| json!({"x": x, "y": y})),
        "to": r.to.map(|(x, y)| json!({"x": x, "y": y})),
        "text_chars": r.text_len,
        "surface": r.surface.0,
        "generation": r.generation.0,
        "delivery": status,
        "error": kind.map(|k| json!({"kind": k, "detail": detail})),
        "frame_before": r.frame_before.map(|f| f.0),
        "frame_after": r.frame_after.map(|f| f.0),
    })
}

/// An action from a JSON body (local API) or a model's tool arguments.
pub fn action_from(kind: &str, args: &Value) -> Result<InputAction, String> {
    let number = |k: &str| {
        args[k]
            .as_f64()
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("{k} must be a number"))
    };
    let button = || match args["button"].as_str().unwrap_or("left") {
        "left" => Ok(Button::Left),
        "right" => Ok(Button::Right),
        "middle" => Ok(Button::Middle),
        other => Err(format!("unknown button: {other}")),
    };
    match kind {
        "focus" => Ok(InputAction::Focus),
        "hover" => Ok(InputAction::Hover {
            x: number("x")?,
            y: number("y")?,
        }),
        "drag" => Ok(InputAction::Drag {
            x: number("x")?,
            y: number("y")?,
            to_x: number("to_x")?,
            to_y: number("to_y")?,
            button: button()?,
        }),
        "click" => {
            let button = button()?;
            let count = args["count"].as_u64().unwrap_or(1);
            Ok(InputAction::Click {
                x: number("x")?,
                y: number("y")?,
                button,
                count: u8::try_from(count).map_err(|_| "count must be 1 or 2".to_owned())?,
            })
        }
        "type" => Ok(InputAction::Type {
            text: args["text"]
                .as_str()
                .ok_or("text must be a string")?
                .to_owned(),
        }),
        "key" => {
            let name = args["key"].as_str().ok_or("key must be a string")?;
            Ok(InputAction::Key {
                key: Key::parse(name).map_err(|reason| format!("key {name:?}: {reason}"))?,
            })
        }
        "scroll" => Ok(InputAction::Scroll {
            x: number("x")?,
            y: number("y")?,
            dx: args["dx"].as_i64().unwrap_or(0).clamp(-100, 100) as i32,
            dy: args["dy"].as_i64().unwrap_or(0).clamp(-100, 100) as i32,
        }),
        other => Err(format!("unknown action: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::action_from;
    use serde_json::json;
    use spectrum_contracts::{InputAction, Key};

    #[test]
    fn key_arguments_parse_chords_and_explain_refusals() {
        assert_eq!(
            action_from("key", &json!({"key": "F11"})).unwrap(),
            InputAction::Key {
                key: Key::parse("F11").unwrap()
            }
        );
        let error = action_from("key", &json!({"key": "Alt+F4"})).unwrap_err();
        assert!(
            error.contains("Alt+F4") && error.contains("not allowed"),
            "{error}"
        );
        let error = action_from("key", &json!({"key": "Ctrl+Alt+Delete"})).unwrap_err();
        assert!(error.contains("Ctrl+Alt"), "{error}");
    }
}
