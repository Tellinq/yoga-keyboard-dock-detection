//! Control socket, so niri binds, the Plasma KWin script (plasma/kwin-script) or anything else
//! can show and hide the on-screen trackpad and keyboard:
//! `yoga-keyboard-dock-detection msg keyboard toggle normal`.
//!
//! The protocol is one line per connection: the command words, answered by one line that's
//! either `ok ...` or `error: ...`.

use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    os::unix::{
        fs::MetadataExt,
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    time::Duration,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Show,
    Hide,
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyboardMode {
    /// Floating, sized for one hand.
    Small,
    /// Floating, full layout.
    Normal,
    /// Across the top of the lower display, with the trackpad below (like the physical
    /// keyboard docked on the top half).
    FullTop,
    /// Across the bottom of the lower display, with windows above (like the physical keyboard
    /// docked on the bottom half).
    FullBottom,
}

impl KeyboardMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Normal => "normal",
            Self::FullTop => "full-top",
            Self::FullBottom => "full-bottom",
        }
    }

    pub fn is_full(self) -> bool {
        matches!(self, Self::FullTop | Self::FullBottom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Trackpad(Action),
    Keyboard(Action, KeyboardMode),
    Status,
}

pub const USAGE: &str = "commands: trackpad show|hide|toggle, \
     keyboard show|hide|toggle [small|normal|full-top|full-bottom], status";

pub fn parse(words: &[&str]) -> Result<Request, String> {
    let action = |word: &str| match word {
        "show" => Ok(Action::Show),
        "hide" => Ok(Action::Hide),
        "toggle" => Ok(Action::Toggle),
        other => Err(format!("unknown action '{other}'; {USAGE}")),
    };
    match words {
        ["status"] => Ok(Request::Status),
        ["trackpad", act] => Ok(Request::Trackpad(action(act)?)),
        ["keyboard", act] => Ok(Request::Keyboard(action(act)?, KeyboardMode::Normal)),
        ["keyboard", act, mode] => {
            let mode = match *mode {
                "small" => KeyboardMode::Small,
                "normal" => KeyboardMode::Normal,
                "full-top" => KeyboardMode::FullTop,
                "full-bottom" => KeyboardMode::FullBottom,
                other => return Err(format!("unknown keyboard mode '{other}'; {USAGE}")),
            };
            Ok(Request::Keyboard(action(act)?, mode))
        }
        _ => Err(USAGE.to_string()),
    }
}

pub fn socket_path() -> PathBuf {
    match env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir).join("yoga-keyboard-dock-detection.sock"),
        None => {
            let uid = std::fs::metadata("/proc/self").map_or(0, |meta| meta.uid());
            env::temp_dir().join(format!("yoga-keyboard-dock-detection-{uid}.sock"))
        }
    }
}

/// Binds the control socket, failing if another instance is already listening on it.
pub fn listen() -> io::Result<UnixListener> {
    let path = socket_path();
    if UnixStream::connect(&path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("another instance is running ({})", path.display()),
        ));
    }
    // A leftover socket from an instance that didn't exit cleanly.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Reads one request from a freshly accepted connection and writes the reply `handle` gives.
pub fn serve(stream: UnixStream, handle: impl FnOnce(&[&str]) -> Result<String, String>) {
    let result = (|| -> io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line)?;
        let words: Vec<&str> = line.split_whitespace().collect();
        let reply = match handle(&words) {
            Ok(message) if message.is_empty() => "ok\n".to_string(),
            Ok(message) => format!("ok {message}\n"),
            Err(message) => format!("error: {message}\n"),
        };
        (&stream).write_all(reply.as_bytes())
    })();
    if let Err(err) = result {
        eprintln!("control socket: {err}");
    }
}

/// Client side of `msg`: sends the command and returns the reply line.
pub fn send(words: &[String]) -> io::Result<String> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "couldn't reach the running instance at {}: {err}",
                path.display()
            ),
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    writeln!(stream, "{}", words.join(" "))?;
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply)?;
    Ok(reply.trim_end().to_string())
}
