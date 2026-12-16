//! Voice set up in the app: the person stores their OpenAI key, turns push-to-talk on or
//! off and chooses its shortcut in the chat window, without a command line. What they
//! chose is kept in a small file beside the discovery file; the key itself stays in the
//! OS credential store.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use tauri::Manager;

use crate::api::Shared;
use crate::{VoiceKey, notify, provider, start_voice, voice};

/// The shortcuts offered. The first is used until the person chooses.
const SHORTCUTS: [&str; 3] = ["ctrl+shift+space", "ctrl+alt+v", "ctrl+alt+q"];

#[derive(Debug, Clone, PartialEq)]
struct Saved {
    on: bool,
    shortcut: String,
    /// Whether the stored key also answers typed messages. A key given here is for
    /// voice: typed messages may already be answered by someone else.
    text: bool,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            on: false,
            shortcut: SHORTCUTS[0].into(),
            text: true,
        }
    }
}

impl Saved {
    /// What a settings file says; anything it does not say is as without a file.
    fn read(value: &Value) -> Self {
        let default = Self::default();
        Self {
            on: value["on"].as_bool().unwrap_or(default.on),
            shortcut: value["shortcut"]
                .as_str()
                .map_or(default.shortcut, str::to_owned),
            text: value["text"].as_bool().unwrap_or(default.text),
        }
    }
}

fn path() -> Option<PathBuf> {
    Some(canvas_client::discovery_path()?.with_file_name("voice.json"))
}

fn load() -> Saved {
    path()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map_or_else(Saved::default, |v| Saved::read(&v))
}

fn save(saved: &Saved) -> Result<(), String> {
    let path = path().ok_or("no place for the settings file")?;
    let say = |e: std::io::Error| format!("could not save the voice settings: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(say)?;
    }
    let value = json!({"on": saved.on, "shortcut": saved.shortcut, "text": saved.text});
    std::fs::write(path, value.to_string()).map_err(say)
}

/// Whether the text connector starts with the stored key.
pub fn text_answers() -> bool {
    load().text
}

/// The running push-to-talk, if any, and what starting it takes.
pub struct Voices {
    running: Mutex<Option<VoiceKey>>,
    base_url: String,
    model: String,
    voice: String,
}

impl Voices {
    pub fn new(base_url: String, model: String, voice: String) -> Self {
        Self {
            running: Mutex::new(None),
            base_url,
            model,
            voice,
        }
    }

    fn running(&self) -> MutexGuard<'_, Option<VoiceKey>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Passes a global shortcut's press or release on, if it is the push-to-talk one.
    pub fn key(&self, id: u32, pressed: bool) -> bool {
        match self.running().as_ref().filter(|v| v.id == id) {
            Some(v) => {
                (v.press)(pressed);
                true
            }
            None => false,
        }
    }

    fn stop(&self, shared: &Shared) {
        if let Some(running) = self.running().take() {
            crate::with_shortcuts(|m| {
                let _ = m.unregister(running.hotkey);
            });
            (running.stop)();
        }
        shared.set_voice_on(false);
    }

    /// Starts push-to-talk on `shortcut` in place of what runs. On the main thread, which
    /// owns the global shortcuts.
    pub fn start(
        &self,
        app: &tauri::AppHandle,
        shared: &Arc<Shared>,
        shortcut: &str,
    ) -> Result<(), String> {
        self.stop(shared);
        shared.set_voice_on(true);
        let config = provider::Config {
            base_url: self.base_url.clone(),
            model: provider::DEFAULT_MODEL.to_owned(),
        };
        let voice = voice::Config {
            model: self.model.clone(),
            voice: self.voice.clone(),
            shortcut: shortcut.to_owned(),
        };
        let started = start_voice(app, shared, shortcut, &config, voice)?;
        *self.running() = Some(started);
        Ok(())
    }

    /// At startup: what the person left on.
    pub fn resume(
        &self,
        app: &tauri::AppHandle,
        shared: &Arc<Shared>,
    ) -> Option<Result<String, String>> {
        let saved = load();
        saved.on.then(|| {
            self.start(app, shared, &saved.shortcut)
                .map(|()| saved.shortcut)
        })
    }

    fn json(&self) -> Result<Value, String> {
        let running = self.running().as_ref().map(|v| v.shortcut.clone());
        Ok(json!({
            "has_key": provider::load_key()?.is_some(),
            "on": running.is_some(),
            "shortcut": running.unwrap_or_else(|| load().shortcut),
            "shortcuts": SHORTCUTS,
        }))
    }
}

fn only_chat(window: &tauri::WebviewWindow) -> Result<(), String> {
    if window.label() == "canvas" {
        Ok(())
    } else {
        Err("only the chat window changes the voice settings".into())
    }
}

#[tauri::command]
pub fn voice_settings(
    window: tauri::WebviewWindow,
    voices: tauri::State<'_, Voices>,
) -> Result<Value, String> {
    only_chat(&window)?;
    voices.json()
}

#[tauri::command]
pub fn voice_save_key(
    key: String,
    window: tauri::WebviewWindow,
    voices: tauri::State<'_, Voices>,
) -> Result<Value, String> {
    only_chat(&window)?;
    let key = key.trim();
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("that does not look like an API key".into());
    }
    let had = provider::load_key()?.is_some();
    provider::store_key(key)?;
    if !had {
        save(&Saved {
            text: false,
            ..load()
        })?;
    }
    voices.json()
}

#[tauri::command]
pub fn voice_delete_key(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    voices: tauri::State<'_, Voices>,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<Value, String> {
    only_chat(&window)?;
    voices.stop(&shared);
    provider::delete_key()?;
    save(&Saved {
        on: false,
        ..load()
    })?;
    notify(&app, &shared);
    voices.json()
}

/// Turns push-to-talk on (on `shortcut`) or off, now and for the next start.
#[tauri::command]
pub fn voice_set(
    on: bool,
    shortcut: String,
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    shared: tauri::State<'_, Arc<Shared>>,
) -> Result<Value, String> {
    only_chat(&window)?;
    if !SHORTCUTS.contains(&shortcut.as_str()) {
        return Err("that shortcut is not offered".into());
    }
    let voices = app.state::<Voices>();
    let result = if on {
        voices.start(&app, &shared, &shortcut)
    } else {
        voices.stop(&shared);
        Ok(())
    };
    if result.is_err() {
        // What failed is said in the panel; the header shows only what runs.
        shared.set_voice_on(false);
    }
    save(&Saved {
        on: on && result.is_ok(),
        shortcut,
        ..load()
    })?;
    notify(&app, &shared);
    result?;
    voices.json()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_older_file_leaves_voice_off_and_typed_answers_as_they_were() {
        let saved = Saved::read(&json!({}));
        assert_eq!(saved, Saved::default());
        assert!(!saved.on && saved.text);
    }

    #[test]
    fn every_offered_shortcut_is_one_that_can_be_registered() {
        for s in SHORTCUTS {
            assert!(s.parse::<global_hotkey::hotkey::HotKey>().is_ok(), "{s}");
        }
    }
}
