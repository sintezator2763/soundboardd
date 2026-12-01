mod audio;
mod hyprland;
mod ipc;
mod library;
mod shortcuts;
mod ui;

use crate::library::{Library, Result, default_root};
use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

const APP_ID: &str = "io.github.soundboardd";

static EXIT: AtomicBool = AtomicBool::new(false);

extern "C" fn request_exit(_: libc::c_int) {
    EXIT.store(true, Ordering::Relaxed);
}

fn main() -> std::process::ExitCode {
    if let Err(message) = run() {
        eprintln!("soundboardd: {message}");
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let primary = args.next();
    let mut initial_files = Vec::new();
    let root = std::env::var_os("SOUNDBOARDD_TEST_ROOT")
        .map(PathBuf::from)
        .map_or_else(default_root, Ok)?;
    match primary.as_deref().and_then(|s| s.to_str()) {
        Some("--version") => {
            println!("soundboardd {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!(
                "soundboardd {}\n  soundboardd [ФАЙЛ...]\n  soundboardd --list\n  soundboardd --play ID\n  soundboardd --stop\n  soundboardd --microphone on|off",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        Some("--audio-cleanup") => return audio::cleanup_on_parent_exit(),
        Some("--list") => {
            for clip in Library::load(&root)?.clips {
                println!("{}\t{}", clip.id, clip.name);
            }
            return Ok(());
        }
        Some("--play") => {
            let id = args
                .next()
                .and_then(|s| s.into_string().ok())
                .ok_or("Укажите ID звука из --list")?;
            if !id.bytes().all(|b| b.is_ascii_hexdigit()) || id.is_empty() {
                return Err("Укажите ID звука из --list".into());
            }
            return ipc::send(ipc::Command::Trigger(id));
        }
        Some("--stop") => return ipc::send(ipc::Command::Stop),
        Some("--microphone") => {
            let option = args.next();
            let active = match option.as_deref().and_then(|s| s.to_str()) {
                Some("on") => true,
                Some("off") => false,
                _ => return Err("Используйте --microphone on или --microphone off".into()),
            };
            return ipc::send(ipc::Command::Microphone(active));
        }
        Some(flag) if flag.starts_with("--") => return Err(format!("Неизвестный параметр {flag}")),
        _ => {
            initial_files.extend(primary.map(PathBuf::from));
            initial_files.extend(args.map(PathBuf::from));
        }
    }

    let listener = match ipc::listen() {
        Ok(listener) => listener,
        Err(error) if initial_files.is_empty() => {
            return ipc::send(ipc::Command::Raise).map_err(|_| error);
        }
        Err(error) => {
            return Err(format!(
                "Закройте другой экземпляр или перетащите файлы в его окно. {error}"
            ));
        }
    };
    let library = Library::load(&root)?;
    let _instance = listener.try_clone().map_err(|error| error.to_string())?;
    let (writer, writes) = library::Writer::start(root.clone());
    let (audio, audio_runtime) = audio::Audio::new(library.settings.clone());
    unsafe {
        libc::signal(
            libc::SIGTERM,
            request_exit as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            request_exit as *const () as libc::sighandler_t,
        );
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("soundboardd")
        .with_app_id(APP_ID)
        .with_inner_size([900.0, 690.0])
        .with_min_inner_size([680.0, 570.0])
        .with_drag_and_drop(true);
    if let Ok(icon) =
        eframe::icon_data::from_png_bytes(include_bytes!("../packaging/soundboardd.png"))
    {
        viewport = viewport.with_icon(icon);
    }

    let result = eframe::run_native(
        "soundboardd",
        eframe::NativeOptions {
            viewport,
            persist_window: false,
            vsync: false,
            ..Default::default()
        },
        Box::new(move |cc| {
            Ok(Box::new(ui::Board::new(
                cc,
                root,
                library,
                listener,
                initial_files,
                audio,
                writer,
            )))
        }),
    )
    .map_err(|e| e.to_string());
    drop(audio_runtime);
    let _ = writes.join();
    result
}
