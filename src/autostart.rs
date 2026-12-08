//! Start at logon through `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! (per user, no admin rights). Lantern is a GUI-subsystem exe, so no console
//! window appears at logon.

use anyhow::{Context, Result};
use std::ffi::c_void;
use std::path::Path;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY,
    RRF_RT_REG_SZ,
};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
/// Where Settings → Apps → Startup / Task Manager record "Disabled".
const APPROVED_KEY: PCWSTR =
    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");
const VALUE: PCWSTR = w!("Lantern");

pub fn command_line(exe: &Path, config: Option<&Path>) -> String {
    let mut s = format!("\"{}\" run", exe.display());
    if let Some(c) = config {
        s.push_str(&format!(" --config \"{}\"", c.display()));
    }
    s
}

/// Register this exe. Returns the command line written.
pub fn enable(config: Option<&Path>) -> Result<String> {
    let exe = std::env::current_exe().context("cannot find lantern.exe's own path")?;
    let cmd = command_line(&exe, config);
    let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer of the given byte size.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE,
            REG_SZ.0,
            Some(wide.as_ptr() as *const c_void),
            (wide.len() * 2) as u32,
        )
    }
    .ok()
    .context("cannot write the Run registry value")?;
    Ok(cmd)
}

/// Returns false if it wasn't registered.
pub fn disable() -> Result<bool> {
    // SAFETY: constant key/value names.
    let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE) };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    rc.ok().context("cannot delete the Run registry value")?;
    Ok(true)
}

/// The registered command line, if any.
pub fn current() -> Result<Option<String>> {
    let mut buf = vec![0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: buf/size describe a writable buffer.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    rc.ok().context("cannot read the Run registry value")?;
    let chars = (size as usize / 2).saturating_sub(1);
    Ok(Some(String::from_utf16_lossy(&buf[..chars])))
}

/// True if the user switched Lantern off under Startup apps.
pub fn disabled_in_settings() -> bool {
    let mut data = [0u8; 12];
    let mut size = data.len() as u32;
    // SAFETY: data/size describe a writable 12-byte buffer.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            APPROVED_KEY,
            VALUE,
            RRF_RT_REG_BINARY,
            None,
            Some(data.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
    };
    // First byte 2 = enabled, 3 = disabled.
    rc == ERROR_SUCCESS && size > 0 && data[0] & 1 == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_quotes_paths() {
        let exe = Path::new(r"C:\Program Files\Lantern\lantern.exe");
        assert_eq!(command_line(exe, None), r#""C:\Program Files\Lantern\lantern.exe" run"#);
        assert_eq!(
            command_line(exe, Some(Path::new(r"D:\cfg\my lantern.toml"))),
            r#""C:\Program Files\Lantern\lantern.exe" run --config "D:\cfg\my lantern.toml""#
        );
    }
}
