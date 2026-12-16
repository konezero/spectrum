//! The authored scene over the local API: its JSON form and the operations a harness
//! sends. The model is `canvas_core::scene`; see docs/phase2-canvas-design.md,
//! "Drawing and authored objects".
//!
//! The JSON form is this app's, not a finalized serialization of the Canvas artifact
//! contract: it carries the contract's fields (id, schema version, revision, kind,
//! title, objects, assets) so that handoff can be designed against it.

use canvas_core::Author;
use std::path::{Path, PathBuf};

use canvas_core::scene::{
    NewObject, ObjectId, Op, Saved, Scene, SceneError, Shape, Style, VisualObject,
};
use serde_json::{Value, json};

pub fn scene_json(scene: &Scene) -> Value {
    json!({
        "id": scene.id(),
        "schema_version": canvas_core::scene::SCHEMA_VERSION,
        "revision": scene.revision(),
        "kind": "canvas",
        "title": scene.title(),
        "units": "canvas",
        "objects": scene.objects().iter().map(object_json).collect::<Vec<_>>(),
        // Authored images are not supported yet.
        "assets": [],
    })
}

fn object_json(o: &VisualObject) -> Value {
    let (geometry, relations) = match &o.shape {
        Shape::Rect {
            x,
            y,
            width,
            height,
        }
        | Shape::Ellipse {
            x,
            y,
            width,
            height,
        } => (
            json!({"x": x, "y": y, "width": width, "height": height}),
            Value::Null,
        ),
        Shape::Stroke { points } => (
            json!({"points": points.iter().map(|(x, y)| json!([x, y])).collect::<Vec<_>>()}),
            Value::Null,
        ),
        Shape::Text { x, y } => (json!({"x": x, "y": y}), Value::Null),
        Shape::Connector { from, to } => (Value::Null, json!({"from": from.0, "to": to.0})),
    };
    json!({
        "id": o.id.0,
        "kind": o.shape.kind(),
        "geometry": geometry,
        "relations": relations,
        "style": {"stroke": o.style.stroke, "fill": o.style.fill, "width": o.style.width},
        "text": o.text,
        "author": match o.author {
            Author::Human => "human",
            Author::Assistant => "assistant",
        },
        "revision": o.revision,
    })
}

fn number(v: &Value, key: &str) -> Result<f64, String> {
    v[key]
        .as_f64()
        .ok_or_else(|| format!("{key} must be a number"))
}

fn id(v: &Value, key: &str) -> Result<ObjectId, String> {
    v[key]
        .as_u64()
        .map(ObjectId)
        .ok_or_else(|| format!("{key} must be an object id"))
}

/// A shape from `kind` and `geometry` (or `relations`, for a connector).
fn shape(op: &Value) -> Result<Shape, String> {
    let g = &op["geometry"];
    let kind = op["kind"].as_str().ok_or("kind must be a string")?;
    let boxed = || -> Result<(f64, f64, f64, f64), String> {
        Ok((
            number(g, "x")?,
            number(g, "y")?,
            number(g, "width")?,
            number(g, "height")?,
        ))
    };
    Ok(match kind {
        "rect" => {
            let (x, y, width, height) = boxed()?;
            Shape::Rect {
                x,
                y,
                width,
                height,
            }
        }
        "ellipse" => {
            let (x, y, width, height) = boxed()?;
            Shape::Ellipse {
                x,
                y,
                width,
                height,
            }
        }
        "stroke" => {
            let points = g["points"]
                .as_array()
                .ok_or("geometry.points must be a list of [x, y]")?
                .iter()
                .map(
                    |p| match (p[0].as_f64(), p[1].as_f64(), p.as_array().map(Vec::len)) {
                        (Some(x), Some(y), Some(2)) => Ok((x, y)),
                        _ => Err("geometry.points must be a list of [x, y]".to_owned()),
                    },
                )
                .collect::<Result<_, _>>()?;
            Shape::Stroke { points }
        }
        "text" => Shape::Text {
            x: number(g, "x")?,
            y: number(g, "y")?,
        },
        "connector" => Shape::Connector {
            from: id(&op["relations"], "from")?,
            to: id(&op["relations"], "to")?,
        },
        other => return Err(format!("unknown kind: {other}")),
    })
}

/// A whole style; missing fields take the default.
fn style(v: &Value) -> Result<Style, String> {
    let d = Style::default();
    let colour = |key: &str| -> Result<Option<String>, String> {
        match &v[key] {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.clone())),
            _ => Err(format!("style.{key} must be a #rrggbb string")),
        }
    };
    Ok(Style {
        stroke: colour("stroke")?.unwrap_or(d.stroke),
        fill: colour("fill")?,
        width: match &v["width"] {
            Value::Null => d.width,
            w => w.as_f64().ok_or("style.width must be a number")?,
        },
    })
}

fn text(v: &Value) -> Result<Option<String>, String> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err("text must be a string".into()),
    }
}

/// The operations of a request body (`ops`).
pub fn ops(body: &Value) -> Result<Vec<Op>, String> {
    body["ops"]
        .as_array()
        .ok_or("ops must be a list")?
        .iter()
        .enumerate()
        .map(|(i, op)| {
            let one = || -> Result<Op, String> {
                Ok(match op["op"].as_str() {
                    Some("create") => Op::Create(NewObject {
                        shape: shape(op)?,
                        style: style(&op["style"])?,
                        text: text(&op["text"])?.unwrap_or_default(),
                    }),
                    Some("update") => Op::Update {
                        id: id(op, "id")?,
                        shape: if op["kind"].is_null() {
                            None
                        } else {
                            Some(shape(op)?)
                        },
                        style: if op["style"].is_null() {
                            None
                        } else {
                            Some(style(&op["style"])?)
                        },
                        text: text(&op["text"])?,
                    },
                    Some("delete") => Op::Delete { id: id(op, "id")? },
                    _ => return Err("op must be create, update or delete".into()),
                })
            };
            one().map_err(|e| format!("ops[{i}]: {e}"))
        })
        .collect()
}

/// The largest scene file read back.
const MAX_FILE: u64 = 64 * 1024 * 1024;

/// The scene as saved to a file: its JSON with the id it would give next, so that
/// reopening it never reuses a deleted object's id.
pub fn saved_json(scene: &Scene) -> Value {
    let mut v = scene_json(scene);
    v["next_object_id"] = json!(scene.next_id());
    v
}

/// Reads `major.minor`.
fn version(v: &str) -> Option<(u64, u64)> {
    let (major, minor) = v.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

const SCENE_FIELDS: [&str; 9] = [
    "id",
    "schema_version",
    "revision",
    "kind",
    "title",
    "units",
    "objects",
    "assets",
    "next_object_id",
];
const OBJECT_FIELDS: [&str; 8] = [
    "id",
    "kind",
    "geometry",
    "relations",
    "style",
    "text",
    "author",
    "revision",
];

/// Fields this app does not know. It cannot keep them on save yet, so a file with any
/// is refused rather than opened with them dropped.
fn unknown_fields(v: &Value, known: &[&str], place: &str) -> Result<(), String> {
    let map = v.as_object().ok_or(format!("{place} must be an object"))?;
    match map.keys().find(|k| !known.contains(&k.as_str())) {
        Some(k) => Err(format!(
            "{place} has a field this app does not know ({k}); not opened, so it is not dropped"
        )),
        None => Ok(()),
    }
}

/// A saved scene from its JSON. A schema version this app does not read (a major other
/// than 0, or a minor above 1) is refused; nothing in the file is dropped silently.
pub fn parse_saved(v: &Value) -> Result<Saved, String> {
    if v["kind"] != "canvas" {
        return Err("not a Canvas scene (kind is not canvas)".into());
    }
    let schema = v["schema_version"]
        .as_str()
        .ok_or("schema_version must be a major.minor string")?;
    let (major, minor) = version(schema).ok_or("schema_version must be major.minor")?;
    let (own_major, own_minor) =
        version(canvas_core::scene::SCHEMA_VERSION).expect("a valid schema version");
    if major != own_major || minor > own_minor {
        return Err(format!(
            "schema_version {schema} is newer than or unlike this app's {}; not opened",
            canvas_core::scene::SCHEMA_VERSION
        ));
    }
    unknown_fields(v, &SCENE_FIELDS, "the scene")?;
    if !v["units"].is_null() && v["units"] != "canvas" {
        return Err("units must be canvas".into());
    }
    match &v["assets"] {
        Value::Null => {}
        Value::Array(a) if a.is_empty() => {}
        _ => return Err("authored assets are not supported yet; not opened".into()),
    }
    let objects = v["objects"]
        .as_array()
        .ok_or("objects must be a list")?
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let one = || -> Result<VisualObject, String> {
                unknown_fields(o, &OBJECT_FIELDS, "the object")?;
                Ok(VisualObject {
                    id: id(o, "id")?,
                    shape: shape(o)?,
                    style: style(&o["style"])?,
                    text: text(&o["text"])?.unwrap_or_default(),
                    author: match o["author"].as_str() {
                        Some("human") => Author::Human,
                        Some("assistant") => Author::Assistant,
                        _ => return Err("author must be human or assistant".into()),
                    },
                    revision: o["revision"]
                        .as_u64()
                        .ok_or("revision must be a whole number")?,
                })
            };
            one().map_err(|e| format!("objects[{i}]: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Saved {
        id: v["id"].as_str().ok_or("id must be a string")?.to_owned(),
        title: match &v["title"] {
            Value::Null => String::new(),
            t => t.as_str().ok_or("title must be a string")?.to_owned(),
        },
        revision: v["revision"]
            .as_u64()
            .ok_or("revision must be a whole number")?,
        next_id: match &v["next_object_id"] {
            Value::Null => 1,
            n => n.as_u64().ok_or("next_object_id must be a whole number")?,
        },
        objects,
    })
}

/// A path the person typed: it must be absolute, so it never depends on where the app
/// was started.
fn absolute(path: &str) -> Result<&Path, String> {
    let p = Path::new(path.trim());
    if !p.is_absolute() {
        return Err("give the full path of the file".into());
    }
    Ok(p)
}

/// Reads a scene file the person chose.
pub fn read_file(path: &str) -> Result<Saved, String> {
    let p = absolute(path)?;
    let size = std::fs::metadata(p).map_err(|e| e.to_string())?.len();
    if size > MAX_FILE {
        return Err(format!("the file is larger than {MAX_FILE} bytes"));
    }
    let bytes = std::fs::read(p).map_err(|e| e.to_string())?;
    let v: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("not a Canvas scene: {e}"))?;
    parse_saved(&v)
}

/// Writes a scene to the file the person chose. Only there: the app writes no scene
/// file by default. An existing file is replaced only when it is itself a Canvas scene,
/// so a mistyped path cannot overwrite something else. Written beside it first, then
/// moved into place, so a failed write leaves the old file whole.
pub fn write_file(path: &str, scene: &Value) -> Result<PathBuf, String> {
    let p = absolute(path)?;
    if p.exists() {
        let old = std::fs::read(p).map_err(|e| e.to_string())?;
        let is_scene = serde_json::from_slice::<Value>(&old)
            .is_ok_and(|v| v["kind"] == "canvas" && v["schema_version"].is_string());
        if !is_scene {
            return Err("that file exists and is not a Canvas scene; not overwritten".into());
        }
    }
    let name = p
        .file_name()
        .ok_or("the path names no file")?
        .to_string_lossy();
    let temp = p.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let text = serde_json::to_vec_pretty(scene).map_err(|e| e.to_string())?;
    std::fs::write(&temp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, p).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        e.to_string()
    })?;
    Ok(p.to_path_buf())
}

/// The status and error kind of a refused scene change.
pub fn error_kind(e: &SceneError) -> (u16, &'static str) {
    match e {
        SceneError::Conflict { .. } => (409, "stale_reference"),
        SceneError::NotFound(_) => (404, "not_found"),
        SceneError::InUse { .. } => (409, "in_use"),
        SceneError::Invalid(_) => (400, "invalid_argument"),
        SceneError::TooLarge(_) => (413, "quota_exceeded"),
        SceneError::NothingToUndo => (409, "nothing_to_undo"),
        SceneError::UndoConflict(_) => (409, "undo_conflict"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canvas_core::scene::SceneConfig;

    #[test]
    fn every_kind_round_trips_through_json() {
        let body = json!({"ops": [
            {"op": "create", "kind": "rect", "geometry": {"x": 1, "y": 2, "width": 3, "height": 4},
             "style": {"stroke": "#ff0000", "fill": "#00ff00", "width": 1.5}, "text": "box"},
            {"op": "create", "kind": "ellipse", "geometry": {"x": 0, "y": 0, "width": 5, "height": 5}},
            {"op": "create", "kind": "stroke", "geometry": {"points": [[0, 0], [1, 1], [2, 0]]}},
            {"op": "create", "kind": "text", "geometry": {"x": 9, "y": 9}, "text": "dispatcher"},
        ]});
        let mut scene = Scene::new("art".into(), SceneConfig::default());
        scene
            .apply(Author::Assistant, 0, &ops(&body).unwrap())
            .unwrap();
        let connect = json!({"ops": [
            {"op": "create", "kind": "connector", "relations": {"from": 1, "to": 4}},
        ]});
        scene
            .apply(Author::Assistant, 1, &ops(&connect).unwrap())
            .unwrap();
        let j = scene_json(&scene);
        assert_eq!(j["schema_version"], "0.1");
        assert_eq!(j["revision"], 2);
        assert_eq!(j["assets"], json!([]));
        let o = &j["objects"];
        assert_eq!(o[0]["geometry"]["width"], 3.0);
        assert_eq!(o[0]["style"]["fill"], "#00ff00");
        assert_eq!(o[1]["style"]["stroke"], "#202020", "default style");
        assert_eq!(o[2]["geometry"]["points"][2], json!([2.0, 0.0]));
        assert_eq!(o[3]["text"], "dispatcher");
        assert_eq!(o[4]["kind"], "connector");
        assert_eq!(o[4]["relations"], json!({"from": 1, "to": 4}));
        assert_eq!(o[4]["geometry"], Value::Null);
        assert_eq!(o[4]["author"], "assistant");

        // The JSON of an object is accepted back as a create.
        let mut copy = o[0].clone();
        copy["op"] = json!("create");
        assert!(ops(&json!({"ops": [copy]})).is_ok());
    }

    fn drawn() -> Scene {
        let mut scene = Scene::new("art".into(), SceneConfig::default());
        let body = json!({"ops": [
            {"op": "create", "kind": "rect", "geometry": {"x": 1, "y": 2, "width": 3, "height": 4}, "text": "a"},
            {"op": "create", "kind": "stroke", "geometry": {"points": [[0, 0], [1, 1]]}},
            {"op": "create", "kind": "text", "geometry": {"x": 9, "y": 9}, "text": "b"},
        ]});
        scene.apply(Author::Human, 0, &ops(&body).unwrap()).unwrap();
        let more = json!({"ops": [
            {"op": "create", "kind": "connector", "relations": {"from": 1, "to": 3}},
            {"op": "delete", "id": 2},
        ]});
        scene
            .apply(Author::Assistant, 1, &ops(&more).unwrap())
            .unwrap();
        scene
    }

    /// A fresh directory for one test's files.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spectrum-canvas-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_saved_scene_reads_back_as_it_was() {
        let scene = drawn();
        let saved = parse_saved(&saved_json(&scene)).unwrap();
        assert_eq!(saved.id, "art");
        assert_eq!(saved.revision, 2);
        assert_eq!(
            saved.next_id, 5,
            "the deleted stroke's id is not given again"
        );
        assert_eq!(saved.objects, scene.objects());

        let dir = temp_dir("save");
        let path = dir.join("scene.json");
        let path_text = path.to_str().unwrap();
        write_file(path_text, &saved_json(&scene)).unwrap();
        assert_eq!(read_file(path_text).unwrap(), saved);
        // Saving again over its own scene file is allowed; no temporary file is left.
        write_file(path_text, &saved_json(&scene)).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // Another file is not overwritten, and a relative path is refused.
        let other = dir.join("notes.txt");
        std::fs::write(&other, "mine").unwrap();
        let e = write_file(other.to_str().unwrap(), &saved_json(&scene)).unwrap_err();
        assert!(e.contains("not overwritten"), "{e}");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "mine");
        assert!(write_file("scene.json", &saved_json(&scene)).is_err());
        assert!(read_file("scene.json").is_err());
        assert!(read_file(other.to_str().unwrap()).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_scene_this_app_cannot_keep_whole_is_refused() {
        let good = saved_json(&drawn());
        let refused = |change: &dyn Fn(&mut Value), says: &str| {
            let mut v = good.clone();
            change(&mut v);
            let e = parse_saved(&v).unwrap_err();
            assert!(e.contains(says), "{e}");
        };
        refused(&|v| v["schema_version"] = json!("1.0"), "newer");
        refused(&|v| v["schema_version"] = json!("0.2"), "newer");
        refused(&|v| v["schema_version"] = json!("zero"), "major.minor");
        refused(&|v| v["kind"] = json!("note"), "not a Canvas scene");
        refused(&|v| v["layers"] = json!([]), "layers");
        refused(&|v| v["objects"][0]["link"] = json!("x"), "link");
        refused(&|v| v["assets"] = json!([{"id": 1}]), "assets");
        refused(
            &|v| v["objects"][1]["author"] = json!("robot"),
            "objects[1]",
        );
        // An older minor of the same major is read.
        let mut older = good.clone();
        older["schema_version"] = json!("0.0");
        assert!(parse_saved(&older).is_ok());
    }

    #[test]
    fn malformed_operations_name_their_place() {
        for (body, says) in [
            (json!({}), "ops must be a list"),
            (json!({"ops": [{"op": "paint"}]}), "ops[0]"),
            (
                json!({"ops": [{"op": "delete", "id": 1}, {"op": "create", "kind": "blob"}]}),
                "ops[1]: unknown kind",
            ),
            (
                json!({"ops": [{"op": "create", "kind": "stroke", "geometry": {"points": [[1]]}}]}),
                "points",
            ),
            (
                json!({"ops": [{"op": "update", "id": 1, "style": {"width": "wide"}}]}),
                "style.width",
            ),
        ] {
            let e = ops(&body).unwrap_err();
            assert!(e.contains(says), "{e}");
        }
        // An update names only what changes.
        let u = ops(&json!({"ops": [{"op": "update", "id": 3, "text": "new"}]})).unwrap();
        assert_eq!(
            u,
            [Op::Update {
                id: ObjectId(3),
                shape: None,
                style: None,
                text: Some("new".into())
            }]
        );
    }
}
