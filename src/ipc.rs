use crate::{audio::Triggers, library::Result};
use eframe::egui;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone, Debug)]
pub enum Command {
    Raise,
    Trigger(String),
    Stop,
    Microphone(bool),
}

fn address() -> std::io::Result<SocketAddr> {
    let uid = unsafe { libc::geteuid() };
    let suffix = std::env::var("SOUNDBOARDD_TEST_INSTANCE").unwrap_or_default();
    SocketAddr::from_abstract_name(format!("soundboardd-{uid}-{suffix}"))
}

pub fn listen() -> Result<UnixListener> {
    let listener = UnixListener::bind_addr(&address().map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(listener)
}

pub fn send(command: Command) -> Result<()> {
    let mut stream = UnixStream::connect_addr(&address().map_err(|e| e.to_string())?)
        .map_err(|e| format!("Откройте soundboardd. {e}"))?;
    if !same_user(&stream) {
        return Err("Не удалось подтвердить владельца экземпляра soundboardd".into());
    }
    let payload = match command {
        Command::Raise => "raise\n".into(),
        Command::Stop => "stop\n".into(),
        Command::Microphone(true) => "mic-on\n".into(),
        Command::Microphone(false) => "mic-off\n".into(),
        Command::Trigger(id) => format!("play {id}\n"),
    };
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| e.to_string())
}

fn receive(listener: &UnixListener) -> Vec<Command> {
    let mut commands = Vec::new();
    for _ in 0..16 {
        let Ok((stream, _)) = listener.accept() else {
            break;
        };
        if !same_user(&stream) {
            continue;
        }
        let _ = stream.set_read_timeout(Some(Duration::from_millis(6)));
        let mut line = String::new();
        if BufReader::new(stream.take(8192))
            .read_line(&mut line)
            .is_ok()
        {
            match line.trim_end_matches(['\r', '\n']) {
                "raise" => commands.push(Command::Raise),
                "stop" => commands.push(Command::Stop),
                "mic-on" => commands.push(Command::Microphone(true)),
                "mic-off" => commands.push(Command::Microphone(false)),
                text => {
                    if let Some(id) = text.strip_prefix("play ") {
                        commands.push(Command::Trigger(id.to_owned()));
                    }
                }
            }
        }
    }
    commands
}

pub struct Worker {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start(listener: UnixListener, triggers: Triggers, ui: egui::Context) -> Self {
        let (stop, commands) = mpsc::channel();
        let thread = thread::spawn(move || {
            loop {
                for command in receive(&listener) {
                    match command {
                        Command::Raise => {
                            ui.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                            ui.send_viewport_cmd(egui::ViewportCommand::Focus);
                        }
                        Command::Trigger(id) => triggers.play(&id),
                        Command::Stop => triggers.stop(),
                        Command::Microphone(active) => triggers.microphone(active),
                    }
                }
                if !matches!(
                    commands.recv_timeout(Duration::from_millis(20)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn same_user(stream: &UnixStream) -> bool {
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    status == 0 && credentials.uid == unsafe { libc::geteuid() }
}
