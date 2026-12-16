use crate::api::Shared;
use crate::observe::Target;
use crate::{access, redact, targets};
use serde_json::{Value, json};
use spectrum_contracts::{ErrorKind, Rect, SpectrumError};
use spectrum_observe::values::{ElementQuery, elements_json, lines_json, squashed};

fn invalid(detail: impl Into<String>) -> SpectrumError {
    SpectrumError::new(ErrorKind::InvalidArgument, detail)
}

/// The designated window and where it is, or why no values can be read.
struct DesignatedWindow {
    observer: std::sync::Arc<crate::observe::Observer>,
    id: u64,
    bounds: targets::Bounds,
}

fn window_from(
    observer: Option<std::sync::Arc<crate::observe::Observer>>,
    bounds_for: impl FnOnce(u64) -> Option<targets::Bounds>,
) -> Result<DesignatedWindow, SpectrumError> {
    let Some(observer) = observer else {
        return Err(SpectrumError::new(
            ErrorKind::Unsupported,
            "values are read only from a designated window",
        ));
    };
    let id = match &observer.target {
        Target::Window { id, .. } => *id,
        Target::Screen => {
            return Err(SpectrumError::new(
                ErrorKind::Unsupported,
                "values are read only from a designated window",
            ));
        }
    };
    let bounds = bounds_for(id)
        .ok_or_else(|| SpectrumError::new(ErrorKind::StaleReference, "the window is gone"))?;
    Ok(DesignatedWindow {
        observer,
        id,
        bounds,
    })
}

fn window(shared: &Shared) -> Result<DesignatedWindow, SpectrumError> {
    window_from(shared.observer(), targets::bounds)
}

fn platform_error(detail: String) -> SpectrumError {
    let kind = if cfg!(windows) {
        ErrorKind::Busy
    } else {
        ErrorKind::Unsupported
    };
    SpectrumError::new(kind, detail)
}

/// `/v1/elements`.
pub fn elements(shared: &Shared, body: &Value) -> Result<Value, SpectrumError> {
    let query = ElementQuery::parse(body)?;
    let window = window(shared)?;
    let tree = access::tree(window.id).map_err(platform_error)?;
    let mut out = elements_json(
        &tree.nodes,
        (window.bounds.x, window.bounds.y),
        &query,
        shared.masking(),
        tree.complete,
    );
    // A hidden window can answer with nothing on screen: not the same as gone.
    out["visibility"] = json!(window.observer.visibility());
    Ok(out)
}

/// `/v1/text`: OCR of the newest frame, or of `region` of it; with `contains`, only
/// the lines that hold it.
pub fn text(shared: &Shared, body: &Value) -> Result<Value, SpectrumError> {
    let contains = match &body["contains"] {
        Value::Null => None,
        Value::String(s) if !squashed(s).is_empty() => Some(s.as_str()),
        _ => return Err(invalid("contains must be a non-empty string")),
    };
    let region = match &body["region"] {
        Value::Null => None,
        v => {
            let n = |i: usize| v[i].as_u64().and_then(|n| u32::try_from(n).ok());
            match (n(0), n(1), n(2), n(3)) {
                (Some(x), Some(y), Some(width), Some(height)) => Some(Rect {
                    x,
                    y,
                    width,
                    height,
                }),
                _ => return Err(invalid("region must be [x, y, width, height]")),
            }
        }
    };
    let window = window(shared)?;
    let observer = &window.observer;
    let frame = observer
        .newest()
        .ok_or_else(|| SpectrumError::new(ErrorKind::Busy, "the window has no frame yet"))?
        .frame;
    let mut image = observer.image(Some(frame.0), None)?;
    if let Some(region) = region {
        redact::check_region(&image, region)?;
    }
    let masking = shared.masking();
    // The whole frame is read, whatever region is asked for, so that no secret is cut
    // at its edge. Fields to keep unread are painted over first.
    let lines = redact::read_text(
        &mut image,
        masking,
        Some((window.id, Some((window.bounds.x, window.bounds.y)))),
    )
    .map_err(platform_error)?;
    let mut out = lines_json(&lines, region, contains, masking);
    out["frame"] = json!(frame.0);
    // A hidden window shows nothing new: its old text is not proof of what is there.
    out["visibility"] = json!(observer.visibility());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Observer;
    use spectrum_contracts::Delivery;
    use spectrum_horizon::synthetic::SyntheticSource;
    use std::sync::Arc;

    fn synthetic_window(id: u64) -> Arc<Observer> {
        Observer::start(
            SyntheticSource::new(64, 48, Delivery::ChangeDriven),
            Target::Window {
                id,
                title: format!("window-{id}"),
                process: "synthetic.exe".into(),
                pid: Some(id as u32),
            },
            false,
        )
    }

    #[test]
    fn window_snapshot_keeps_observer_when_designation_changes_during_bounds_lookup() {
        let first = synthetic_window(1);
        let second = synthetic_window(2);
        let mut current = Some(Arc::clone(&first));

        let snapshot = window_from(current.clone(), |id| {
            assert_eq!(id, 1);
            current = Some(Arc::clone(&second));
            Some(targets::Bounds {
                x: 10,
                y: 20,
                width: 64,
                height: 48,
            })
        })
        .unwrap();

        assert!(Arc::ptr_eq(&snapshot.observer, &first));
        assert_eq!(snapshot.id, 1);
        assert_eq!(snapshot.bounds.x, 10);
        assert_eq!(snapshot.bounds.y, 20);
        assert!(Arc::ptr_eq(current.as_ref().unwrap(), &second));
    }
}
