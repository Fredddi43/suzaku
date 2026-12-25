//! Ask the system to choose an application for a single original file.
//! Called on a worker because the picker may stay open indefinitely.

use std::{io, path::Path};

pub fn choose_app(path: &Path) -> io::Result<()> {
    if !path.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    choose(path)
}

#[cfg(windows)]
fn choose(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        UI::Shell::{OAIF_EXEC, OPENASINFO, SHOpenWithDialog},
    };
    let file: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let info = OPENASINFO {
        pcszFile: file.as_ptr(),
        pcszClass: std::ptr::null(),
        oaifInFlags: OAIF_EXEC,
    };
    // SAFETY: this dedicated worker owns its COM apartment. The file buffer
    // and OPENASINFO remain live for the entirety of the synchronous call.
    let result = unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        if hr < 0 {
            return Err(io::Error::other(format!(
                "COM initialization failed ({hr:#x})"
            )));
        }
        let result = SHOpenWithDialog(std::ptr::null_mut(), &info);
        CoUninitialize();
        result
    };
    // HRESULT_FROM_WIN32(ERROR_CANCELLED) is the user's dismissal.
    if result < 0 && result as u32 != 0x800704c7 {
        return Err(io::Error::other(format!("Windows error {result:#x}")));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn choose(path: &Path) -> io::Result<()> {
    use std::process::Command;
    // Keep both paths out of the AppleScript. The picker returns the selected
    // bundle, and Launch Services gets the file as a separate argument.
    let result = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            r#"try
            set chosenApp to choose application with prompt "Open in…" as alias
            return POSIX path of chosenApp
        on error number -128
            return ""
        end try"#,
        ])
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other("Application chooser unavailable"));
    }
    let app = String::from_utf8(result.stdout).map_err(io::Error::other)?;
    let app = app.trim_end_matches(['\n', '\r']);
    if app.is_empty() {
        return Ok(());
    }
    if !Command::new("/usr/bin/open")
        .args(["-a", app, "--"])
        .arg(path)
        .status()?
        .success()
    {
        return Err(io::Error::other(
            "The selected application could not open the file",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn choose(path: &Path) -> io::Result<()> {
    use std::{collections::HashMap, sync::OnceLock};
    use zbus::{Connection, Fd, OwnedObjectPath, Variant};
    // Portals dismiss requests when the caller disconnects, so keep the
    // session bus connection alive after OpenFile returns its request handle.
    static BUS: OnceLock<Connection> = OnceLock::new();
    let file = std::fs::File::open(path)?;
    zbus::block_on(async {
        let bus = match BUS.get() {
            Some(conn) => conn,
            None => {
                let conn = Connection::session().await.map_err(io::Error::other)?;
                BUS.get_or_init(|| conn)
            }
        };
        let options = HashMap::from([("ask", Variant::Bool(true))]);
        let reply = bus
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.portal.OpenURI"),
                "OpenFile",
                &("", Fd::from(&file), options),
            )
            .await
            .map_err(io::Error::other)?;
        let _: OwnedObjectPath = reply.body().deserialize().map_err(io::Error::other)?;
        Ok(())
    })
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn choose(_: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_app_rejects_missing_and_directory_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist.png");
        assert_eq!(
            choose_app(&missing).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            choose_app(dir.path()).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
