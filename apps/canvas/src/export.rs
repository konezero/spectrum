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
    Ok(match shared.window_image() {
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

/// A development build can be pointed elsewhere, for trying the save screen out.
fn dev_documents() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var_os("SPECTRUM_CANVAS_DEV_DOCUMENTS").map(PathBuf::from)
    } else {
        None
    }
}

/// Where the folder the person chose is remembered.
fn choice_file() -> Option<PathBuf> {
    match dev_documents() {
        Some(dir) => Some(dir.join("save-location.json")),
        None => Some(canvas_client::discovery_path()?.with_file_name("save-location.json")),
    }
}

/// The folder remembered in `file`, while it is there.
fn chosen_in(file: &Path) -> Option<PathBuf> {
    let value: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    let path = PathBuf::from(value["folder"].as_str()?);
    (path.is_absolute() && path.is_dir()).then_some(path)
}

fn remember_in(file: &Path, folder: &Path) -> Result<(), String> {
    let say = |e: std::io::Error| format!("could not remember the folder: {e}");
    let text = folder.to_str().ok_or("that folder's name cannot be kept")?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(say)?;
    }
    std::fs::write(file, json!({"folder": text}).to_string()).map_err(say)
}

/// Where documents are saved: the folder the person chose, else one of their documents.
fn documents(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    if let Some(dir) = choice_file().and_then(|f| chosen_in(&f)) {
        return Ok(dir);
    }
    if let Some(dir) = dev_documents() {
        return Ok(dir);
    }
    let dir = app
        .path()
        .document_dir()
        .map_err(|e| format!("no documents folder: {e}"))?;
    Ok(dir.join("Spectrum Canvas"))
}

fn folder_json(app: &tauri::AppHandle) -> Result<Value, String> {
    Ok(json!({
        "path": documents(app)?.display().to_string(),
        "can_choose": cfg!(windows),
    }))
}

/// Where the next document goes, for the save screen.
#[tauri::command]
pub fn export_folder(window: tauri::WebviewWindow, app: tauri::AppHandle) -> Result<Value, String> {
    only_chat(&window)?;
    folder_json(&app)
}

/// Asks the person for a folder with the system's own dialog and remembers it. Only the
/// dialog names the folder; the page cannot. Closing the dialog changes nothing.
#[tauri::command]
pub async fn choose_export_folder(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
) -> Result<Value, String> {
    only_chat(&window)?;
    #[cfg(windows)]
    {
        let owner = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
        let start = documents(&app).ok();
        // On a thread of its own: the dialog runs its own message loop until answered.
        let (answer, picked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = answer.send(pick_folder(owner, start.as_deref()));
        });
        let picked = tauri::async_runtime::spawn_blocking(move || picked.recv())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())??;
        if let Some(folder) = picked {
            let file = choice_file().ok_or("no place for the settings file")?;
            remember_in(&file, &folder)?;
        }
    }
    folder_json(&app)
}

#[cfg(windows)]
fn pick_folder(owner: isize, start: Option<&Path>) -> Result<Option<PathBuf>, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
        SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::core::{HRESULT, PCWSTR};

    let show = || -> windows::core::Result<Option<PathBuf>> {
        // SAFETY: COM is initialised on this thread, the interfaces are used only here
        // and are released before it is uninitialised.
        unsafe {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            if let Some(start) = start {
                let wide: Vec<u16> = start.as_os_str().encode_wide().chain([0]).collect();
                let item: windows::core::Result<IShellItem> =
                    SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None);
                if let Ok(item) = item {
                    let _ = dialog.SetFolder(&item);
                }
            }
            if let Err(e) = dialog.Show(Some(HWND(owner as *mut _))) {
                if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                    return Ok(None);
                }
                return Err(e);
            }
            let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = name.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(name.0 as *const _));
            Ok(path)
        }
    };
    // SAFETY: paired with CoUninitialize below, on the same thread.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .map_err(|e| format!("could not open the folder dialog: {e}"))?;
    let result = show();
    // SAFETY: every COM object made by `show` is gone by now.
    unsafe { CoUninitialize() };
    result.map_err(|e| format!("could not open the folder dialog: {e}"))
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
    fn a_chosen_folder_is_remembered_while_it_is_there() {
        let parent = std::env::temp_dir().join(format!("canvas-choice-{}", std::process::id()));
        let folder = parent.join("내 문서");
        std::fs::create_dir_all(&folder).unwrap();
        let file = parent.join("save-location.json");
        assert_eq!(chosen_in(&file), None);
        remember_in(&file, &folder).unwrap();
        assert_eq!(chosen_in(&file), Some(folder.clone()));
        std::fs::remove_dir(&folder).unwrap();
        assert_eq!(chosen_in(&file), None);
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn only_a_png_is_taken_as_the_picture() {
        assert!(png_of("data:image/png;base64,iVBORw0KGgo=").is_ok());
        assert!(png_of("data:image/png;base64,aGVsbG8=").is_err());
        assert!(png_of("file:///etc/passwd").is_err());
    }
}
