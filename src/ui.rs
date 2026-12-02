use crate::audio::{
    Audio, Capture, Command as AudioCommand, Devices, Event as AudioEvent, Triggers,
};
use crate::ipc;
use crate::library::{self, Clip, Library, RATE};
use crate::shortcuts::{self, Shortcuts};
use eframe::egui::{
    self, Align, Align2, Button, Color32, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect,
    RichText, Sense, Shape, Stroke, StrokeKind, pos2, vec2,
};
use std::collections::{BTreeSet, HashMap};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const BG: Color32 = Color32::from_rgb(18, 20, 25);
const PANEL: Color32 = Color32::from_rgb(22, 25, 32);
const CARD: Color32 = Color32::from_rgb(28, 32, 41);
const CARD_HOVER: Color32 = Color32::from_rgb(36, 41, 54);
const EDGE: Color32 = Color32::from_rgb(48, 55, 71);
const SELECTED: Color32 = Color32::from_rgb(43, 51, 74);
const INK: Color32 = Color32::from_rgb(236, 239, 248);
const MUTED: Color32 = Color32::from_rgb(158, 168, 189);
const FAINT: Color32 = Color32::from_rgb(78, 89, 113);
const BLUE: Color32 = Color32::from_rgb(174, 192, 255);
const GREEN: Color32 = Color32::from_rgb(148, 224, 192);
const RED: Color32 = Color32::from_rgb(255, 160, 164);

#[derive(Clone, PartialEq, Eq)]
enum Filter {
    All,
    Favorites,
    Collection(String),
}

enum Dialog {
    Import(Box<ImportPicker>),
    Edit(Clip),
    Delete(String),
    NewCollection(String),
    DeleteCollection(String),
    Settings,
    Recording,
}

type Directory = Vec<(bool, PathBuf)>;
type OpenedPath = (PathBuf, Option<Directory>);

struct ImportPicker {
    directory: PathBuf,
    path: String,
    entries: Vec<(bool, PathBuf)>,
    selected: BTreeSet<PathBuf>,
    pending: Option<Receiver<library::Result<OpenedPath>>>,
    error: Option<String>,
}

impl ImportPicker {
    fn new() -> Self {
        let directory = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
        let mut picker = Self {
            directory: directory.clone(),
            path: directory.to_string_lossy().into_owned(),
            entries: Vec::new(),
            selected: BTreeSet::new(),
            pending: None,
            error: None,
        };
        picker.open(directory);
        picker
    }

    fn open(&mut self, path: PathBuf) {
        let (send, receive) = mpsc::channel();
        async_std::task::spawn_blocking(move || {
            let read = || -> std::io::Result<OpenedPath> {
                if std::fs::metadata(&path)?.is_file() {
                    return Ok((path, None));
                }
                let mut entries = Vec::new();
                for entry in std::fs::read_dir(&path)? {
                    let entry = entry?;
                    let kind = entry.file_type()?;
                    entries.push((
                        kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()),
                        entry.path(),
                    ));
                }
                entries.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                Ok((path, Some(entries)))
            };
            let _ = send.send(read().map_err(|error| error.to_string()));
        });
        self.pending = Some(receive);
        self.error = None;
    }

    fn show(&mut self, ui: &mut egui::Ui) -> Option<Vec<PathBuf>> {
        ui.heading("Импорт звуков");
        if let Some(receive) = &self.pending {
            match receive.try_recv() {
                Ok(Ok((path, entries))) => {
                    self.pending = None;
                    let Some(entries) = entries else {
                        return Some(vec![path]);
                    };
                    self.path = path.to_string_lossy().into_owned();
                    self.directory = path;
                    self.entries = entries;
                }
                Ok(Err(error)) => {
                    self.pending = None;
                    self.error = Some(error);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.error = Some("Не удалось открыть путь".into());
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(Duration::from_millis(50));
                }
            }
        }
        let mut open = None;
        ui.horizontal(|ui| {
            if ui.add(button("Вверх", false)).clicked() {
                open = self.directory.parent().map(PathBuf::from);
            }
            let path = ui.add(
                egui::TextEdit::singleline(&mut self.path)
                    .desired_width(228.0)
                    .hint_text("Путь к файлу или папке"),
            );
            if ui.add(button("Открыть", false)).clicked()
                || (path.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
            {
                open = Some(self.directory.join(self.path.trim()));
            }
        });
        if let Some(error) = &self.error {
            ui.label(RichText::new(error).color(RED));
        }
        egui::ScrollArea::vertical()
            .max_height(280.0)
            .auto_shrink([false, false])
            .show_rows(ui, 22.0, self.entries.len(), |ui, rows| {
                for (directory, path) in &self.entries[rows] {
                    let name = path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy();
                    if *directory {
                        if ui.link(format!("{name}/")).clicked() {
                            open = Some(path.clone());
                        }
                    } else {
                        let mut checked = self.selected.contains(path);
                        let response = ui.checkbox(&mut checked, name);
                        if response.changed() {
                            if checked {
                                self.selected.insert(path.clone());
                            } else {
                                self.selected.remove(path);
                            }
                        }
                    }
                }
            });
        if let Some(path) = open {
            self.open(path);
        }
        if ui
            .add_enabled(!self.selected.is_empty(), primary("Импортировать"))
            .clicked()
        {
            return Some(std::mem::take(&mut self.selected).into_iter().collect());
        }
        None
    }
}

enum ImportEvent {
    Imported(Box<Clip>),
    Error(String),
    Done,
}

#[derive(Clone, Copy)]
enum WaveDrag {
    Range(u64),
    Start(u64),
    End(u64),
}

pub struct Board {
    root: PathBuf,
    library: Library,
    writer: library::Writer,
    audio: Audio,
    _commands: ipc::Worker,
    triggers: Triggers,
    devices: Devices,
    microphone: bool,
    route_pending: bool,
    capture: Capture,
    last_capture_check: Instant,
    voice: bool,
    positions: HashMap<String, (u64, bool)>,
    shortcuts: Shortcuts,
    search: String,
    filter: Filter,
    selected: Option<String>,
    dialog: Option<Dialog>,
    notice: Option<(String, bool, Instant)>,
    save_at: Option<Instant>,
    remove_after_save: Vec<PathBuf>,
    capture_hotkey: bool,
    focus_search: bool,
    drag: Option<WaveDrag>,
    zoom: Option<(u64, u64)>,
    import_tx: Sender<ImportEvent>,
    import_rx: Receiver<ImportEvent>,
    import_jobs: usize,
}

impl Board {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        root: PathBuf,
        library: Library,
        listener: UnixListener,
        initial_files: Vec<PathBuf>,
        audio: Audio,
        writer: library::Writer,
    ) -> Self {
        set_style(&cc.egui_ctx);
        let selected = library.clips.first().map(|c| c.id.clone());
        let triggers = Triggers::new(&audio, &root, &library.clips);
        let commands = ipc::Worker::start(listener, triggers.clone(), cc.egui_ctx.clone());
        let mut shortcuts = Shortcuts::new(triggers.clone());
        shortcuts.refresh(&library.clips);
        if shortcuts.wayland && library.settings.global_shortcuts {
            shortcuts.configure(&library.clips);
        }
        audio.send(AudioCommand::Devices);
        let (import_tx, import_rx) = mpsc::channel();
        let mut board = Self {
            root,
            library,
            writer,
            _commands: commands,
            triggers,
            audio,
            devices: Devices::default(),
            microphone: false,
            route_pending: false,
            capture: Capture::default(),
            last_capture_check: Instant::now(),
            voice: false,
            positions: HashMap::new(),
            shortcuts,
            search: String::new(),
            filter: Filter::All,
            selected,
            dialog: None,
            notice: None,
            save_at: None,
            remove_after_save: Vec::new(),
            capture_hotkey: false,
            focus_search: false,
            drag: None,
            zoom: None,
            import_tx,
            import_rx,
            import_jobs: 0,
        };
        board.import_files(initial_files);
        board
    }

    fn notice(&mut self, message: impl Into<String>, error: bool) {
        self.notice = Some((message.into(), error, Instant::now()));
    }

    fn changed(&mut self) {
        self.save_at = Some(Instant::now() + Duration::from_millis(240));
    }

    fn save(&mut self) {
        self.save_at = None;
        let remove = std::mem::take(&mut self.remove_after_save);
        if let Err(error) = self.writer.save(&self.library, remove) {
            self.notice(format!("Не удалось сохранить библиотеку. {error}"), true);
        }
    }

    fn select(&mut self, id: &str) {
        if self.selected.as_deref() != Some(id) {
            self.selected = Some(id.to_owned());
            self.zoom = None;
            self.drag = None;
        }
    }

    fn clip(&self, id: &str) -> Option<&Clip> {
        self.library.clips.iter().find(|c| c.id == id)
    }

    fn change_clip(&mut self, clip: Clip) {
        if let Some(saved) = self.library.clips.iter_mut().find(|c| c.id == clip.id) {
            let bindings_changed =
                saved.hotkey != clip.hotkey || (!clip.hotkey.is_empty() && saved.name != clip.name);
            *saved = clip.clone();
            self.triggers.upsert(&clip);
            self.audio.send(AudioCommand::Update(clip));
            if bindings_changed {
                self.shortcuts.refresh(&self.library.clips);
            }
            self.changed();
        }
    }

    fn trigger(&mut self, id: &str, pause: bool, show: bool) {
        if let Some(clip) = self.clip(id).cloned() {
            if show {
                self.select(id);
            }
            self.audio.send(AudioCommand::Trigger(
                clip.clone(),
                clip.path(&self.root),
                pause,
            ));
        }
    }

    fn visible(&self, clip: &Clip) -> bool {
        let in_folder = match &self.filter {
            Filter::All => true,
            Filter::Favorites => clip.favorite,
            Filter::Collection(name) => &clip.collection == name,
        };
        in_folder
            && (self.search.is_empty()
                || clip
                    .name
                    .to_lowercase()
                    .contains(&self.search.trim().to_lowercase()))
    }

    fn choose_filter(&mut self, filter: Filter) {
        self.filter = filter;
        if self
            .selected
            .as_deref()
            .and_then(|id| self.clip(id))
            .is_some_and(|c| self.visible(c))
        {
            return;
        }
        self.selected = self
            .library
            .clips
            .iter()
            .find(|c| self.visible(c))
            .map(|c| c.id.clone());
        self.zoom = None;
    }

    fn pick_files(&mut self) {
        self.dialog = Some(Dialog::Import(Box::new(ImportPicker::new())));
    }

    fn import_files(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.import_jobs += 1;
        let send = self.import_tx.clone();
        let root = self.root.clone();
        let collection = match &self.filter {
            Filter::Collection(name) => name.clone(),
            _ => String::new(),
        };
        std::thread::spawn(move || {
            for path in paths {
                let event = match library::import(&path, &root, collection.clone()) {
                    Ok(clip) => ImportEvent::Imported(Box::new(clip)),
                    Err(error) => ImportEvent::Error(format!("{} · {error}", path.display())),
                };
                if let Err(error) = send.send(event) {
                    if let ImportEvent::Imported(clip) = error.0 {
                        let _ = std::fs::remove_file(clip.path(&root));
                    }
                    return;
                }
            }
            let _ = send.send(ImportEvent::Done);
        });
    }

    fn tick(&mut self, ctx: &egui::Context) {
        if let Ok(positions) = self.audio.positions.try_read() {
            self.positions.clone_from(&positions);
        }
        while let Ok(error) = self.writer.errors.try_recv() {
            self.notice(error, true);
        }
        while let Ok(event) = self.audio.rx.try_recv() {
            match event {
                AudioEvent::Devices(devices) => self.devices = devices,
                AudioEvent::Route { active, voice } => {
                    if active && !self.microphone {
                        self.audio.refresh_capture();
                        self.last_capture_check = Instant::now();
                    } else if !active {
                        self.capture = Capture::default();
                    }
                    self.microphone = active;
                    self.voice = voice;
                    self.route_pending = false;
                }
                AudioEvent::Capture(capture) => {
                    if self.microphone {
                        self.capture = capture;
                    }
                }
                AudioEvent::Error(error) => self.notice(error, true),
            }
        }

        if self.microphone && self.last_capture_check.elapsed() >= Duration::from_secs(1) {
            self.last_capture_check = Instant::now();
            self.audio.refresh_capture();
        }

        while let Ok(shortcuts::Report(status, registered)) = self.shortcuts.events.try_recv() {
            self.shortcuts.status = status;
            self.shortcuts.registered = registered;
        }
        while let Ok(event) = self.import_rx.try_recv() {
            match event {
                ImportEvent::Imported(mut clip) => {
                    if self
                        .library
                        .collections
                        .iter()
                        .all(|name| name != &clip.collection)
                    {
                        clip.collection.clear();
                    }
                    if self.selected.is_none() && self.visible(&clip) {
                        self.select(&clip.id);
                    }
                    self.triggers.upsert(&clip);
                    self.library.clips.push(*clip);
                    self.changed();
                }
                ImportEvent::Error(error) => self.notice(error, true),
                ImportEvent::Done => self.import_jobs = self.import_jobs.saturating_sub(1),
            }
        }
        if self.save_at.is_some_and(|due| Instant::now() >= due) {
            self.save();
        }
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, error, since)| !error && since.elapsed().as_secs() > 5)
        {
            self.notice = None;
        }
        if crate::EXIT.load(Ordering::Relaxed) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.import_jobs > 0 {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.notice("Импорт ещё идёт", false);
        }
        let paths = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        self.import_files(paths);
    }

    fn keyboard(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::F)) {
            self.focus_search = true;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::O)) {
            self.pick_files();
        }
        if ctx.wants_keyboard_input() {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.audio.send(AudioCommand::Stop(None));
        }
        let keys = pressed_keys(ctx);
        for (key, mods) in keys {
            let Some(hotkey) = shortcuts::from_key(key, mods) else {
                continue;
            };
            if let Some(clip) = self.library.clips.iter().find(|c| {
                !self.shortcuts.registered.contains(&c.id) && c.hotkey.parse().ok() == Some(hotkey)
            }) {
                self.trigger(&clip.id.clone(), false, true);
            } else if key == egui::Key::Space
                && mods.is_none()
                && let Some(id) = self.selected.clone()
            {
                self.trigger(&id, true, true);
            }
        }
    }

    fn header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header")
            .frame(panel(BG, Margin::symmetric(20, 12)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (logo, _) = ui.allocate_exact_size(vec2(31.0, 34.0), Sense::hover());
                    draw_logo(ui.painter(), logo.center());
                    ui.label(RichText::new("soundboardd").size(23.0).strong().color(INK));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(button("Настройки", false).min_size(vec2(94.0, 31.0)))
                            .clicked()
                        {
                            self.audio.send(AudioCommand::Devices);
                            self.dialog = Some(Dialog::Settings);
                        }
                        let title = if self.route_pending {
                            "Подключение…"
                        } else if self.microphone {
                            "Вход активен"
                        } else {
                            "В микрофон"
                        };
                        if ui
                            .add_enabled(
                                !self.route_pending,
                                button(title, self.microphone).min_size(vec2(120.0, 31.0)),
                            )
                            .on_hover_text("Включить выход для записи")
                            .clicked()
                        {
                            self.route_pending = true;
                            self.audio.send(AudioCommand::Microphone(!self.microphone));
                        }
                    });
                });
                ui.add_space(13.0);
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 153.0).max(130.0);
                    let search = ui.add_sized(
                        [width, 37.0],
                        egui::TextEdit::singleline(&mut self.search)
                            .hint_text("Поиск")
                            .margin(Margin::symmetric(13, 9)),
                    );
                    if self.focus_search {
                        search.request_focus();
                        self.focus_search = false;
                    }
                    if !self.search.is_empty()
                        && search.has_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        self.search.clear();
                    }
                    if ui
                        .add(primary("+  Импорт").min_size(vec2(138.0, 37.0)))
                        .on_hover_text("Ctrl+O · перетащите файлы в окно")
                        .clicked()
                    {
                        self.pick_files();
                    }
                });
            });
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar")
            .exact_width(166.0)
            .resizable(false)
            .frame(panel(PANEL, Margin::symmetric(13, 15)).stroke(Stroke::new(1.0_f32, EDGE)))
            .show(ctx, |ui| {
                ui.label(section("БИБЛИОТЕКА"));
                ui.add_space(7.0);
                self.nav(ui, "Все звуки", Filter::All);
                self.nav(ui, "Избранное", Filter::Favorites);
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    ui.label(section("КОЛЛЕКЦИИ"));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(button("+", false))
                            .on_hover_text("Новая коллекция")
                            .clicked()
                        {
                            self.dialog = Some(Dialog::NewCollection(String::new()));
                        }
                    });
                });
                ui.add_space(5.0);
                egui::ScrollArea::vertical()
                    .id_salt("collections")
                    .show(ui, |ui| {
                        for name in self.library.collections.clone() {
                            self.nav(ui, &name, Filter::Collection(name.clone()))
                                .context_menu(|ui| {
                                    if ui.button("Удалить коллекцию").clicked() {
                                        self.dialog = Some(Dialog::DeleteCollection(name.clone()));
                                        ui.close_menu();
                                    }
                                });
                        }
                    });
            });
    }

    fn nav(&mut self, ui: &mut egui::Ui, name: &str, filter: Filter) -> egui::Response {
        let active = self.filter == filter;
        let response = ui.add(
            button(name, active)
                .min_size(vec2(ui.available_width(), 31.0))
                .truncate(),
        );
        if response.clicked() {
            self.choose_filter(filter);
        }
        response
    }

    fn list(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(panel(BG, Margin::symmetric(17, 12)))
            .show(ctx, |ui| {
                let filtered: Vec<_> = self
                    .library
                    .clips
                    .iter()
                    .filter(|c| self.visible(c))
                    .map(|c| c.id.clone())
                    .collect();
                ui.horizontal(|ui| {
                    ui.label(section("ЗВУКИ"));
                    ui.label(
                        RichText::new(filtered.len().to_string())
                            .size(12.0)
                            .color(MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(49.0);
                        ui.label(section("КЛАВИША"));
                    });
                });
                ui.add_space(5.0);
                if filtered.is_empty() {
                    ui.add_space(14.0);
                    let message = if self.import_jobs > 0 {
                        "Импорт звуков…"
                    } else if !self.search.is_empty() {
                        "Нет результатов"
                    } else if self.filter == Filter::Favorites {
                        "Нет избранных звуков"
                    } else {
                        "Нет звуков"
                    };
                    Frame::new()
                        .fill(PANEL)
                        .stroke(Stroke::new(1.0_f32, EDGE))
                        .corner_radius(10)
                        .inner_margin(18)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical_centered(|ui| {
                                ui.label(RichText::new(message).size(16.0).color(INK));
                                if self.filter != Filter::Favorites
                                    && self.search.is_empty()
                                    && self.import_jobs == 0
                                {
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new("Импортируйте или перетащите аудиофайлы")
                                            .color(MUTED),
                                    );
                                }
                            });
                        });
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("tracks")
                        .auto_shrink([false, false])
                        .show_rows(ui, 48.0, filtered.len(), |ui, range| {
                            for i in range {
                                if let Some(clip) = self.clip(&filtered[i]).cloned() {
                                    self.row(ui, clip);
                                }
                            }
                        });
                }
            });
    }

    fn row(&mut self, ui: &mut egui::Ui, clip: Clip) {
        let selected = self.selected.as_deref() == Some(&clip.id);
        let playing = self.positions.get(&clip.id).is_some_and(|p| !p.1);
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), Sense::hover());
        let row_id = ui.make_persistent_id(&clip.id);
        let toggle = Rect::from_min_size(rect.left_top() + vec2(7.0, 7.0), vec2(34.0, 34.0));
        let menu = Rect::from_min_size(rect.right_top() + vec2(-38.0, 7.0), vec2(33.0, 34.0));
        let body = Rect::from_min_max(
            pos2(toggle.right(), rect.top()),
            pos2(menu.left(), rect.bottom()),
        );
        let action = ui.interact(toggle, row_id.with("play"), Sense::click());
        let select = ui.interact(body, row_id.with("select"), Sense::click());
        let more = ui.interact(menu, row_id.with("menu"), Sense::click());
        let bg = if selected {
            SELECTED
        } else if select.hovered() || action.hovered() || more.hovered() {
            CARD_HOVER
        } else {
            CARD
        };
        let painter = ui.painter();
        painter.rect_filled(rect, 9.0, bg);
        if selected {
            painter.rect_stroke(rect, 9.0, Stroke::new(1.0_f32, FAINT), StrokeKind::Inside);
        }

        draw_play(
            painter,
            toggle.center(),
            playing,
            if playing || action.hovered() {
                BLUE
            } else {
                MUTED
            },
        );
        let name_space = (body.width() - 160.0).max(35.0);
        let font = FontId::proportional(14.0);
        let galley = painter.layout_no_wrap(clip.name.clone(), font.clone(), INK);
        if galley.size().x > name_space {
            let mut short = String::new();
            for c in clip.name.chars() {
                short.push(c);
                if painter
                    .layout_no_wrap(format!("{short}…"), font.clone(), INK)
                    .size()
                    .x
                    > name_space
                {
                    short.pop();
                    break;
                }
            }
            short.push('…');
            painter.text(
                pos2(body.left() + 4.0, rect.top() + 8.0),
                Align2::LEFT_TOP,
                short,
                font,
                INK,
            );
        } else {
            painter.galley(pos2(body.left() + 4.0, rect.top() + 8.0), galley, INK);
        }
        let (start, end) = clip.range();
        let mut detail = length(clip.frames);
        if (start, end) != (0, clip.frames) {
            detail.push_str(&format!("  ·  фрагмент {}", length(end - start)));
        }
        if clip.looping {
            detail.push_str("  ·  цикл");
        }
        if clip.favorite {
            detail.push_str("  ·  ★");
        }
        painter.text(
            pos2(body.left() + 4.0, rect.bottom() - 7.0),
            Align2::LEFT_BOTTOM,
            detail,
            FontId::proportional(11.5),
            MUTED,
        );

        if let Ok(hotkey) = clip.hotkey.parse() {
            let text = shortcuts::pretty(hotkey);
            let font = FontId::monospace(11.0);
            let galley = painter.layout_no_wrap(text, font, BLUE);
            let badge = Rect::from_min_size(
                pos2(
                    body.right() - galley.size().x - 19.0,
                    rect.center().y - 11.0,
                ),
                vec2(galley.size().x + 12.0, 22.0),
            );
            painter.rect_filled(badge, 5.0, BG);
            painter.galley(
                pos2(badge.left() + 6.0, badge.center().y - galley.size().y / 2.0),
                galley,
                BLUE,
            );
        }
        painter.text(
            menu.center(),
            Align2::CENTER_CENTER,
            "···",
            FontId::proportional(23.0),
            MUTED,
        );
        if action
            .on_hover_text(if playing {
                "Пауза"
            } else {
                "Воспроизвести"
            })
            .clicked()
            || select.double_clicked()
        {
            self.trigger(&clip.id, true, true);
        } else if select.clicked() {
            self.select(&clip.id);
        }
        if more.on_hover_text("Свойства звука").clicked() {
            self.capture_hotkey = false;
            self.dialog = Some(Dialog::Edit(clip.clone()));
        }
        select.context_menu(|ui| {
            if ui.button("Свойства").clicked() {
                self.capture_hotkey = false;
                self.dialog = Some(Dialog::Edit(clip.clone()));
                ui.close_menu();
            }
            if ui.button("Удалить звук").clicked() {
                self.dialog = Some(Dialog::Delete(clip.id.clone()));
                ui.close_menu();
            }
        });
    }

    fn dock(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("dock")
            .frame(panel(PANEL, Margin::symmetric(19, 11)).stroke(Stroke::new(1.0_f32, EDGE)))
            .show(ctx, |ui| {
                let clip = self
                    .selected
                    .as_deref()
                    .and_then(|id| self.clip(id))
                    .cloned();
                if let Some(mut clip) = clip {
                    self.editor(ui, &mut clip);
                } else {
                    ui.horizontal(|ui| {
                        ui.label(section("ПРОИГРЫВАТЕЛЬ"));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(!self.positions.is_empty(), button("Стоп всё", false))
                                .clicked()
                            {
                                self.audio.send(AudioCommand::Stop(None));
                            }
                        });
                    });
                    let (rect, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 88.0), Sense::hover());
                    ui.painter().rect_filled(rect, 9.0, BG);
                    ui.painter().line_segment(
                        [
                            pos2(rect.left() + 12.0, rect.center().y),
                            pos2(rect.right() - 12.0, rect.center().y),
                        ],
                        Stroke::new(1.0_f32, EDGE),
                    );
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        "Выберите звук",
                        FontId::proportional(14.0),
                        MUTED,
                    );
                }
                ui.add_space(7.0);
                ui.horizontal(|ui| {
                    let (route, tone) = if self.microphone {
                        (
                            if self.voice {
                                "Голос и клипы"
                            } else if self.library.settings.voice {
                                "Ожидание микрофона"
                            } else {
                                "Только клипы"
                            },
                            GREEN,
                        )
                    } else if self.library.settings.monitor {
                        ("Прослушивание", MUTED)
                    } else {
                        ("Выход выключен", MUTED)
                    };
                    let (status, _) = ui.allocate_exact_size(vec2(9.0, 15.0), Sense::hover());
                    ui.painter().circle_filled(status.center(), 3.2, tone);
                    ui.label(RichText::new(route).size(12.0).color(tone));
                    if self.microphone {
                        let receivers = self
                            .capture
                            .recorders
                            .iter()
                            .filter(|r| r.connected && r.running && !r.muted)
                            .count();
                        let label = if self.capture.input_muted {
                            "Вход заглушён".to_owned()
                        } else if receivers == 0 {
                            "Нет записи".to_owned()
                        } else {
                            format!("Запись · {receivers}")
                        };
                        if ui
                            .add(button(&label, receivers > 0))
                            .on_hover_text("Открыть список записей")
                            .clicked()
                        {
                            self.last_capture_check = Instant::now();
                            self.audio.refresh_capture();
                            self.dialog = Some(Dialog::Recording);
                        }
                    }
                    if !self.positions.is_empty() {
                        ui.label(
                            RichText::new(format!("· Активно: {}", self.positions.len()))
                                .size(12.0)
                                .color(MUTED),
                        );
                    }
                    if self.import_jobs > 0 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spinner();
                            ui.label(RichText::new("Импорт…").size(12.0).color(BLUE));
                        });
                    }
                });
                if let Some((message, error, _)) = &self.notice {
                    let clear = ui
                        .horizontal(|ui| {
                            let close = ui
                                .add(button("×", false))
                                .on_hover_text("Скрыть сообщение")
                                .clicked();
                            ui.label(RichText::new(message).size(12.0).color(if *error {
                                RED
                            } else {
                                BLUE
                            }));
                            close
                        })
                        .inner;
                    if clear {
                        self.notice = None;
                    }
                }
            });
    }

    fn editor(&mut self, ui: &mut egui::Ui, clip: &mut Clip) {
        let active = self.positions.get(&clip.id).copied();
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label(section("ФРАГМЕНТ"));
            let (start, end) = clip.range();
            ui.label(RichText::new(&clip.name).size(13.0).color(INK))
                .on_hover_text(&clip.original);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(button(
                        if self.zoom.is_some() {
                            "Весь звук"
                        } else {
                            "Увеличить"
                        },
                        self.zoom.is_some(),
                    ))
                    .on_hover_text("Масштаб фрагмента")
                    .clicked()
                {
                    self.zoom = if self.zoom.is_some() || (start, end) == (0, clip.frames) {
                        None
                    } else {
                        Some((start, end))
                    };
                }
                if ui
                    .add_enabled((start, end) != (0, clip.frames), button("Сброс", false))
                    .clicked()
                {
                    clip.start = 0;
                    clip.end = 0;
                    self.zoom = None;
                    changed = true;
                }
            });
        });
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 89.0), Sense::click_and_drag());
        let visible = self.zoom.unwrap_or((0, clip.frames));
        let take_frame = |x: f32| -> u64 {
            visible.0
                + (((x - rect.left()) / rect.width()).clamp(0.0, 1.0)
                    * (visible.1 - visible.0) as f32)
                    .round() as u64
        };
        let draw_x = |frame: u64| -> f32 {
            rect.left()
                + (((frame as f64 - visible.0 as f64) / (visible.1 - visible.0) as f64)
                    .clamp(0.0, 1.0) as f32)
                    * rect.width()
        };
        if response.drag_started()
            && let Some(origin) = ui.input(|i| i.pointer.press_origin())
        {
            let (start, end) = clip.range();
            self.drag = Some(if start != 0 && (draw_x(start) - origin.x).abs() <= 7.0 {
                WaveDrag::Start(end)
            } else if end != clip.frames && (draw_x(end) - origin.x).abs() <= 7.0 {
                WaveDrag::End(start)
            } else {
                WaveDrag::Range(take_frame(origin.x))
            });
        }
        if let Some(drag) = self.drag
            && let Some(pointer) = ui.input(|i| i.pointer.interact_pos())
        {
            let frame = take_frame(pointer.x);
            let (begin, end) = match drag {
                WaveDrag::Range(origin) => (frame.min(origin), frame.max(origin)),
                WaveDrag::Start(limit) => (frame.min(limit.saturating_sub(1)), limit),
                WaveDrag::End(limit) => (limit, frame.max(limit + 1)),
            };
            if end > begin && clip.range() != (begin, end) {
                clip.start = begin;
                clip.end = end;
                changed = true;
            }
        }
        if response.drag_stopped() {
            self.drag = None;
        }
        if response.clicked()
            && active.is_some()
            && let Some(position) = response.interact_pointer_pos()
        {
            self.audio
                .send(AudioCommand::Seek(clip.id.clone(), take_frame(position.x)));
        }

        let (start, end) = clip.range();
        let at = active.map(|p| p.0).unwrap_or(start);
        wave(
            ui.painter(),
            rect,
            clip,
            visible,
            (start, end),
            active.map(|p| p.0),
        );
        response.on_hover_text("Перетаскивание выделяет фрагмент. Клик перематывает.");

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui
                .add(
                    primary(if active.is_some_and(|p| !p.1) {
                        "Пауза"
                    } else {
                        "Старт"
                    })
                    .min_size(vec2(61.0, 27.0)),
                )
                .clicked()
            {
                self.trigger(&clip.id, true, true);
            }
            if ui
                .add_enabled(active.is_some(), button("Стоп", false))
                .clicked()
            {
                self.audio.send(AudioCommand::Stop(Some(clip.id.clone())));
            }
            if ui
                .add(button("Цикл", clip.looping))
                .on_hover_text("Повтор фрагмента")
                .clicked()
            {
                clip.looping = !clip.looping;
                changed = true;
            }
            ui.label(
                RichText::new(format!("{} / {}", length(at), length(clip.frames)))
                    .monospace()
                    .size(12.0)
                    .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(!self.positions.is_empty(), button("Стоп всё", false))
                    .clicked()
                {
                    self.audio.send(AudioCommand::Stop(None));
                }
                if ui
                    .add(button(
                        if clip.favorite {
                            "В избранном"
                        } else {
                            "В избранное"
                        },
                        clip.favorite,
                    ))
                    .clicked()
                {
                    clip.favorite = !clip.favorite;
                    changed = true;
                }
                if ui.add(button("Свойства", false)).clicked() {
                    self.capture_hotkey = false;
                    self.dialog = Some(Dialog::Edit(clip.clone()));
                }
            });
        });
        ui.horizontal(|ui| {
            let mut begin_s = start as f64 / f64::from(RATE);
            let mut end_s = end as f64 / f64::from(RATE);
            ui.label(RichText::new("Начало").size(12.0).color(MUTED));
            let max_begin = end.saturating_sub(1) as f64 / f64::from(RATE);
            let begin_changed = ui
                .add(
                    egui::DragValue::new(&mut begin_s)
                        .speed(0.02)
                        .range(0.0..=max_begin)
                        .fixed_decimals(3)
                        .suffix(" с"),
                )
                .changed();
            ui.label(RichText::new("Конец").size(12.0).color(MUTED));
            let min_end = (start + 1) as f64 / f64::from(RATE);
            let max_end = clip.frames as f64 / f64::from(RATE);
            let end_changed = ui
                .add(
                    egui::DragValue::new(&mut end_s)
                        .speed(0.02)
                        .range(min_end..=max_end)
                        .fixed_decimals(3)
                        .suffix(" с"),
                )
                .changed();
            if begin_changed {
                clip.start = ((begin_s * f64::from(RATE)).round() as u64).min(end - 1);
            }
            if end_changed {
                clip.end =
                    ((end_s * f64::from(RATE)).round() as u64).clamp(clip.start + 1, clip.frames);
            }
            changed |= begin_changed || end_changed;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let response = ui.add(gain_field(&mut clip.gain));
                changed |= response.changed();
                ui.label(RichText::new("Громкость").size(12.0).color(MUTED));
            });
        });
        if changed {
            self.change_clip(clip.clone());
        }
    }

    fn show_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let mut close = false;
        let mut replacement = None;
        let capturing = self.capture_hotkey;
        let response = egui::Modal::new(egui::Id::new("board_dialog")).show(ctx, |ui| {
            ui.set_width(405.0);
            match &mut dialog {
                Dialog::Import(picker) => {
                    if let Some(paths) = picker.show(ui) {
                        self.import_files(paths);
                        close = true;
                    }
                    close |= ui.add(button("Отмена", false)).clicked();
                }
                Dialog::Edit(clip) => {
                    ui.heading("Свойства звука");
                    ui.add_space(6.0);
                    ui.label(RichText::new(&clip.original).size(12.0).color(MUTED));
                    ui.add_space(8.0);
                    ui.label("Название");
                    ui.add_sized(
                        [ui.available_width(), 28.0],
                        egui::TextEdit::singleline(&mut clip.name).char_limit(160),
                    );
                    ui.add_space(5.0);
                    let collection = if clip.collection.is_empty() {
                        "Без коллекции"
                    } else {
                        &clip.collection
                    };
                    egui::ComboBox::from_id_salt("clip_collection")
                        .width(260.0)
                        .selected_text(collection)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut clip.collection,
                                String::new(),
                                "Без коллекции",
                            );
                            for name in &self.library.collections {
                                ui.selectable_value(&mut clip.collection, name.clone(), name);
                            }
                        });
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut clip.favorite, "Избранное");
                        ui.checkbox(&mut clip.looping, "Зациклить");
                    });
                    ui.add_space(6.0);
                    ui.label("Горячая клавиша");
                    ui.horizontal(|ui| {
                        let current = clip
                            .hotkey
                            .parse()
                            .ok()
                            .map(shortcuts::pretty)
                            .unwrap_or_else(|| "Назначить".into());
                        let label = if self.capture_hotkey {
                            "Нажмите клавиши…"
                        } else {
                            &current
                        };
                        if ui
                            .add(button(label, self.capture_hotkey).min_size(vec2(157.0, 28.0)))
                            .clicked()
                        {
                            self.capture_hotkey = !self.capture_hotkey;
                        }
                        if ui
                            .add_enabled(!clip.hotkey.is_empty(), button("Очистить", false))
                            .clicked()
                        {
                            self.capture_hotkey = false;
                            clip.hotkey.clear();
                        }
                    });
                    if self.capture_hotkey && capturing {
                        for (key, mods) in pressed_keys(ctx) {
                            if key == egui::Key::Escape {
                                self.capture_hotkey = false;
                                break;
                            }
                            if let Some(hotkey) = shortcuts::from_key(key, mods) {
                                clip.hotkey = hotkey.to_string();
                                self.capture_hotkey = false;
                                break;
                            }
                        }
                    }
                    let clash = !clip.hotkey.is_empty()
                        && self
                            .library
                            .clips
                            .iter()
                            .any(|other| other.id != clip.id && other.hotkey == clip.hotkey);
                    if clash {
                        ui.label(RichText::new("Сочетание уже назначено").color(RED));
                    }
                    if self.shortcuts.wayland {
                        ui.label(
                            RichText::new("Глобальные клавиши включаются в настройках.")
                                .color(MUTED)
                                .size(12.0),
                        );
                    }
                    ui.add_space(13.0);
                    ui.horizontal(|ui| {
                        if ui.add(button("Удалить…", false)).clicked() {
                            replacement = Some(Dialog::Delete(clip.id.clone()));
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    !clash && !clip.name.trim().is_empty() && !self.capture_hotkey,
                                    primary("Сохранить"),
                                )
                                .clicked()
                            {
                                self.change_clip(clip.clone());
                                close = true;
                            }
                            close |= ui.add(button("Отмена", false)).clicked();
                        });
                    });
                }
                Dialog::Delete(id) => {
                    ui.heading("Удалить звук?");
                    let name = self.clip(id).map(|c| c.name.as_str()).unwrap_or_default();
                    ui.label(format!("«{name}»"));
                    ui.add_space(11.0);
                    ui.horizontal(|ui| {
                        if ui.add(button("Удалить", false)).clicked() {
                            self.delete_clip(id);
                            close = true;
                        }
                        close |= ui.add(button("Отмена", false)).clicked();
                    });
                }
                Dialog::NewCollection(name) => {
                    ui.heading("Новая коллекция");
                    let entry = ui.add_sized(
                        [ui.available_width(), 30.0],
                        egui::TextEdit::singleline(name)
                            .hint_text("Название")
                            .char_limit(45),
                    );
                    if !ui.memory(|m| m.has_focus(entry.id)) {
                        entry.request_focus();
                    }
                    let name_value = name.trim().to_owned();
                    let valid = !name_value.is_empty()
                        && !self.library.collections.iter().any(|c| c == &name_value);
                    ui.add_space(9.0);
                    ui.horizontal(|ui| {
                        let enter = ctx.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add_enabled(valid, primary("Создать")).clicked() || (valid && enter)
                        {
                            self.library.collections.push(name_value.clone());
                            self.choose_filter(Filter::Collection(name_value));
                            self.changed();
                            close = true;
                        }
                        close |= ui.add(button("Отмена", false)).clicked();
                    });
                }
                Dialog::DeleteCollection(name) => {
                    ui.heading("Удалить коллекцию?");
                    ui.label(format!("Звуки из «{name}» останутся в библиотеке."));
                    ui.add_space(11.0);
                    ui.horizontal(|ui| {
                        if ui.add(button("Удалить коллекцию", false)).clicked() {
                            self.library.collections.retain(|c| c != name);
                            for clip in &mut self.library.clips {
                                if &clip.collection == name {
                                    clip.collection.clear();
                                }
                            }
                            self.choose_filter(Filter::All);
                            self.changed();
                            close = true;
                        }
                        close |= ui.add(button("Отмена", false)).clicked();
                    });
                }
                Dialog::Recording => {
                    ui.heading("Активные записи");
                    ui.label(
                        RichText::new("Выберите soundboardd в приложении записи.")
                            .size(12.0)
                            .color(MUTED),
                    );
                    if self.capture.input_muted {
                        ui.label(RichText::new("Вход заглушён в системе.").color(RED));
                    }
                    if self.capture.recorders.is_empty() {
                        ui.add_space(6.0);
                        ui.label("Нет активных записей.");
                    }
                    egui::ScrollArea::vertical()
                        .max_height(240.0)
                        .show(ui, |ui| {
                            for recorder in &self.capture.recorders {
                                ui.push_id(recorder.id, |ui| {
                                    ui.separator();
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(&recorder.name).strong().color(INK));
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if recorder.connected {
                                                    ui.label(
                                                        RichText::new(if recorder.muted {
                                                            "Заглушено"
                                                        } else if recorder.running {
                                                            "Подключено"
                                                        } else {
                                                            "Приостановлено"
                                                        })
                                                        .color(if recorder.muted {
                                                            RED
                                                        } else {
                                                            GREEN
                                                        }),
                                                    );
                                                } else if ui
                                                    .add_enabled(
                                                        self.microphone,
                                                        button("Вход soundboardd", true),
                                                    )
                                                    .clicked()
                                                {
                                                    self.audio.send(AudioCommand::MoveRecorder(
                                                        recorder.id,
                                                        recorder.client,
                                                    ));
                                                }
                                            },
                                        );
                                    });
                                    if !recorder.connected {
                                        ui.label(
                                            RichText::new(&recorder.input_name)
                                                .size(12.0)
                                                .color(MUTED),
                                        );
                                    }
                                });
                            }
                        });
                    ui.add_space(8.0);
                    close |= ui.add(primary("Готово")).clicked();
                }
                Dialog::Settings => {
                    ui.heading("Настройки");
                    ui.add_space(8.0);
                    ui.label(section("АУДИО"));
                    self.audio_settings(ui);
                    ui.add_space(12.0);
                    ui.label(section("ГОРЯЧИЕ КЛАВИШИ"));
                    ui.label(RichText::new(&self.shortcuts.status).color(MUTED));
                    if self.shortcuts.native_wayland()
                        && ui.add(button("Глобальные сочетания", false)).clicked()
                    {
                        self.shortcuts.configure(&self.library.clips);
                        self.library.settings.global_shortcuts = self
                            .library
                            .clips
                            .iter()
                            .any(|clip| !clip.hotkey.is_empty());
                        self.changed();
                    }
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui.add(button("Обновить устройства", false)).clicked()
                        {
                            self.audio.send(AudioCommand::Devices);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            close |= ui.add(primary("Готово")).clicked();
                        });
                    });
                }
            }
        });
        if let Some(replacement) = replacement {
            self.dialog = Some(replacement);
        } else if !close && (capturing || !response.should_close()) {
            self.dialog = Some(dialog);
        } else {
            self.capture_hotkey = false;
        }
    }

    fn audio_settings(&mut self, ui: &mut egui::Ui) {
        let settings = &mut self.library.settings;
        let mut changed = ui
            .checkbox(&mut settings.monitor, "Прослушивание клипов")
            .changed();
        changed |= device_choice(
            ui,
            "output",
            &self.devices.outputs,
            &mut settings.output,
            "Системный выход",
        );
        changed |= ui
            .checkbox(&mut settings.voice, "Передавать голос")
            .changed();
        changed |= device_choice(
            ui,
            "input",
            &self.devices.inputs,
            &mut settings.mic,
            "Системный микрофон",
        );
        ui.horizontal(|ui| {
            ui.label("Громкость клипов");
            changed |= ui.add(gain_field(&mut settings.master)).changed();
        });
        ui.horizontal(|ui| {
            ui.label("Громкость голоса");
            changed |= ui.add(gain_field(&mut settings.voice_gain)).changed();
        });
        if changed {
            self.audio.send(AudioCommand::Settings(settings.clone()));
            self.changed();
        }
    }

    fn delete_clip(&mut self, id: &str) {
        let Some(index) = self.library.clips.iter().position(|c| c.id == id) else {
            return;
        };
        let clip = self.library.clips.remove(index);
        self.triggers.remove(id);
        self.audio.send(AudioCommand::Stop(Some(id.to_owned())));
        self.remove_after_save.push(clip.path(&self.root));
        self.save();
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
            self.choose_filter(self.filter.clone());
        }
        self.shortcuts.refresh(&self.library.clips);
    }
}

impl eframe::App for Board {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.tick(ctx);
        self.keyboard(ctx);
        self.header(ctx);
        self.dock(ctx);
        self.sidebar(ctx);
        self.list(ctx);
        self.show_dialog(ctx);
        self.shortcuts.set_capture(self.capture_hotkey);
        let interval = if !self.positions.is_empty() {
            23
        } else if self.route_pending || self.import_jobs > 0 || self.dialog.is_some() {
            65
        } else {
            200
        };
        let next_save = self.save_at.map_or(Duration::MAX, |due| {
            due.saturating_duration_since(Instant::now())
        });
        ctx.request_repaint_after(Duration::from_millis(interval).min(next_save));
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        if self.save_at.is_some() {
            self.save();
        }
    }
}

fn pressed_keys(ctx: &egui::Context) -> Vec<(egui::Key, egui::Modifiers)> {
    ctx.input(|i| {
        i.events
            .iter()
            .filter_map(|event| {
                if let egui::Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                } = event
                {
                    Some((physical_key.unwrap_or(*key), *modifiers))
                } else {
                    None
                }
            })
            .collect()
    })
}

fn device_choice(
    ui: &mut egui::Ui,
    id: &str,
    devices: &[crate::audio::Device],
    value: &mut String,
    auto: &str,
) -> bool {
    let previous = value.clone();
    let label = if value.is_empty() {
        auto
    } else {
        devices
            .iter()
            .find(|d| d.name == *value)
            .map(|d| d.label.as_str())
            .unwrap_or("Устройство недоступно")
    };
    egui::ComboBox::from_id_salt(id)
        .width(ui.available_width() - 8.0)
        .selected_text(label)
        .show_ui(ui, |ui| {
            ui.selectable_value(value, String::new(), auto);
            for device in devices {
                ui.selectable_value(value, device.name.clone(), &device.label);
            }
        });
    previous != *value
}

fn gain_field(gain: &mut f64) -> egui::DragValue<'_> {
    egui::DragValue::from_get_set(|value| {
        if let Some(percent) = value.filter(|percent| percent.is_finite()) {
            *gain = percent.max(0.0) / 100.0;
        }
        (*gain * 100.0).min(f64::MAX)
    })
    .speed(1.0)
    .range(0.0..=f64::INFINITY)
    .max_decimals(1)
    .suffix(" %")
    .custom_parser(|text| {
        text.trim()
            .trim_end_matches('%')
            .trim()
            .replace(',', ".")
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    })
}

fn length(frames: u64) -> String {
    let seconds = frames / u64::from(RATE);
    if seconds < 10 {
        let tenths = (frames * 10 + u64::from(RATE) / 2) / u64::from(RATE);
        return format!("0:{:02}.{}", tenths / 10, tenths % 10);
    }
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn panel(fill: Color32, margin: Margin) -> Frame {
    Frame::new().fill(fill).inner_margin(margin)
}

fn section(label: &str) -> RichText {
    RichText::new(label).size(11.5).color(MUTED).strong()
}

fn button(label: &str, active: bool) -> Button<'_> {
    Button::new(RichText::new(label).color(if active { BLUE } else { INK }))
        .fill(if active { SELECTED } else { CARD })
        .stroke(Stroke::new(1.0_f32, if active { FAINT } else { EDGE }))
        .corner_radius(7)
}

fn primary(label: &str) -> Button<'_> {
    Button::new(
        RichText::new(label)
            .strong()
            .color(Color32::from_rgb(22, 32, 63)),
    )
    .fill(BLUE)
    .stroke(Stroke::NONE)
    .corner_radius(7)
}

fn draw_logo(painter: &egui::Painter, center: Pos2) {
    for (i, height) in [7.0, 13.0, 20.0, 26.0, 18.0, 11.0, 6.0]
        .into_iter()
        .enumerate()
    {
        let x = center.x + (i as f32 - 3.0) * 4.0;
        painter.line_segment(
            [
                pos2(x, center.y - height / 2.0),
                pos2(x, center.y + height / 2.0),
            ],
            Stroke::new(2.0_f32, BLUE),
        );
    }
}

fn draw_play(painter: &egui::Painter, center: Pos2, playing: bool, color: Color32) {
    painter.circle_stroke(center, 8.5, Stroke::new(1.2_f32, color));
    if playing {
        for x in [-2.0, 2.0] {
            painter.line_segment(
                [center + vec2(x, -3.2), center + vec2(x, 3.2)],
                Stroke::new(1.5_f32, color),
            );
        }
    } else {
        painter.add(Shape::convex_polygon(
            vec![
                center + vec2(-2.2, -3.6),
                center + vec2(3.8, 0.0),
                center + vec2(-2.2, 3.6),
            ],
            color,
            Stroke::NONE,
        ));
    }
}

fn wave(
    painter: &egui::Painter,
    rect: Rect,
    clip: &Clip,
    visible: (u64, u64),
    range: (u64, u64),
    at: Option<u64>,
) {
    painter.rect_filled(rect, 8, BG);
    let span = (visible.1 - visible.0) as f64;
    let x = |frame: u64| {
        rect.left()
            + ((frame as f64 - visible.0 as f64) / span).clamp(0.0, 1.0) as f32 * rect.width()
    };
    let restricted = range != (0, clip.frames);
    if restricted {
        let left = x(range.0);
        let right = x(range.1);
        let selection = Rect::from_min_max(pos2(left, rect.top()), pos2(right, rect.bottom()));
        painter.rect_filled(selection, 0, Color32::from_rgb(32, 43, 74));
        for border in [left, right] {
            painter.line_segment(
                [pos2(border, rect.top()), pos2(border, rect.bottom())],
                Stroke::new(1.0_f32, BLUE),
            );
            painter.rect_filled(
                Rect::from_center_size(pos2(border, rect.top() + 10.0), vec2(5.0, 14.0)),
                2,
                BLUE,
            );
        }
    }
    let bars = (rect.width() / 5.0).floor().max(1.0) as usize;
    for i in 0..bars {
        let left = visible.0 as f64 + (i as f64 / bars as f64) * span;
        let right = visible.0 as f64 + ((i + 1) as f64 / bars as f64) * span;
        let n = clip.peaks.len();
        let peak = if n == 0 {
            0.0
        } else {
            let from = (left / clip.frames as f64 * n as f64) as usize;
            let to = (right / clip.frames as f64 * n as f64).ceil() as usize;
            clip.peaks[from.min(n - 1)..to.max(from + 1).min(n)]
                .iter()
                .copied()
                .fold(0.0, f32::max)
        };
        let center = rect.left() + ((i as f32 + 0.5) / bars as f32) * rect.width();
        let frame = ((right + left) * 0.5) as u64;
        let height = (peak.sqrt() * (rect.height() - 19.0)).max(2.5);
        let color = if frame < range.0 || frame > range.1 {
            FAINT
        } else if at.is_some_and(|a| frame <= a) {
            BLUE
        } else {
            Color32::from_rgb(116, 135, 192)
        };
        painter.rect_filled(
            Rect::from_center_size(pos2(center, rect.center().y), vec2(2.8, height)),
            CornerRadius::same(1),
            color,
        );
    }
    if let Some(frame) = at
        && frame >= visible.0
        && frame <= visible.1
    {
        let x = x(frame);
        painter.line_segment(
            [pos2(x, rect.top() + 3.0), pos2(x, rect.bottom() - 3.0)],
            Stroke::new(2.0_f32, INK),
        );
    }
}

fn set_style(ctx: &egui::Context) {
    let mut style = egui::Style::default();
    let mut visuals = egui::Visuals::dark();
    visuals.override_text_color = Some(INK);
    visuals.panel_fill = BG;
    visuals.window_fill = PANEL;
    visuals.extreme_bg_color = CARD;
    visuals.faint_bg_color = CARD;
    visuals.window_stroke = Stroke::new(1.0_f32, EDGE);
    visuals.selection.bg_fill = SELECTED;
    visuals.selection.stroke.color = BLUE;
    visuals.widgets.noninteractive.bg_fill = PANEL;
    visuals.widgets.noninteractive.fg_stroke.color = MUTED;
    visuals.widgets.inactive.bg_fill = CARD;
    visuals.widgets.inactive.weak_bg_fill = CARD;
    visuals.widgets.inactive.bg_stroke.color = EDGE;
    visuals.widgets.hovered.bg_fill = CARD_HOVER;
    visuals.widgets.hovered.weak_bg_fill = CARD_HOVER;
    visuals.widgets.hovered.bg_stroke.color = BLUE;
    visuals.widgets.active.bg_fill = SELECTED;
    visuals.widgets.active.weak_bg_fill = SELECTED;
    visuals.widgets.active.bg_stroke.color = BLUE;
    style.visuals = visuals;
    style.spacing.item_spacing = vec2(7.0, 6.0);
    style.spacing.button_padding = vec2(9.0, 4.0);
    style.spacing.slider_width = 88.0;
    style.spacing.interact_size.y = 25.0;
    ctx.set_style(style);
}
