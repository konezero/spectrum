//! MCP rendering of Phase 3 scale and observed-object tracking.
//! See `docs/phase3-perception-design.md#mcp-exposure`.
//!
//! - [`scale_json`] renders a platform-reported window scale for `state`.
//! - [`annotate_measure`] adds best-effort `track_id`s to the contrast components of
//!   an attached `measure` response with `include_components: true`.
//!
//! This module holds no tracking state. The tracks belong to the attachment's runtime
//! [`Session`] ([`Session::track_components`]): a new attachment starts with none, and
//! closing or dropping the session ends them.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use spectrum_contracts::{FrameId, Generation, Rect};
use spectrum_horizon::scale::WindowScale;
use spectrum_runtime::{
    COMPONENT_MIN_IOU, ComponentScope, FrameTracks, Link, LostReason, Session, TRACK_METHOD,
};

use crate::wait_response::AttachedMeasureOptions;

/// The `scale` field of `state` for a window, or unknown with a reason.
pub(crate) fn scale_json(scale: Option<WindowScale>) -> Value {
    match scale {
        Some(scale) => json!({
            "physical_per_logical": scale.physical_per_logical,
            "dpi": scale.dpi,
            "provenance": "native",
            "source": scale.source.as_str(),
            "logical_unit": "1/96 inch",
            "sampled": "at_request"
        }),
        None => json!({
            "physical_per_logical": null,
            "provenance": "unknown",
            "reason": if cfg!(windows) {
                "the window's DPI was not reported"
            } else {
                "no scale source is used on this platform"
            }
        }),
    }
}

/// Adds tracking to a successful attached measure response. The response is returned
/// unchanged when components were not requested or its shape is unexpected.
pub(crate) fn annotate_measure(
    session: &Arc<Mutex<Session>>,
    options: &AttachedMeasureOptions,
    content: Vec<Value>,
    max_grouped_bytes: usize,
) -> Vec<Value> {
    if !options.include_components || content.len() != 1 {
        return content;
    }
    let Some(Ok(mut metadata)) = content[0]["text"]
        .as_str()
        .map(serde_json::from_str::<Value>)
    else {
        return content;
    };
    let (Some(generation), Some(frame)) = (
        metadata["generation"].as_u64().map(Generation),
        metadata["frame"].as_u64().map(FrameId),
    ) else {
        return content;
    };
    let grouped = metadata["regions"].is_array();
    if grouped && metadata["regions"].as_array().map(Vec::len) != Some(options.regions.len()) {
        return content;
    }
    let mut session = session.lock().unwrap_or_else(|e| e.into_inner());
    for (index, region) in options.regions.iter().enumerate() {
        let roi = if grouped {
            &mut metadata["regions"][index]
        } else {
            &mut metadata
        };
        let scope = ComponentScope {
            region: *region,
            tolerance: options.tolerance,
            inset: options.inset,
        };
        roi["contrast_components"]["tracking"] =
            track_roi(&mut session, scope, generation, frame, roi);
    }
    drop(session);
    let mut text = metadata.to_string();
    if grouped && text.len() > max_grouped_bytes {
        for roi in metadata["regions"].as_array_mut().into_iter().flatten() {
            let tracking = &mut roi["contrast_components"]["tracking"];
            if tracking["lost"].is_array() {
                tracking["lost"] = json!([]);
                tracking["lost_omitted"] = json!(true);
            }
        }
        text = metadata.to_string();
        if text.len() > max_grouped_bytes {
            return content;
        }
    }
    vec![json!({"type":"text","text":text})]
}

fn unavailable(reason: impl Into<String>) -> Value {
    json!({"status":"unavailable","reason":reason.into()})
}

fn rect_of(item: &Value) -> Option<Rect> {
    let b = item["bounds"].as_array()?;
    let n = |i: usize| b.get(i)?.as_u64().and_then(|v| u32::try_from(v).ok());
    Some(Rect {
        x: n(0)?,
        y: n(1)?,
        width: n(2)?,
        height: n(3)?,
    })
}

fn track_roi(
    session: &mut Session,
    scope: ComponentScope,
    generation: Generation,
    frame: FrameId,
    roi: &mut Value,
) -> Value {
    let Some(items) = roi["contrast_components"]["items"].as_array_mut() else {
        return unavailable("the response has no component items");
    };
    let Some(bounds) = items.iter().map(rect_of).collect::<Option<Vec<_>>>() else {
        return unavailable("a component has malformed bounds");
    };
    let report = match session.track_components(scope, generation, frame, &bounds) {
        Ok(report) => report,
        Err(error) => return unavailable(error.to_string()),
    };
    render(items, &report)
}

fn render(items: &mut [Value], report: &FrameTracks) -> Value {
    for (item, tracked) in items.iter_mut().zip(&report.observations) {
        item["track_id"] = json!(tracked.track.0);
        item["track"] = match tracked.link {
            Link::Continued { from_frame, iou } => json!({
                "link":"continued",
                "from_frame":from_frame.0,
                "iou":(iou * 10_000.0).round() / 10_000.0
            }),
            Link::New { possible_split_of } => json!({
                "link":"new",
                "possible_split_of":possible_split_of.map(|t| t.0)
            }),
            Link::SameFrame => json!({"link":"same_frame"}),
        };
    }
    let lost = report
        .lost
        .iter()
        .map(|l| {
            json!({
                "track_id":l.track.0,
                "last_frame":l.last_frame.0,
                "last_bounds":[l.last_bounds.x,l.last_bounds.y,l.last_bounds.width,l.last_bounds.height],
                "reason":match l.reason {
                    LostReason::Unmatched => "unmatched",
                    LostReason::GenerationChanged => "generation_changed",
                },
                "possible_merge_into":l.possible_merge_into.map(|t| t.0)
            })
        })
        .collect::<Vec<_>>();
    json!({
        "status":"tracked",
        "provenance":"inferred",
        "method":TRACK_METHOD,
        "min_iou":COMPONENT_MIN_IOU,
        "confidence":null,
        "confidence_method":"not_calibrated",
        "scope":"target_session_region_tolerance_inset",
        "lost":lost
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_contracts::Delivery;
    use spectrum_horizon::synthetic::SyntheticSource;
    use spectrum_runtime::SessionConfig;

    /// A pumped session at generation 1, as an attachment would hold.
    fn session() -> Arc<Mutex<Session>> {
        let mut session = Session::attach(
            SyntheticSource::new(64, 64, Delivery::Polled),
            SessionConfig::default(),
        );
        session.pump().unwrap();
        Arc::new(Mutex::new(session))
    }

    fn options(regions: Vec<Rect>) -> AttachedMeasureOptions {
        AttachedMeasureOptions {
            regions,
            tolerance: 8,
            inset: 0,
            include_components: true,
        }
    }

    fn roi(items: &[[u32; 4]]) -> Value {
        json!({"contrast_components":{
            "items":items.iter().map(|b| json!({"bounds":b,"pixels":1})).collect::<Vec<_>>()
        }})
    }

    fn single(generation: u64, frame: u64, items: &[[u32; 4]]) -> Vec<Value> {
        let mut m = roi(items);
        m["generation"] = json!(generation);
        m["frame"] = json!(frame);
        vec![json!({"type":"text","text":m.to_string()})]
    }

    fn parse(content: &[Value]) -> Value {
        serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap()
    }

    fn ids(v: &Value) -> Vec<u64> {
        v["contrast_components"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["track_id"].as_u64().unwrap())
            .collect()
    }

    const REGION: Rect = Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 64,
    };

    #[test]
    fn ids_persist_across_calls_and_belong_to_the_attachment_session() {
        let s = session();
        let o = options(vec![REGION]);
        let a = parse(&annotate_measure(
            &s,
            &o,
            single(1, 10, &[[0, 0, 10, 10], [30, 0, 10, 10]]),
            16384,
        ));
        assert_eq!(ids(&a), vec![1, 2]);
        let tracking = &a["contrast_components"]["tracking"];
        assert_eq!(tracking["status"], "tracked");
        assert_eq!(tracking["provenance"], "inferred");
        assert_eq!(tracking["method"], "greedy_iou");
        assert_eq!(tracking["confidence_method"], "not_calibrated");
        assert_eq!(a["contrast_components"]["items"][0]["track"]["link"], "new");

        let b = parse(&annotate_measure(
            &s,
            &o,
            single(1, 11, &[[2, 0, 10, 10], [32, 0, 10, 10], [50, 50, 5, 5]]),
            16384,
        ));
        assert_eq!(ids(&b), vec![1, 2, 3]);
        assert_eq!(
            b["contrast_components"]["items"][0]["track"]["link"],
            "continued"
        );

        let again = parse(&annotate_measure(
            &s,
            &o,
            single(1, 11, &[[2, 0, 10, 10], [32, 0, 10, 10], [50, 50, 5, 5]]),
            16384,
        ));
        assert_eq!(ids(&again), vec![1, 2, 3]);
        assert_eq!(
            again["contrast_components"]["items"][0]["track"]["link"],
            "same_frame"
        );

        let c = parse(&annotate_measure(
            &s,
            &o,
            single(1, 12, &[[2, 0, 10, 10], [32, 0, 10, 10]]),
            16384,
        ));
        let lost = &c["contrast_components"]["tracking"]["lost"];
        assert_eq!(lost[0]["track_id"], 3);
        assert_eq!(lost[0]["reason"], "unmatched");

        // A frame from an older generation than the surface is refused without ids.
        let stale = parse(&annotate_measure(
            &s,
            &o,
            single(0, 14, &[[2, 0, 10, 10]]),
            16384,
        ));
        assert_eq!(
            stale["contrast_components"]["tracking"]["status"],
            "unavailable"
        );
        assert!(stale["contrast_components"]["items"][0]["track_id"].is_null());

        // Another attachment (session) starts from scratch.
        let other = session();
        let e = parse(&annotate_measure(
            &other,
            &o,
            single(1, 15, &[[2, 0, 10, 10]]),
            16384,
        ));
        assert_eq!(ids(&e), vec![1]);

        // Closing the attachment's session ends its tracks; later calls are refused.
        s.lock().unwrap().close();
        assert_eq!(s.lock().unwrap().component_tracks().live_tracks(), 0);
        let closed = parse(&annotate_measure(
            &s,
            &o,
            single(1, 16, &[[2, 0, 10, 10]]),
            16384,
        ));
        assert_eq!(
            closed["contrast_components"]["tracking"]["status"],
            "unavailable"
        );
    }

    #[test]
    fn grouped_regions_track_separately_with_unique_ids_and_respect_the_cap() {
        let s = session();
        let r2 = Rect {
            x: 0,
            y: 0,
            width: 32,
            height: 32,
        };
        let o = options(vec![REGION, r2]);
        let grouped = |frame: u64| {
            let m = json!({
                "generation":1,"frame":frame,
                "regions":[roi(&[[0, 0, 10, 10]]), roi(&[[0, 0, 10, 10]])]
            });
            vec![json!({"type":"text","text":m.to_string()})]
        };
        let out = parse(&annotate_measure(&s, &o, grouped(1), 16384));
        assert_eq!(ids(&out["regions"][0]), vec![1]);
        assert_eq!(ids(&out["regions"][1]), vec![2]);
        let out = parse(&annotate_measure(&s, &o, grouped(2), 16384));
        assert_eq!(ids(&out["regions"][0]), vec![1]);
        assert_eq!(ids(&out["regions"][1]), vec![2]);

        // Over the cap, the untracked response is returned unchanged.
        let original = grouped(3);
        assert_eq!(annotate_measure(&s, &o, original.clone(), 10), original);

        // A response with fewer regions than requested is returned unchanged.
        let three = options(vec![REGION, r2, r2]);
        let original = grouped(4);
        assert_eq!(
            annotate_measure(&s, &three, original.clone(), 16384),
            original
        );
    }

    #[test]
    fn without_components_the_response_is_unchanged() {
        let s = session();
        let mut o = options(vec![REGION]);
        o.include_components = false;
        let original = single(1, 1, &[[0, 0, 1, 1]]);
        assert_eq!(annotate_measure(&s, &o, original.clone(), 16384), original);
    }

    #[test]
    fn scale_json_is_known_or_explicitly_unknown() {
        use spectrum_horizon::scale::ScaleSource;
        let known = scale_json(Some(WindowScale {
            dpi: 144,
            physical_per_logical: 1.5,
            source: ScaleSource::WindowDpi,
        }));
        assert_eq!(known["physical_per_logical"], 1.5);
        assert_eq!(known["provenance"], "native");
        assert_eq!(known["source"], "window_dpi");
        let unknown = scale_json(None);
        assert!(unknown["physical_per_logical"].is_null());
        assert_eq!(unknown["provenance"], "unknown");
    }
}
