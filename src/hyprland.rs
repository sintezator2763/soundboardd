use crate::audio::Triggers;
use crate::shortcuts::{Binding, Report, pretty};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};

mod protocol {
    #[expect(
        clippy::single_component_path_imports,
        reason = "Generated modules import super::wayland_client"
    )]
    use wayland_client;
    mod __interfaces {
        use wayland_client::backend as wayland_backend;

        wayland_scanner::generate_interfaces!("protocols/hyprland-global-shortcuts-v1.xml");
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/hyprland-global-shortcuts-v1.xml");
}

use protocol::hyprland_global_shortcut_v1::{Event, HyprlandGlobalShortcutV1};
use protocol::hyprland_global_shortcuts_manager_v1::HyprlandGlobalShortcutsManagerV1;

static SESSION: Mutex<()> = Mutex::new(());

struct State {
    triggers: Triggers,
    capture: Arc<AtomicBool>,
}

delegate_noop!(State: ignore HyprlandGlobalShortcutsManagerV1);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<HyprlandGlobalShortcutV1, String> for State {
    fn event(
        state: &mut Self,
        _: &HyprlandGlobalShortcutV1,
        event: Event,
        id: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, Event::Pressed { .. }) && !state.capture.load(Ordering::Relaxed) {
            state.triggers.play(id);
        }
    }
}

pub fn run(
    bindings: &[Binding],
    cancel: &async_std::channel::Receiver<()>,
    events: &mpsc::Sender<Report>,
    triggers: Triggers,
    capture: Arc<AtomicBool>,
) -> crate::library::Result<()> {
    let _exclusive = SESSION.lock().unwrap();
    if cancel.is_closed() {
        return Ok(());
    }

    let connection = Connection::connect_to_env().map_err(|error| error.to_string())?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&connection).map_err(|error| error.to_string())?;
    let qh = queue.handle();
    let manager: HyprlandGlobalShortcutsManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(|error| error.to_string())?;
    let shortcuts: Vec<_> = bindings
        .iter()
        .map(|binding| {
            manager.register_shortcut(
                binding.id.clone(),
                crate::APP_ID.into(),
                format!("Воспроизвести «{}»", binding.name),
                pretty(binding.hotkey),
                &qh,
                binding.id.clone(),
            )
        })
        .collect();
    let mut state = State { triggers, capture };
    queue
        .roundtrip(&mut state)
        .map_err(|error| error.to_string())?;

    let _ = events.send(Report(
        format!(
            "Hyprland · действий: {} (hyprctl globalshortcuts)",
            shortcuts.len()
        ),
        Vec::new(),
    ));
    while !cancel.is_closed() {
        queue
            .dispatch_pending(&mut state)
            .map_err(|error| error.to_string())?;
        connection.flush().map_err(|error| error.to_string())?;
        if let Some(read) = queue.prepare_read() {
            let mut socket = libc::pollfd {
                fd: read.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut socket, 1, 100) };
            if ready > 0 {
                read.read().map_err(|error| error.to_string())?;
            }
        }
    }
    for shortcut in shortcuts {
        shortcut.destroy();
    }
    manager.destroy();
    let _ = connection.flush();
    Ok(())
}
