//! Logging on Windows, where `lan-mousew.exe` (see `cargo xtask bundle-windows`)
//! is not a console application: it is started without a console and without
//! standard handles.

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::IntoRawHandle},
    panic,
    path::Path,
};

use env_logger::{Builder, Env, Target};
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{FILE_SHARE_READ, FILE_TYPE_UNKNOWN, GetFileType},
    System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    },
};

use crate::config;

/// Logs to stderr if there is one, which includes the console of the parent
/// process, and to a file in the log directory otherwise.
pub fn init(env: Env) {
    attach_parent_console();

    let mut builder = Builder::from_env(env);
    if !has_stderr() {
        if let Some(file) = open_log_file() {
            builder.target(Target::Pipe(Box::new(file)));
            // the default hook prints to stderr
            panic::set_hook(Box::new(|info| log::error!("{info}")));
        }
    }
    builder.init();
}

/// Whether anything written to stderr ends up somewhere.
pub(crate) fn has_stderr() -> bool {
    std_handle(STD_ERROR_HANDLE).is_some()
}

fn std_handle(id: STD_HANDLE) -> Option<HANDLE> {
    let handle = unsafe { GetStdHandle(id) }.ok()?;
    let usable = !handle.is_invalid() && unsafe { GetFileType(handle) } != FILE_TYPE_UNKNOWN;
    usable.then_some(handle)
}

/// Uses the console of the parent process, if it has one, for all standard
/// handles that are not redirected.
fn attach_parent_console() {
    let ids = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
    let redirected = ids.map(std_handle);
    // fails if there is no such console or if we already have one
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_err() {
        return;
    }
    for (id, redirected) in ids.into_iter().zip(redirected) {
        let handle = redirected.or_else(|| {
            let name = if id == STD_INPUT_HANDLE {
                "CONIN$"
            } else {
                "CONOUT$"
            };
            let console = OpenOptions::new().read(true).write(true).open(name).ok()?;
            Some(HANDLE(console.into_raw_handle()))
        });
        if let Some(handle) = handle {
            let _ = unsafe { SetStdHandle(id, handle) };
        }
    }
}

fn open_log_file() -> Option<File> {
    // one-shot commands do not have a log file
    let name = config::log_name()?;
    let dir = config::default_path().ok()?.join("logs");
    // there is nowhere to report an error to
    create_log(&dir, name).ok()
}

/// Creates `<name>.log`, keeping the log of the previous run as `<name>.old.log`.
///
/// Others can only read the file while it is open, so both steps fail instead
/// of touching the log of an instance that is still running.
fn create_log(dir: &Path, name: &str) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{name}.log"));
    let _ = fs::rename(&path, dir.join(format!("{name}.old.log")));
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, io::Write};

    #[test]
    fn log_is_rotated_unless_in_use() {
        let dir = env::temp_dir().join(format!("lan-mouse-log-test-{}", std::process::id()));
        let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();

        let mut first = create_log(&dir, "test").unwrap();
        first.write_all(b"first").unwrap();
        assert!(create_log(&dir, "test").is_err());
        assert_eq!(read("test.log"), "first");
        assert!(!dir.join("test.old.log").exists());

        drop(first);
        let mut second = create_log(&dir, "test").unwrap();
        second.write_all(b"second").unwrap();
        assert_eq!(read("test.old.log"), "first");
        assert_eq!(read("test.log"), "second");

        drop(second);
        fs::remove_dir_all(&dir).unwrap();
    }
}
