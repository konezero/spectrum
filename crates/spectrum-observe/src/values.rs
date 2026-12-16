//! Values of the designated window for a harness: its accessibility elements
//! (`/v1/elements`) and the text OCR reads in it (`/v1/text`). Each request says how
//! much it needs. See docs/phase2-canvas-design.md, "Observation and privacy".
//!
//! - **Only the designated window**, never the whole screen.
//! - **Masked as what the model gets** is: while the person's masking toggle is on, and
//!   the local API cannot change it. A password field's value is never read.
//! - **Searches use only source portions that remain visible after masking and length
//!   limits**, so generated mask markers cannot count as OCR matches.
//! - Text is masked before it is cut to length, so a cut cannot split a secret past
//!   the rules.

use serde_json::{Value, json};
use spectrum_contracts::{ErrorKind, Rect, SpectrumError};

use crate::access::{Node, State};
use crate::mask;
use crate::ocr;

/// Elements in one answer, unless the request asks for fewer or more (up to the most).
const DEFAULT_ELEMENTS: usize = 100;
const MOST_ELEMENTS: usize = 500;
/// The accessibility walk itself is bounded to this many nodes. Offset pages cannot
/// address beyond one complete walk, and never create or retain a cross-call snapshot.
const MOST_ELEMENT_OFFSET: usize = crate::access::MAX_TREE_NODES;
/// Lines of text in one answer.
const MOST_LINES: usize = 300;
/// Longest name, id or value given, in characters.
const MAX_TEXT: usize = 300;
/// Longest string looked at; far more than is given, so a secret that starts within
/// what is given is seen whole.
const MAX_READ: usize = 20_000;

/// What `/v1/elements` is asked for.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ElementQuery {
    /// Only elements whose box holds this point (window pixels), smallest first.
    pub at: Option<(f64, f64)>,
    /// Only elements whose name contains this, ignoring case.
    pub name: Option<String>,
    /// Only elements of this control type ("button", "edit").
    pub kind: Option<String>,
    /// Only elements whose value contains this, ignoring case.
    pub value: Option<String>,
    pub limit: usize,
    /// Skip matching nodes in this request's fresh tree read. This is not a stable
    /// cursor across calls because each call observes a new accessibility tree.
    pub offset: usize,
    /// Also elements the window reports as off screen (scrolled away, hidden).
    pub offscreen: bool,
}

fn invalid(detail: impl Into<String>) -> SpectrumError {
    SpectrumError::new(ErrorKind::InvalidArgument, detail)
}

impl ElementQuery {
    /// From the request's JSON body; every field is optional.
    pub fn parse(body: &Value) -> Result<Self, SpectrumError> {
        let at = match &body["at"] {
            Value::Null => None,
            v if v.as_array().is_some_and(|items| items.len() == 2) => {
                match (v[0].as_f64(), v[1].as_f64()) {
                    (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Some((x, y)),
                    _ => return Err(invalid("at must be [x, y]")),
                }
            }
            _ => return Err(invalid("at must be [x, y]")),
        };
        let string = |k: &str| match &body[k] {
            Value::Null => Ok(None),
            Value::String(s) if !s.is_empty() => Ok(Some(s.clone())),
            _ => Err(invalid(format!("{k} must be a non-empty string"))),
        };
        let limit = match &body["limit"] {
            Value::Null => DEFAULT_ELEMENTS,
            v => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| (1..=MOST_ELEMENTS).contains(n))
                .ok_or_else(|| invalid(format!("limit must be 1 to {MOST_ELEMENTS}")))?,
        };
        let offset = match &body["offset"] {
            Value::Null => 0,
            v => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|offset| *offset <= MOST_ELEMENT_OFFSET)
                .ok_or_else(|| invalid(format!("offset must be 0 to {MOST_ELEMENT_OFFSET}")))?,
        };
        let offscreen = match &body["offscreen"] {
            Value::Null => false,
            Value::Bool(value) => *value,
            _ => return Err(invalid("offscreen must be a boolean")),
        };
        Ok(Self {
            at,
            name: string("name")?,
            kind: string("type")?,
            value: string("value")?,
            limit,
            offset,
            offscreen,
        })
    }
}

fn first_chars(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}

/// Masks (when `masking`) and then cuts. Counts what it masked.
fn give(text: &str, masking: bool, masked: &mut usize) -> String {
    let read = first_chars(text.trim(), MAX_READ);
    let out = if masking {
        let (out, masks) = mask::mask(read);
        *masked += masks.len();
        out
    } else {
        read.to_owned()
    };
    match out.char_indices().nth(MAX_TEXT) {
        Some((i, _)) => format!("{}…", &out[..i]),
        None => out,
    }
}

fn searchable_segments(text: &str, masking: bool) -> Vec<String> {
    let read = first_chars(text.trim(), MAX_READ);
    if masking {
        mask::searchable_segments(read, MAX_TEXT)
    } else {
        vec![first_chars(read, MAX_TEXT).to_owned()]
    }
}

fn contains_searchable(segments: &[String], wanted: &str) -> bool {
    segments
        .iter()
        .any(|segment| squashed(segment).contains(wanted))
}

fn state_json<T>(state: Option<Option<T>>, encode: impl FnOnce(T) -> Value) -> Option<Value> {
    state.map(|state| state.map_or(Value::Null, encode))
}

fn tri_state_json(state: State) -> Value {
    match state {
        State::Off => json!(false),
        State::On => json!(true),
        State::Mixed => json!("mixed"),
    }
}

/// The elements that answer `query`, as JSON with each `box` as `[x, y, width,
/// height]` in the window's pixels (`origin` is the window's top-left corner on the
/// screen). Besides `type`, `name` and `depth`, a key is left out where it would say
/// the usual thing: no box, id or value, not a password, enabled, on screen, no state.
/// `complete` is false when the tree was incomplete or a point query encountered
/// an eligible element with unknown bounds. `tree_index` and `parent_tree_index` are
/// local to this tree response; a parent can be absent from the filtered/truncated
/// `elements` array. A provider that cannot read an element's enabled state returns
/// `enabled: null` without changing tree completeness.
pub fn elements_json(
    nodes: &[Node],
    origin: (i32, i32),
    query: &ElementQuery,
    masking: bool,
    complete: bool,
) -> Value {
    let mut found: Vec<(i64, usize, Value)> = Vec::new();
    let mut query_complete = complete && nodes.len() <= crate::access::MAX_TREE_NODES;
    for (tree_index, node) in nodes.iter().take(crate::access::MAX_TREE_NODES).enumerate() {
        if node.offscreen == Some(true) && !query.offscreen {
            continue;
        }
        if query
            .kind
            .as_deref()
            .is_some_and(|k| !k.eq_ignore_ascii_case(node.kind))
        {
            continue;
        }
        let bounds = node.bounds.map(|(x, y, w, h)| {
            (
                i64::from(x) - i64::from(origin.0),
                i64::from(y) - i64::from(origin.1),
                w,
                h,
            )
        });
        let mut masked = 0;
        let name = give(&node.name, masking, &mut masked);
        if let Some(wanted) = &query.name
            && !name.to_lowercase().contains(&wanted.to_lowercase())
        {
            continue;
        }
        let id = give(&node.id, masking, &mut masked);
        // A password field's value is never given, even if one was read.
        let value = node
            .value
            .as_deref()
            .filter(|v| !node.password && !v.trim().is_empty())
            .map(|v| {
                // The label beside a value is its name or id.
                if masking && secret_by_label(node) {
                    masked += 1;
                    mask::labelled(v.trim())
                } else {
                    give(v, masking, &mut masked)
                }
            });
        if let Some(wanted) = &query.value
            && !value
                .as_deref()
                .is_some_and(|v| v.to_lowercase().contains(&wanted.to_lowercase()))
        {
            continue;
        }
        if let Some((px, py)) = query.at {
            if bounds.is_none_or(|(_, _, w, h)| w <= 0 || h <= 0) {
                query_complete = false;
            }
            let holds = bounds.is_some_and(|(x, y, w, h)| {
                (x as f64..x as f64 + f64::from(w)).contains(&px)
                    && (y as f64..y as f64 + f64::from(h)).contains(&py)
            });
            if !holds {
                continue;
            }
        }
        let area = bounds.map_or(i64::MAX, |b| i64::from(b.2) * i64::from(b.3));
        // To keep answers short, the rest is given only where it says something: a
        // harness reads these answers again with every later request.
        let parent_index = node.parent_index.filter(|parent_index| {
            *parent_index < tree_index
                && nodes
                    .get(*parent_index)
                    .is_some_and(|parent| parent.depth.checked_add(1) == Some(node.depth))
        });
        let parent_status = if node.depth == 0 && node.parent_index.is_none() {
            "root"
        } else if parent_index.is_some() {
            "known"
        } else {
            "unknown"
        };
        let mut element = json!({
            "type": node.kind,
            "name": name,
            "depth": node.depth,
            "tree_index": tree_index,
            "parent_tree_index": parent_index,
            "parent_status": parent_status,
        });
        let said = [
            ("box", bounds.map(|(x, y, w, h)| json!([x, y, w, h]))),
            ("id", (!id.is_empty()).then(|| json!(id))),
            ("value", value.map(|v| json!(v))),
            ("password", node.password.then_some(json!(true))),
        ];
        let states = [
            ("selected", state_json(node.selected, Value::Bool)),
            ("expanded", state_json(node.expanded, tri_state_json)),
            ("checked", state_json(node.checked, tri_state_json)),
        ];
        for (key, given) in said.into_iter().chain(states) {
            if let Some(given) = given {
                element[key] = given;
            }
        }
        match node.enabled {
            Some(true) => {}
            Some(false) => element["enabled"] = json!(false),
            None => element["enabled"] = Value::Null,
        }
        match node.offscreen {
            Some(true) => element["offscreen"] = json!(true),
            Some(false) => {}
            None => element["offscreen"] = Value::Null,
        }
        found.push((area, masked, element));
    }
    if query.at.is_some() {
        // Innermost first; equal boxes keep the deeper element, which comes later.
        found.reverse();
        found.sort_by_key(|f| f.0);
    }
    let matched = found.len();
    let start = query.offset.min(matched);
    let end = start.saturating_add(query.limit).min(matched);
    let truncated = end < matched;
    let page = found
        .into_iter()
        .skip(start)
        .take(end - start)
        .collect::<Vec<_>>();
    let masked: usize = page.iter().map(|f| f.1).sum();
    let mut answer = json!({
        "masking": masking,
        "masked": masked,
        "matched": matched,
        "complete": query_complete,
        "truncated": truncated,
        "elements": page.into_iter().map(|f| f.2).collect::<Vec<_>>(),
    });
    if truncated {
        answer["next_offset"] = json!(end);
    }
    answer
}

/// Whether a value of `node` is a secret by what the field is called.
fn secret_by_label(node: &Node) -> bool {
    mask::is_secret_label(&node.name) || mask::is_secret_label(&node.id)
}

/// Text without its spaces and case: OCR puts spaces where it likes.
pub fn squashed(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// OCR lines of a whole frame as JSON: those that touch `region` and hold `contains`
/// (ignoring spaces and case, in the text as given), or all. A private key block that
/// runs over several lines is masked line by line, wherever it starts.
pub fn lines_json(
    lines: &[ocr::Line],
    region: Option<Rect>,
    contains: Option<&str>,
    masking: bool,
) -> Value {
    let wanted = contains.map(squashed);
    let mut masked = 0;
    let mut matched_primary_lines = 0;
    let mut matched_alternate_lines = 0;
    let mut private_key_depth = 0usize;
    let mut out = Vec::new();
    for line in lines.iter().filter(|l| !l.words.is_empty()) {
        let raw = line.text();
        let (begins_key, next_private_key_depth) = if masking {
            mask::private_key_line_state(
                private_key_depth,
                std::iter::once(raw.as_str()).chain(line.also.iter().map(String::as_str)),
            )
        } else {
            (false, private_key_depth)
        };
        let key_line = masking && (private_key_depth > 0 || begins_key);
        let mut found = 0;
        let text = if key_line {
            found += 1;
            mask::private_key_line(&raw)
        } else {
            give(&raw, masking, &mut found)
        };
        if masking {
            private_key_depth = next_private_key_depth;
        }
        // Other readings of the same place, masked like any text.
        let also: Vec<String> = line
            .also
            .iter()
            .map(|reading| {
                if key_line {
                    found += 1;
                    mask::private_key_line(reading)
                } else {
                    give(reading, masking, &mut found)
                }
            })
            .collect();
        let primary_matches = wanted.as_deref().is_none_or(|w| {
            !key_line && contains_searchable(&searchable_segments(&raw, masking), w)
        });
        let alternate_matches = wanted.as_deref().is_some_and(|w| {
            !key_line
                && line
                    .also
                    .iter()
                    .any(|reading| contains_searchable(&searchable_segments(reading, masking), w))
        });
        if region.is_some_and(|r| !ocr::touches(line, r))
            || (!primary_matches && !alternate_matches)
        {
            continue;
        }
        if wanted.is_some() {
            if primary_matches {
                matched_primary_lines += 1;
            }
            if alternate_matches {
                matched_alternate_lines += 1;
            }
        }
        masked += found;
        let (x, y, w, h) = line.bounds();
        let mut entry = json!({
            "text": text,
            "bounds": {
                "x": x.round(),
                "y": y.round(),
                "width": w.round(),
                "height": h.round(),
            },
        });
        if !also.is_empty() {
            entry["also"] = json!(also);
        }
        out.push(entry);
    }
    let matched = out.len();
    let truncated = matched > MOST_LINES;
    out.truncate(MOST_LINES);
    let mut answer = json!({
        "masking": masking,
        "masked": masked,
        "matched": matched,
        "complete": !truncated,
        "truncated": truncated,
        "lines": out,
    });
    if wanted.is_some() {
        answer["matched_primary_lines"] = json!(matched_primary_lines);
        answer["matched_alternate_lines"] = json!(matched_alternate_lines);
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::{Line, Word};

    const KEY: &str = "sk-abcdefghijklmnopqrstuvwx";

    fn node(kind: &'static str, name: &str, bounds: (i32, i32, i32, i32)) -> Node {
        Node {
            kind,
            name: name.into(),
            id: String::new(),
            value: None,
            password: false,
            enabled: Some(true),
            offscreen: Some(false),
            selected: None,
            expanded: None,
            checked: None,
            depth: 1,
            parent_index: None,
            bounds: Some(bounds),
        }
    }

    fn query(body: Value) -> ElementQuery {
        ElementQuery::parse(&body).unwrap()
    }

    fn names(v: &Value) -> Vec<&str> {
        v["elements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_query_is_checked() {
        assert_eq!(query(Value::Null).limit, DEFAULT_ELEMENTS);
        let q = query(json!({"at": [3, 4.5], "name": "Save", "type": "button", "limit": 2}));
        assert_eq!((q.at, q.limit, q.offscreen), (Some((3.0, 4.5)), 2, false));
        assert_eq!(q.offset, 0);
        assert_eq!(
            query(json!({"offset": MOST_ELEMENT_OFFSET})).offset,
            MOST_ELEMENT_OFFSET
        );
        assert!(query(json!({"offscreen": true})).offscreen);
        for bad in [
            json!({"at": [1]}),
            json!({"at": [1, 2, 3]}),
            json!({"name": ""}),
            json!({"type": 3}),
            json!({"value": ""}),
            json!({"limit": 0}),
            json!({"limit": MOST_ELEMENTS + 1}),
            json!({"offset": -1}),
            json!({"offset": MOST_ELEMENT_OFFSET + 1}),
            json!({"offset": true}),
            json!({"offscreen": "true"}),
            json!({"offscreen": 1}),
        ] {
            assert!(ElementQuery::parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn element_offset_pages_are_bounded_and_keep_tree_local_parent_refs() {
        let mut root = node("window", "Window", (0, 0, 400, 300));
        root.depth = 0;
        let mut nodes = vec![root];
        for index in 1..=6 {
            let mut child = node("button", &format!("Button {index}"), (index * 10, 10, 8, 8));
            child.parent_index = Some(0);
            nodes.push(child);
        }

        let first = elements_json(&nodes, (0, 0), &query(json!({"limit": 3})), true, true);
        assert_eq!(first["matched"], 7);
        assert_eq!(first["truncated"], true);
        assert_eq!(first["next_offset"], 3);
        assert_eq!(first["elements"].as_array().unwrap().len(), 3);

        let second = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"offset": first["next_offset"], "limit": 3})),
            true,
            true,
        );
        assert_eq!(second["matched"], 7);
        assert_eq!(second["truncated"], true);
        assert_eq!(second["next_offset"], 6);
        assert_eq!(second["elements"][0]["tree_index"], 3);
        assert_eq!(second["elements"][0]["parent_tree_index"], 0);
        assert_eq!(second["elements"][0]["parent_status"], "known");

        let last = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"offset": second["next_offset"], "limit": 3})),
            true,
            true,
        );
        assert_eq!(last["elements"].as_array().unwrap().len(), 1);
        assert_eq!(last["elements"][0]["tree_index"], 6);
        assert_eq!(last["truncated"], false);
        assert!(last.get("next_offset").is_none());

        let past_end = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"offset": 8, "limit": 3})),
            true,
            true,
        );
        assert_eq!(past_end["elements"].as_array().unwrap().len(), 0);
        assert_eq!(past_end["matched"], 7);
        assert_eq!(past_end["truncated"], false);

        let partial_last = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"offset": 6, "limit": 3})),
            true,
            false,
        );
        assert_eq!(partial_last["truncated"], false);
        assert_eq!(partial_last["complete"], false);
        assert!(partial_last.get("next_offset").is_none());
    }

    #[test]
    fn elements_are_filtered_and_placed_in_window_pixels() {
        let mut hidden = node("button", "Hidden save", (110, 60, 10, 10));
        hidden.offscreen = Some(true);
        hidden.parent_index = Some(0);
        let mut window = node("pane", "Window", (100, 50, 400, 300));
        window.depth = 0;
        let mut save = node("button", "Save", (120, 80, 60, 24));
        save.parent_index = Some(0);
        let mut cancel = node("button", "Cancel", (200, 80, 60, 24));
        cancel.parent_index = Some(0);
        let mut status = node("text", "Saved at noon", (120, 120, 90, 18));
        status.parent_index = Some(0);
        let nodes = [window, save, cancel, status, hidden];
        let all = elements_json(&nodes, (100, 50), &query(Value::Null), true, true);
        assert_eq!(all["matched"], 4, "off screen is left out");
        // The usual is left unsaid.
        assert_eq!(
            all["elements"][1],
            json!({"type": "button", "name": "Save", "depth": 1, "tree_index": 1,
                   "parent_tree_index": 0, "parent_status": "known", "box": [20, 30, 60, 24]})
        );
        let by_name = elements_json(
            &nodes,
            (100, 50),
            &query(json!({"name": "save"})),
            true,
            true,
        );
        assert_eq!(names(&by_name), ["Save", "Saved at noon"]);
        let buttons = elements_json(
            &nodes,
            (100, 50),
            &query(json!({"type": "Button", "offscreen": true})),
            true,
            true,
        );
        assert_eq!(names(&buttons), ["Save", "Cancel", "Hidden save"]);
        assert_eq!(buttons["elements"][2]["offscreen"], true);
        // At a point: only what holds it, innermost first.
        let at = elements_json(
            &nodes,
            (100, 50),
            &query(json!({"at": [25, 35]})),
            true,
            true,
        );
        assert_eq!(names(&at), ["Save", "Window"]);
        let one = elements_json(&nodes, (100, 50), &query(json!({"limit": 1})), true, false);
        assert_eq!(
            (one["truncated"].as_bool(), one["complete"].as_bool()),
            (Some(true), Some(false))
        );
        assert_eq!(names(&one), ["Window"]);
    }

    #[test]
    fn extreme_screen_origins_do_not_overflow_relative_coordinates() {
        let nodes = [node("button", "Extreme", (i32::MAX, i32::MIN, 2, 3))];
        let out = elements_json(
            &nodes,
            (i32::MIN, i32::MAX),
            &query(Value::Null),
            true,
            true,
        );
        assert_eq!(
            out["elements"][0]["box"],
            json!([4294967295i64, -4294967295i64, 2, 3])
        );
        let at = elements_json(
            &nodes,
            (i32::MIN, i32::MAX),
            &query(json!({"at": [4294967295.0, -4294967295.0]})),
            true,
            true,
        );
        assert_eq!(at["matched"], 1);
    }

    #[test]
    fn point_query_with_unknown_bounds_is_incomplete() {
        let mut unknown = node("button", "Possible", (0, 0, 1, 1));
        unknown.bounds = None;
        let nodes = [unknown];
        let answer = elements_json(&nodes, (0, 0), &query(json!({"at": [5, 5]})), true, true);
        assert_eq!(answer["matched"], 0);
        assert_eq!(answer["complete"], false);
        let non_spatial = elements_json(&nodes, (0, 0), &query(Value::Null), true, true);
        assert_eq!(non_spatial["complete"], true);
        let unrelated = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"at": [5, 5], "name": "Other"})),
            true,
            true,
        );
        assert_eq!(unrelated["complete"], true);
        let relevant = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"at": [5, 5], "name": "Possible"})),
            true,
            true,
        );
        assert_eq!(relevant["complete"], false);
    }

    #[test]
    fn what_is_not_usual_is_said() {
        let mut off = node("edit", "Locked", (0, 0, 5, 5));
        off.enabled = Some(false);
        off.id = "locked".into();
        off.value = Some("as it was".into());
        let mut secret = node("edit", "Password", (0, 10, 5, 5));
        secret.password = true;
        let mut nowhere = node("group", "", (0, 0, 0, 0));
        nowhere.bounds = None;
        let out = elements_json(
            &[off, secret, nowhere],
            (0, 0),
            &query(Value::Null),
            true,
            true,
        );
        assert_eq!(
            out["elements"],
            json!([
                {"type": "edit", "name": "Locked", "depth": 1, "tree_index": 0,
                 "parent_tree_index": null, "parent_status": "unknown", "box": [0, 0, 5, 5],
                 "id": "locked", "value": "as it was", "enabled": false},
                {"type": "edit", "name": "Password", "depth": 1, "tree_index": 1,
                 "parent_tree_index": null, "parent_status": "unknown", "box": [0, 10, 5, 5],
                 "password": true},
                {"type": "group", "name": "", "depth": 1, "tree_index": 2,
                 "parent_tree_index": null, "parent_status": "unknown"},
            ])
        );
    }

    #[test]
    fn filtered_elements_keep_response_local_parent_refs_without_parent_metadata() {
        let mut root = node("window", "Hidden window metadata", (0, 0, 300, 200));
        root.depth = 0;
        let mut group = node("group", "Hidden group metadata", (10, 10, 250, 160));
        group.parent_index = Some(0);
        group.value = Some("must not be copied".into());
        let mut first = node("button", "Save", (20, 20, 50, 20));
        first.depth = 2;
        first.parent_index = Some(1);
        let mut second = node("button", "Cancel", (80, 20, 50, 20));
        second.depth = 2;
        second.parent_index = Some(1);
        let nodes = [root, group, first, second];

        let out = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"type": "button"})),
            true,
            true,
        );

        assert_eq!(out["matched"], 2);
        let elements = out["elements"].as_array().unwrap();
        assert_eq!(elements[0]["tree_index"], 2);
        assert_eq!(elements[1]["tree_index"], 3);
        assert_eq!(elements[0]["parent_tree_index"], 1);
        assert_eq!(elements[1]["parent_tree_index"], 1);
        assert_eq!(elements[0]["parent_status"], "known");
        assert_eq!(elements[1]["parent_status"], "known");
        assert!(elements.iter().all(|element| element["tree_index"] != 1));
        let encoded = out.to_string();
        assert!(!encoded.contains("Hidden window metadata"));
        assert!(!encoded.contains("Hidden group metadata"));
        assert!(!encoded.contains("must not be copied"));
    }

    #[test]
    fn refs_survive_point_sort_and_limit_and_mark_root_vs_unknown() {
        let mut root = node("window", "Window", (0, 0, 400, 300));
        root.depth = 0;
        let mut group = node("group", "Group", (0, 0, 300, 200));
        group.parent_index = Some(0);
        let mut small = node("button", "Small", (10, 10, 20, 20));
        small.depth = 2;
        small.parent_index = Some(1);
        let mut large = node("button", "Large", (40, 10, 80, 40));
        large.depth = 2;
        large.parent_index = Some(1);
        let mut orphan = node("text", "Unknown parent", (120, 10, 30, 20));
        orphan.depth = 2;
        // Even though a preceding depth-1 node exists, an incomplete traversal that
        // did not record this node's parent must not infer a link from depth alone.
        let mut inconsistent = node("text", "Inconsistent parent", (160, 10, 30, 20));
        inconsistent.depth = 2;
        inconsistent.parent_index = Some(0);
        let nodes = [root, group, small, large, orphan, inconsistent];

        let out = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"at": [15, 15], "limit": 1})),
            true,
            false,
        );

        assert_eq!(out["truncated"], true);
        let selected = &out["elements"][0];
        assert_eq!(selected["tree_index"], 2);
        assert_eq!(selected["parent_tree_index"], 1);
        assert_eq!(selected["parent_status"], "known");

        let complete = elements_json(&nodes, (0, 0), &query(Value::Null), true, false);
        let elements = complete["elements"].as_array().unwrap();
        assert_eq!(elements[0]["parent_status"], "root");
        assert_eq!(elements[0]["parent_tree_index"], Value::Null);
        assert_eq!(elements[4]["parent_status"], "unknown");
        assert_eq!(elements[4]["parent_tree_index"], Value::Null);
        assert_eq!(elements[5]["parent_status"], "unknown");
        assert_eq!(elements[5]["parent_tree_index"], Value::Null);
    }

    #[test]
    fn an_unavailable_enabled_state_is_explicitly_unknown() {
        let mut unreadable = node("button", "Save", (0, 0, 10, 10));
        unreadable.enabled = None;
        let out = elements_json(&[unreadable], (0, 0), &query(Value::Null), true, true);
        assert_eq!(out["complete"], true);
        assert_eq!(out["elements"][0]["enabled"], Value::Null);
    }

    #[test]
    fn an_unavailable_offscreen_state_is_not_claimed_to_be_visible() {
        let mut unreadable = node("button", "Save", (0, 0, 10, 10));
        unreadable.offscreen = None;
        let out = elements_json(&[unreadable], (0, 0), &query(Value::Null), true, false);
        assert_eq!(out["matched"], 1);
        assert_eq!(out["complete"], false);
        assert_eq!(out["elements"][0]["offscreen"], Value::Null);
    }

    #[test]
    fn states_are_given_only_where_an_element_has_them() {
        let mut tab = node("tabitem", "Board", (0, 0, 5, 5));
        tab.selected = Some(Some(false));
        let mut group = node("button", "Details", (0, 10, 5, 5));
        group.expanded = Some(Some(State::On));
        let mut tri = node("checkbox", "All", (0, 20, 5, 5));
        tri.checked = Some(Some(State::Mixed));
        let plain = node("text", "Note", (0, 30, 5, 5));
        let out = elements_json(
            &[tab, group, tri, plain],
            (0, 0),
            &query(Value::Null),
            true,
            true,
        );
        assert_eq!(out["elements"][0]["selected"], false);
        assert_eq!(out["elements"][1]["expanded"], true);
        assert_eq!(out["elements"][2]["checked"], "mixed");
        let keys: Vec<&String> = out["elements"][3].as_object().unwrap().keys().collect();
        for state in ["selected", "expanded", "checked"] {
            assert!(!keys.iter().any(|k| *k == state), "{keys:?}");
        }
    }

    #[test]
    fn unreadable_states_are_unknown_without_changing_tree_completeness() {
        let mut unreadable = node("checkbox", "Option", (0, 0, 5, 5));
        unreadable.selected = Some(None);
        unreadable.expanded = Some(None);
        unreadable.checked = Some(None);
        let out = elements_json(&[unreadable], (0, 0), &query(Value::Null), true, true);
        assert_eq!(out["complete"], true);
        assert_eq!(out["elements"][0]["selected"], Value::Null);
        assert_eq!(out["elements"][0]["expanded"], Value::Null);
        assert_eq!(out["elements"][0]["checked"], Value::Null);
    }

    #[test]
    fn secrets_are_masked_and_cannot_be_searched_for() {
        let mut edit = node("edit", "API key", (0, 0, 10, 10));
        edit.value = Some("abc123".into());
        let mut by_id = node("edit", "", (0, 0, 10, 10));
        by_id.id = "password-input".into();
        by_id.value = Some("hunter2".into());
        let mut shown = node("text", &format!("key {KEY}"), (0, 0, 10, 10));
        shown.value = Some(format!("{} {KEY}", "x ".repeat(140)));
        let mut password = node("edit", "Password", (0, 0, 10, 10));
        password.password = true;
        password.value = Some("never".into());
        let nodes = [edit, by_id, shown, password];

        let out = elements_json(&nodes, (0, 0), &query(Value::Null), true, true);
        let text = out.to_string();
        for secret in ["abc123", "hunter2", "sk-abc", "never"] {
            assert!(!text.contains(secret), "{secret}: {text}");
        }
        assert!(out["masked"].as_u64().unwrap() >= 4, "{text}");
        assert_eq!(out["elements"][3]["value"], Value::Null);
        // A search sees only what is given.
        for probe in [
            json!({"name": "sk-abc"}),
            json!({"value": "abc12"}),
            json!({"value": "hunter"}),
            json!({"value": "never"}),
        ] {
            let found = elements_json(&nodes, (0, 0), &query(probe.clone()), true, true);
            assert_eq!(found["matched"], 0, "{probe}");
        }
        let by_value = elements_json(
            &nodes,
            (0, 0),
            &query(json!({"value": "ABC1"})),
            false,
            true,
        );
        assert_eq!(names(&by_value), ["API key"]);

        // The person turned masking off: given as it is, but still no password.
        let off = elements_json(&nodes, (0, 0), &query(Value::Null), false, true).to_string();
        assert!(off.contains("abc123") && off.contains(KEY), "{off}");
        assert!(!off.contains("never"), "{off}");
    }

    #[test]
    fn text_is_masked_before_it_is_cut() {
        // The key starts just inside the length given and ends past it.
        let long = format!("{}{KEY}", "a ".repeat((MAX_TEXT - 8) / 2));
        let mut masked = 0;
        let out = give(&long, true, &mut masked);
        assert!(!out.contains("sk-abc") && masked == 1, "{out}");
        assert!(out.chars().count() <= MAX_TEXT + 1);
    }

    #[test]
    fn ocr_lines_are_masked_and_placed() {
        let line = |text: &str, y: f64| Line {
            words: text
                .split(' ')
                .map(|w| Word {
                    text: w.into(),
                    bounds: (10.0, y, 20.0, 8.0),
                })
                .collect(),
            ..Line::default()
        };
        let lines = [
            line("password: hunter2", 0.0),
            line("-----BEGIN RSA PRIVATE KEY-----", 10.0),
            line("MIIEowIBAAKC", 20.0),
            line("-----END RSA PRIVATE KEY-----", 30.0),
            line("after the key", 40.0),
        ];
        let out = lines_json(&lines, None, None, true);
        let text = out.to_string();
        assert!(
            !text.contains("hunter2") && !text.contains("MIIEow"),
            "{text}"
        );
        assert_eq!(out["lines"][4]["text"], "after the key");
        assert_eq!(
            out["lines"][0]["bounds"],
            json!({"x": 10.0, "y": 0.0, "width": 20.0, "height": 8.0})
        );
        // A region takes the whole lines that touch it, still masked, also when the
        // key block began above it.
        let region = Rect {
            x: 0,
            y: 19,
            width: 12,
            height: 4,
        };
        let part = lines_json(&lines, Some(region), None, true);
        assert_eq!(part["lines"].as_array().unwrap().len(), 1);
        assert_eq!(part["masked"], 1);
        assert!(!part.to_string().contains("MIIEow"), "{part}");
        let off = lines_json(&lines, None, None, false).to_string();
        assert!(off.contains("hunter2") && off.contains("MIIEow"), "{off}");

        // A search ignores spaces and case, and cannot match a masked secret.
        let found = lines_json(&lines, None, Some("AfterThe KEY"), true);
        assert_eq!(
            (found["matched"].as_u64(), found["masked"].as_u64()),
            (Some(1), Some(0))
        );
        assert_eq!(found["lines"][0]["text"], "after the key");
        for probe in ["hunter", "MIIEow"] {
            let out = lines_json(&lines, None, Some(probe), true);
            assert_eq!(out["matched"], 0, "{probe}");
        }
        let outside = lines_json(&lines, Some(region), Some("after"), true);
        assert_eq!(outside["matched"], 0);

        // Another reading of a place is given, searched and masked as the first is.
        let mut other = line("mmtime", 0.0);
        other.also = vec!["Runtime".into(), format!("key {KEY}")];
        let out = lines_json(&[other], None, Some("runtime"), true);
        assert_eq!(out["lines"][0]["text"], "mmtime");
        assert_eq!(out["lines"][0]["also"][0], "Runtime");
        assert!(!out.to_string().contains("sk-abc"), "{out}");
    }

    #[test]
    fn pem_block_masks_alternate_readings_and_cannot_be_searched_for() {
        let line = |text: &str, y: f64| Line {
            words: vec![Word {
                text: text.into(),
                bounds: (10.0, y, 20.0, 8.0),
            }],
            ..Line::default()
        };
        let mut begin = line("-----BEGIN RSA PRIVATE KEY-----", 0.0);
        begin.also = vec!["ALT_PRIVATE_HEADER".into()];
        let mut body = line("MIIEowIBAAKC", 10.0);
        body.also = vec!["MIIEowIBAAKC".into(), "ALT_PRIVATE_BODY".into()];
        let mut end = line("-----END RSA PRIVATE KEY-----", 20.0);
        end.also = vec!["ALT_PRIVATE_END".into()];
        let lines = [begin, body, end];

        let shown = lines_json(&lines, None, None, true);
        let serialized = shown.to_string();
        for secret in [
            "ALT_PRIVATE_HEADER",
            "MIIEow",
            "ALT_PRIVATE_BODY",
            "ALT_PRIVATE_END",
        ] {
            assert!(!serialized.contains(secret), "{secret}: {serialized}");
        }
        assert!(
            shown["lines"][0]["also"][0]
                .as_str()
                .unwrap()
                .starts_with("[masked: private key,")
        );
        assert!(
            shown["lines"][1]["also"][0]
                .as_str()
                .unwrap()
                .starts_with("[masked: private key,")
        );
        assert!(
            shown["lines"][2]["also"][0]
                .as_str()
                .unwrap()
                .starts_with("[masked: private key,")
        );

        for probe in [
            "ALT_PRIVATE_HEADER",
            "MIIEow",
            "ALT_PRIVATE_BODY",
            "ALT_PRIVATE_END",
        ] {
            let found = lines_json(&lines, None, Some(probe), true);
            assert_eq!(found["matched"], 0, "{probe}: {found}");
            assert_eq!(found["matched_primary_lines"], 0, "{probe}: {found}");
            assert_eq!(found["matched_alternate_lines"], 0, "{probe}: {found}");
        }

        let unmasked = lines_json(&lines, None, None, false).to_string();
        assert!(
            [
                "ALT_PRIVATE_HEADER",
                "MIIEow",
                "ALT_PRIVATE_BODY",
                "ALT_PRIVATE_END",
            ]
            .iter()
            .all(|secret| unmasked.contains(secret)),
            "{unmasked}"
        );
    }

    #[test]
    fn pem_block_depth_handles_interleaved_blocks_and_duplicate_readings() {
        let line = |text: &str, x: f64, y: f64| Line {
            words: vec![Word {
                text: text.into(),
                bounds: (x, y, 10.0 * text.len() as f64, 8.0),
            }],
            ..Line::default()
        };
        let mut a_begin = line("-----BEGIN RSA PRIVATE KEV-----", 100.0, 0.0);
        a_begin.also = vec!["-----BEGIN RSA PRIVATE KEY-----".into()];
        let duplicate_a_begin = a_begin.clone();
        let ready_before_a = line("Ready", 0.0, 0.0);
        let a_body_early = line("AAAAAAAAAAAAAAAAAAAAAAAA", 100.0, 10.0);
        let b_begin = line("-----BEGIN EC PRIVATE KEY-----", 400.0, 30.0);
        let b_body = line("CCCCCCCCCCCCCCCCCCCCCCCC", 400.0, 40.0);
        let mut b_end = line("-----END EC PRIVATE KEV-----", 400.0, 60.0);
        b_end.also = vec!["-----END EC PRIVATE KEY-----".into()];
        let duplicate_b_end = b_end.clone();
        let unrelated_end = line("-----END OF SECTION-----", 400.0, 70.0);
        let a_body_late = line("BBBBBBBBBBBBBBBBBBBBBBBB", 100.0, 80.0);
        let a_end = line("-----END RSA PRIVATE KEY-----", 100.0, 100.0);
        let after_all = line("Saved", 0.0, 110.0);
        let lines = crate::ocr::merge(vec![
            after_all,
            a_end,
            a_body_late,
            unrelated_end,
            duplicate_b_end,
            b_end,
            b_body,
            b_begin,
            a_body_early,
            duplicate_a_begin,
            a_begin,
            ready_before_a,
        ]);

        let shown = lines_json(&lines, None, None, true);
        let output: Vec<&str> = shown["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["text"].as_str().unwrap())
            .collect();
        assert!(
            output[1..9]
                .iter()
                .all(|text| text.starts_with("[masked: private key,"))
        );
        assert_eq!(output[0], "Ready");
        assert!(output[9].starts_with("[masked: private key,"));
        assert!(shown.to_string().contains("Ready"));
        assert!(!shown.to_string().contains("Saved"));
    }

    #[test]
    fn multiple_private_key_markers_on_one_line_keep_later_body_masked() {
        let line = |text: &str, y: f64| Line {
            words: vec![Word {
                text: text.into(),
                bounds: (10.0, y, 10.0 * text.len() as f64, 8.0),
            }],
            ..Line::default()
        };
        let mut end_once = line("-----END EC PRIVATE KEY-----", 10.0);
        end_once.also = vec!["end marker unreadable".into()];
        let lines = [
            line(
                "-----BEGIN RSA PRIVATE KEY----- -----BEGIN EC PRIVATE KEY-----",
                0.0,
            ),
            end_once,
            line("MIIEowIBAAKC", 20.0),
            line("-----END RSA PRIVATE KEY-----", 30.0),
            line("Saved", 40.0),
        ];

        let shown = lines_json(&lines, None, None, true);
        let output: Vec<&str> = shown["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["text"].as_str().unwrap())
            .collect();
        assert!(
            output[..4]
                .iter()
                .all(|text| text.starts_with("[masked: private key,"))
        );
        assert!(output[4].starts_with("[masked: private key,"));
    }

    #[test]
    fn contains_search_reports_primary_and_alternate_match_counts_before_truncation() {
        let line = |text: &str, y: f64| Line {
            words: vec![Word {
                text: text.into(),
                bounds: (10.0, y, 20.0, 8.0),
            }],
            ..Line::default()
        };
        let mut primary_only = line("Save", 0.0);
        primary_only.also = vec!["Cancel".into()];
        let mut alternate_only = line("Cancel", 10.0);
        alternate_only.also = vec!["Save".into()];
        let mut both = line("Save", 20.0);
        both.also = vec!["Save changes".into()];

        let result = lines_json(
            &[primary_only, alternate_only, both],
            None,
            Some("save"),
            true,
        );
        assert_eq!(result["matched"], 3);
        assert_eq!(result["matched_primary_lines"], 2);
        assert_eq!(result["matched_alternate_lines"], 2);
        assert_eq!(result["truncated"], false);

        let no_search = lines_json(&[line("Save", 0.0)], None, None, true);
        assert!(no_search.get("matched_primary_lines").is_none());
        assert!(no_search.get("matched_alternate_lines").is_none());

        let many: Vec<_> = (0..301)
            .map(|index| {
                let mut candidate = line("Cancel", index as f64 * 10.0);
                candidate.also = vec!["Save".into()];
                candidate
            })
            .collect();
        let truncated = lines_json(&many, None, Some("Save"), true);
        assert_eq!(truncated["matched"], 301);
        assert_eq!(truncated["matched_primary_lines"], 0);
        assert_eq!(truncated["matched_alternate_lines"], 301);
        assert_eq!(truncated["lines"].as_array().unwrap().len(), 300);
        assert_eq!(truncated["truncated"], true);
    }

    #[test]
    fn contains_search_ignores_generated_mask_markers_but_matches_visible_source() {
        let token = "sk-abcdefghijklmnopqrstuvwx";
        let mut line = Line {
            words: vec![Word {
                text: format!("Save {token}"),
                bounds: (10.0, 0.0, 100.0, 8.0),
            }],
            ..Line::default()
        };
        line.also = vec![format!("Cancel {token}")];

        let displayed = lines_json(&[line.clone()], None, None, true);
        assert!(
            displayed["lines"][0]["text"]
                .as_str()
                .unwrap()
                .contains("masked: api key")
        );
        assert!(!displayed.to_string().contains(token));

        let marker_probe = lines_json(&[line.clone()], None, Some("api key"), true);
        assert_eq!(marker_probe["matched"], 0);
        assert_eq!(marker_probe["matched_primary_lines"], 0);
        assert_eq!(marker_probe["matched_alternate_lines"], 0);

        let primary_probe = lines_json(&[line.clone()], None, Some("save"), true);
        assert_eq!(primary_probe["matched"], 1);
        assert_eq!(primary_probe["matched_primary_lines"], 1);
        assert_eq!(primary_probe["matched_alternate_lines"], 0);

        let alternate_probe = lines_json(&[line], None, Some("cancel"), true);
        assert_eq!(alternate_probe["matched"], 1);
        assert_eq!(alternate_probe["matched_primary_lines"], 0);
        assert_eq!(alternate_probe["matched_alternate_lines"], 1);

        let boundary_line = Line {
            words: vec![Word {
                text: format!("{}{token}", "x".repeat(MAX_TEXT - 1)),
                bounds: (10.0, 0.0, 100.0, 8.0),
            }],
            ..Line::default()
        };
        let partial_marker_probe = lines_json(&[boundary_line], None, Some("["), true);
        assert_eq!(partial_marker_probe["matched"], 0);
    }
}
