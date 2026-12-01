use crate::{audio::Triggers, library::Clip};
use eframe::egui;
use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

#[derive(Clone)]
pub struct Binding {
    pub id: String,
    pub name: String,
    pub hotkey: HotKey,
}

pub struct Report(pub String, pub Vec<String>);

pub struct Shortcuts {
    pub wayland: bool,
    manager: Option<GlobalHotKeyManager>,
    x11: Arc<RwLock<HashMap<u32, Binding>>>,
    triggers: Triggers,
    capture: Arc<AtomicBool>,
    cancel: Option<async_std::channel::Sender<()>>,
    pub events: std::sync::mpsc::Receiver<Report>,
    sender: std::sync::mpsc::Sender<Report>,
    pub registered: Vec<String>,
    pub status: String,
}

impl Shortcuts {
    pub fn new(triggers: Triggers) -> Self {
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        let wayland = session == "wayland"
            || (session != "x11" && std::env::var_os("WAYLAND_DISPLAY").is_some());
        let manager = if wayland {
            None
        } else {
            GlobalHotKeyManager::new().ok()
        };
        let status = if wayland && on_hyprland() {
            "Глобальные сочетания выключены"
        } else if manager.is_some() {
            "Глобальные сочетания X11"
        } else {
            "Клавиши работают в окне"
        };
        let (sender, events) = std::sync::mpsc::channel();
        let x11 = Arc::<RwLock<HashMap<u32, Binding>>>::default();
        let capture = Arc::new(AtomicBool::new(false));
        if manager.is_some() {
            let keys = x11.clone();
            let player = triggers.clone();
            let capture = capture.clone();
            GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
                if event.state() == HotKeyState::Pressed
                    && !capture.load(Ordering::Relaxed)
                    && let Some(binding) = keys.read().unwrap().get(&event.id())
                {
                    player.play(&binding.id);
                }
            }));
        }
        Self {
            wayland,
            manager,
            x11,
            triggers,
            capture,
            cancel: None,
            events,
            sender,
            registered: Vec::new(),
            status: status.into(),
        }
    }

    pub fn refresh(&mut self, clips: &[Clip]) {
        if self.wayland {
            if self.cancel.is_some() {
                self.status = "Сочетания изменены. Обновите регистрацию.".into();
            }
            return;
        }
        let Some(manager) = &self.manager else { return };
        let old_keys = std::mem::take(&mut *self.x11.write().unwrap());
        for old in old_keys.values() {
            let _ = manager.unregister(old.hotkey);
        }
        let mut active = HashMap::new();
        let mut failed = Vec::new();
        for binding in bindings(clips) {
            if manager.register(binding.hotkey).is_ok() {
                active.insert(binding.hotkey.id(), binding);
            } else {
                failed.push(pretty(binding.hotkey));
            }
        }
        self.registered = active.values().map(|b| b.id.clone()).collect();
        *self.x11.write().unwrap() = active;
        self.status = if failed.is_empty() {
            format!("X11 · сочетаний: {}", self.registered.len())
        } else {
            format!("Локальные сочетания: {}", failed.join(", "))
        };
    }

    pub fn set_capture(&self, active: bool) {
        self.capture.store(active, Ordering::Relaxed);
    }

    pub fn native_wayland(&self) -> bool {
        self.wayland && on_hyprland()
    }

    pub fn configure(&mut self, clips: &[Clip]) {
        let available = bindings(clips);
        if let Some(cancel) = self.cancel.take() {
            cancel.close();
        }
        self.registered.clear();
        if available.is_empty() {
            self.status = "Назначьте клавиши звукам".into();
            return;
        }
        if !self.native_wayland() {
            self.status = "Клавиши работают в окне".into();
            return;
        }
        self.status = "Подключение Hyprland…".into();
        let (cancel, receive) = async_std::channel::bounded(1);
        self.cancel = Some(cancel);
        let events = self.sender.clone();
        let triggers = self.triggers.clone();
        let capture = self.capture.clone();
        async_std::task::spawn_blocking(move || {
            if let Err(error) =
                crate::hyprland::run(&available, &receive, &events, triggers, capture)
                && !receive.is_closed()
            {
                let _ = events.send(Report(
                    format!("Hyprland: {error}. Клавиши работают в окне."),
                    Vec::new(),
                ));
            }
        });
    }
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.close();
        }
    }
}

fn on_hyprland() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        || std::env::var("XDG_CURRENT_DESKTOP")
            .is_ok_and(|desktop| desktop.to_lowercase().contains("hyprland"))
}

fn bindings(clips: &[Clip]) -> Vec<Binding> {
    clips
        .iter()
        .filter_map(|clip| {
            clip.hotkey.parse().ok().map(|hotkey| Binding {
                id: clip.id.clone(),
                name: clip.name.clone(),
                hotkey,
            })
        })
        .collect()
}

pub fn from_key(key: egui::Key, modifiers: egui::Modifiers) -> Option<HotKey> {
    let key_name = match key {
        egui::Key::ArrowUp => "Up",
        egui::Key::ArrowDown => "Down",
        egui::Key::ArrowLeft => "Left",
        egui::Key::ArrowRight => "Right",
        egui::Key::Minus => "Minus",
        egui::Key::Equals => "Equal",
        egui::Key::Semicolon => "Semicolon",
        egui::Key::OpenBracket => "BracketLeft",
        egui::Key::CloseBracket => "BracketRight",
        egui::Key::Backslash => "Backslash",
        egui::Key::Slash => "Slash",
        egui::Key::Comma => "Comma",
        egui::Key::Period => "Period",
        egui::Key::Backtick => "Backquote",
        egui::Key::Quote => "Quote",
        _ => key.name(),
    };
    let key = key_name.parse::<HotKey>().ok()?.key;
    let mut mods = Modifiers::empty();
    mods.set(Modifiers::CONTROL, modifiers.ctrl);
    mods.set(Modifiers::ALT, modifiers.alt);
    mods.set(Modifiers::SHIFT, modifiers.shift);
    mods.set(
        Modifiers::SUPER,
        modifiers.mac_cmd || (modifiers.command && !modifiers.ctrl),
    );
    Some(HotKey::new(Some(mods), key))
}

pub fn pretty(hotkey: HotKey) -> String {
    let names = ["Ctrl", "Alt", "Shift", "Super"];
    let mut parts = Vec::new();
    for (name, modifier) in names.into_iter().zip([
        Modifiers::CONTROL,
        Modifiers::ALT,
        Modifiers::SHIFT,
        Modifiers::SUPER,
    ]) {
        if hotkey.mods.contains(modifier) {
            parts.push(name.to_owned());
        }
    }
    let key = match hotkey.key {
        Code::ArrowUp => "Up".to_string(),
        Code::ArrowDown => "Down".to_string(),
        Code::ArrowLeft => "Left".to_string(),
        Code::ArrowRight => "Right".to_string(),
        key => {
            let key = key.to_string();
            key.strip_prefix("Key")
                .or_else(|| key.strip_prefix("Digit"))
                .unwrap_or(&key)
                .into()
        }
    };
    parts.push(key);
    parts.join("+")
}
