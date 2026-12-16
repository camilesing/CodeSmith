//! The desktop log: every bridge diagnostic line, on stderr and in a file.
//!
//! The bridge's diagnostics were `eprintln!` only. In the dev stack that is
//! the `codesmith ui` terminal, but an installed app has no terminal, and a
//! desktop defect reported after the fact ("adding a workspace errored")
//! left no file to read — the backend's `codesmith.log` beside it knows
//! nothing about the bridge. `dlog!` writes each line to stderr exactly as
//! `eprintln!` did and appends it to `<codesmith home>/logs/desktop.log`
//! (`CODESMITH_HOME` moves both logs), in the backend log's
//! `<pid> <RFC 3339 UTC time>` shape so the two files correlate:
//! `grep '^<pid> ' ~/.codesmith/logs/desktop.log`.
//!
//! `CODESMITH_FILE_LOG` turns this file off like the backend's, same
//! spellings; a value outside both families is said once on stderr and the
//! bridge runs on stderr alone — logging never takes the shell down.
//!
//! Known limitations:
//! - no rotation and no level knob: the bridge logs at startup and on
//!   failure, not per request, so the file grows with defects, not traffic;
//! - the file is opened on the first line and kept for the process's life;
//! - only `dlog!` lines are recorded — panics, Tauri/webview warnings and the
//!   backend child's inherited stderr stay terminal-only (the backend keeps
//!   its own `codesmith.log`);
//! - tests never touch the file (the harness would otherwise append to the
//!   user's real log).

use std::fmt::Arguments;

/// `eprintln!` that also lands in the desktop log (see the module doc).
macro_rules! dlog {
    ($($arg:tt)*) => {
        $crate::host::log::line(format_args!($($arg)*))
    };
}
pub(crate) use dlog;

/// One diagnostic line: stderr now, the log file when one is open.
pub fn line(args: Arguments<'_>) {
    let text = args.to_string();
    eprintln!("{text}");
    #[cfg(not(test))]
    append(&text);
}

#[cfg(not(test))]
mod sink {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write as _};
    use std::sync::{Mutex, OnceLock};

    /// The log file's name under `<codesmith home>/logs/`.
    const LOG_FILE: &str = "desktop.log";

    /// The process-wide sink, opened on the first line.
    struct Sink {
        file: Option<File>,
        /// Whether a write failure has been said on stderr (said once).
        reported: bool,
    }

    static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();

    pub(super) fn append(text: &str) {
        let sink = SINK.get_or_init(|| {
            Mutex::new(Sink {
                file: open(),
                reported: false,
            })
        });
        let Ok(mut sink) = sink.lock() else {
            return;
        };
        let Some(file) = sink.file.as_mut() else {
            return;
        };
        let stamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        if let Err(err) = writeln!(file, "{} {stamp} {text}", std::process::id()) {
            if !sink.reported {
                sink.reported = true;
                eprintln!("codesmith desktop: log file write failed, stderr only from here: {err}");
            }
        }
    }

    /// Open `<codesmith home>/logs/desktop.log` for append (owner-only on
    /// Unix, like the backend's log); `None` after saying why once.
    fn open() -> Option<File> {
        match open_inner() {
            Ok(file) => file,
            Err(err) => {
                eprintln!("codesmith desktop: log file unavailable, stderr only from here: {err}");
                None
            }
        }
    }

    fn open_inner() -> io::Result<Option<File>> {
        if !enabled()? {
            return Ok(None);
        }
        let dir = codesmith_config::codesmith_home()
            .map_err(io::Error::other)?
            .join("logs");
        std::fs::create_dir_all(&dir)?;
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Ok(Some(options.open(dir.join(LOG_FILE))?))
    }

    /// `CODESMITH_FILE_LOG`, the backend file log's switch, same spellings.
    fn enabled() -> io::Result<bool> {
        let Some(raw) = codesmith_config::codesmith_env("FILE_LOG") else {
            return Ok(true);
        };
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(true);
        }
        match raw.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" | "enabled" => Ok(true),
            "0" | "false" | "no" | "off" | "disabled" => Ok(false),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "CODESMITH_FILE_LOG='{raw}' is not a boolean (set it to off to turn the file log off)"
                ),
            )),
        }
    }
}

#[cfg(not(test))]
use sink::append;
