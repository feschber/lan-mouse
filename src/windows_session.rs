use crate::{
    config::{CONFIG_FILE_NAME, Config},
    service::Service,
};
use std::{
    error::Error,
    ffi::OsString,
    fs, io,
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        System::Com::CoTaskMemFree,
        UI::{
            Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
            WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW},
        },
    },
    core::{HSTRING, w},
};

/// Start the receiver in the current interactive Windows session.
pub async fn run() -> Result<(), Box<dyn Error>> {
    if std::env::args_os().len() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the session receiver takes no arguments",
        )
        .into());
    }
    let dir = settings_dir()?;
    let Some(_lock) = try_lock_session(&dir)? else {
        return Ok(());
    };
    let path = dir.join(CONFIG_FILE_NAME);
    reject_reparse_point(&path)?;
    let config = Config::fixed_pairing(&dir, &fs::read_to_string(path)?)?;
    match reject_reparse_point(config.cert_path()) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {} // First start creates the identity here.
        Err(e) => return Err(e.into()),
    }
    Service::new(config).await?.run().await?;
    Ok(())
}

/// Hold the lock across certificate generation and the full receiver lifetime.
fn try_lock_session(dir: &Path) -> io::Result<Option<fs::File>> {
    let path = dir.join("session.lock");
    match fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path)
    {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.raw_os_error() == Some(32) => Ok(None), // ERROR_SHARING_VIOLATION
        Err(error) => Err(error),
    }
}

/// The installer provisions these directories with administrator-owned ACLs.
fn settings_dir() -> io::Result<PathBuf> {
    // SAFETY: the shell returns a NUL-terminated allocation owned by the caller.
    let program_files = unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)
            .map_err(io::Error::other)?;
        let owned = OsString::from_wide(path.as_wide());
        CoTaskMemFree(Some(path.0.cast()));
        PathBuf::from(owned)
    };
    let root = program_files.join("Lan Mouse Session");
    let exe = root.join("lan-mouse-session.exe");
    let private = root.join("private");
    for path in [&root, &exe, &private] {
        reject_reparse_point(path)?;
    }
    if fs::canonicalize(exe)? != fs::canonicalize(std::env::current_exe()?)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "start the installed receiver",
        ));
    }
    Ok(private)
}

fn reject_reparse_point(path: &Path) -> io::Result<()> {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    if fs::symlink_metadata(path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "linked receiver files are not allowed",
        ));
    }
    Ok(())
}

/// The session application has no console. Startup failures must remain visible.
pub fn show_start_error(message: &str) {
    unsafe {
        let _ = MessageBoxW(
            None,
            &HSTRING::from(message),
            w!("Lan Mouse"),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_launch_can_acquire_the_lock_after_the_session_exits() {
        let dir = tempfile::tempdir().unwrap();
        let guard = try_lock_session(dir.path()).unwrap().unwrap();
        assert!(try_lock_session(dir.path()).unwrap().is_none());
        drop(guard);
        assert!(try_lock_session(dir.path()).unwrap().is_some());
    }
}
