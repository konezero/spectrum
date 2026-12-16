//! Saving a conversation and its drawings as a document: a folder holding a Markdown
//! file, the picture it shows and the scene to edit again. The person sees the picture
//! and the words first, and nothing is written until they press save. See
//! docs/contracts.md, "Handoff files".

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use tauri::Manager;

use crate::api::Shared;

fn only_chat(window: &tauri::WebviewWindow) -> Result<(), String> {
    if window.label() == "canvas" {
        Ok(())
    } else {
        Err("only the chat window saves a document".into())
    }
}

/// What the save screen shows: the window under the drawing layer as it is now, masked
/// as any image Canvas gives, or why there is none.
#[tauri::command]
pub fn export_background(
    window: tauri::WebviewWindow,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<Value, String> {
    only_chat(&window)?;
    let Some((width, height)) = shared.over_size() else {
        return Ok(json!({"layer": null}));
    };
    Ok(match shared.base_image() {
        Ok(image) => json!({"layer": {"width": width, "height": height}, "image": image}),
        Err(why) => json!({"layer": {"width": width, "height": height}, "why": why}),
    })
}

/// A name a folder can have on every system, from the person's title.
fn folder_name(title: &str) -> String {
    let kept: String = title
        .chars()
        .map(|c| {
            if c.is_control() || "<>:\"/\\|?*".contains(c) {
                ' '
            } else {
                c
            }
        })
        .take(80)
        .collect();
    let kept = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    let kept = kept.trim_matches(['.', ' ']);
    if kept.is_empty() {
        "Canvas".into()
    } else {
        kept.to_owned()
    }
}

/// A new folder for the document: never one that is already there.
fn new_folder(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let say = |e: std::io::Error| format!("could not make the folder: {e}");
    std::fs::create_dir_all(parent).map_err(say)?;
    for n in 1..1000 {
        let path = if n == 1 {
            parent.join(name)
        } else {
            parent.join(format!("{name} ({n})"))
        };
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(say(e)),
        }
    }
    Err("there are too many documents with this name".into())
}

fn markdown(
    title: &str,
    artifact: &str,
    revision: u64,
    picture: bool,
    messages: &[(bool, String)],
    korean: bool,
) -> String {
    let word = |en: &'static str, ko: &'static str| if korean { ko } else { en };
    let mut out = format!("# {}\n\n", title.trim());
    if picture {
        out += "![](picture.png)\n\n";
    }
    if !messages.is_empty() {
        out += &format!("## {}\n\n", word("Conversation", "대화"));
        for (person, text) in messages {
            let who = if *person {
                word("Me", "나")
            } else {
                word("Model", "모델")
            };
            out += &format!("**{who}**\n\n{}\n\n", text.trim());
        }
    }
    out += "---\n\n";
    out += &format!(
        "{} `scene.json` ({} `{artifact}`, {} {revision})\n",
        word("Drawings to edit again:", "다시 편집할 그림:"),
        word("artifact", "아티팩트"),
        word("revision", "리비전"),
    );
    out
}

fn png_of(data_url: &str) -> Result<Vec<u8>, String> {
    let bad = || "the picture could not be read".to_owned();
    let text = data_url
        .strip_prefix("data:image/png;base64,")
        .ok_or_else(bad)?;
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for b in text.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return Err(bad()),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if out.starts_with(b"\x89PNG") {
        Ok(out)
    } else {
        Err(bad())
    }
}

fn documents(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    // A development build can be pointed elsewhere, for trying the save screen out.
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("SPECTRUM_CANVAS_DEV_DOCUMENTS") {
        return Ok(PathBuf::from(dir));
    }
    let dir = app
        .path()
        .document_dir()
        .map_err(|e| format!("no documents folder: {e}"))?;
    Ok(dir.join("Spectrum Canvas"))
}

/// Writes the document the person saw and returns its folder.
#[tauri::command]
pub fn export_document(
    title: String,
    picture: Option<String>,
    messages: Vec<(bool, String)>,
    korean: bool,
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<String, String> {
    only_chat(&window)?;
    let picture = picture.as_deref().map(png_of).transpose()?;
    let messages: Vec<(bool, String)> = messages
        .into_iter()
        .map(|(person, text)| (person, shared.prepare_text(&text).0))
        .collect();
    let (scene, artifact, revision) = {
        let ws = shared.workspace();
        let scene = ws.scene();
        (
            crate::draw::saved_json(scene),
            scene.id().to_owned(),
            scene.revision(),
        )
    };
    let folder = new_folder(&documents(&app)?, &folder_name(&title))?;
    let write = |name: &str, bytes: &[u8]| {
        std::fs::write(folder.join(name), bytes).map_err(|e| format!("could not write {name}: {e}"))
    };
    if let Some(png) = &picture {
        write("picture.png", png)?;
    }
    write(
        "scene.json",
        serde_json::to_string_pretty(&scene)
            .map_err(|e| e.to_string())?
            .as_bytes(),
    )?;
    let title = if title.trim().is_empty() {
        "Canvas"
    } else {
        title.trim()
    };
    write(
        "document.md",
        markdown(
            title,
            &artifact,
            revision,
            picture.is_some(),
            &messages,
            korean,
        )
        .as_bytes(),
    )?;
    Ok(folder.display().to_string())
}

/// Shows a folder of the person's documents in the file manager.
#[tauri::command]
pub fn open_document_folder(
    path: String,
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
) -> Result<(), String> {
    only_chat(&window)?;
    let path = PathBuf::from(path);
    let inside = documents(&app)?;
    if path.parent() != Some(inside.as_path()) || !path.is_dir() {
        return Err("that is not a folder Canvas saved".into());
    }
    let program = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program)
        .arg(&path)
        .spawn()
        .map(drop)
        .map_err(|e| format!("could not open the folder: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_becomes_a_folder_name_that_cannot_leave_its_parent() {
        assert_eq!(folder_name("로그인 화면: 수정안"), "로그인 화면 수정안");
        assert_eq!(folder_name("..\\..\\x"), "x");
        assert_eq!(folder_name("  "), "Canvas");
        assert_eq!(folder_name("../.."), "Canvas");
    }

    #[test]
    fn an_existing_folder_is_never_written_into() {
        let parent = std::env::temp_dir().join(format!("canvas-export-{}", std::process::id()));
        let first = new_folder(&parent, "a").unwrap();
        let second = new_folder(&parent, "a").unwrap();
        assert_ne!(first, second);
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn the_document_names_its_revision_and_holds_only_what_was_chosen() {
        let text = markdown(
            "수정안",
            "abc",
            7,
            true,
            &[(true, "여기 키워줘".into())],
            true,
        );
        assert!(text.contains("![](picture.png)"));
        assert!(text.contains("**나**\n\n여기 키워줘"));
        assert!(text.contains("`abc`") && text.contains("리비전 7"));
        let bare = markdown("x", "abc", 1, false, &[], false);
        assert!(!bare.contains("picture.png") && !bare.contains("Conversation"));
    }

    #[test]
    fn only_a_png_is_taken_as_the_picture() {
        assert!(png_of("data:image/png;base64,iVBORw0KGgo=").is_ok());
        assert!(png_of("data:image/png;base64,aGVsbG8=").is_err());
        assert!(png_of("file:///etc/passwd").is_err());
    }
}
