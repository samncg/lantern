//! Small Win32 helpers: console attachment for CLI subcommands, the
//! single-instance mutex, message boxes, autostart and power requests.

use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::{AsRawHandle, IntoRawHandle};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Console::{
    AllocConsole, AttachConsole, FreeConsole, GetConsoleMode, GetStdHandle, SetConsoleMode, SetStdHandle,
    ATTACH_PARENT_PROCESS, CONSOLE_MODE, ENABLE_ECHO_INPUT, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE,
};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Power::{PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentThread, SetThreadPriority, POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT,
    REASON_CONTEXT_0, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_ICONINFORMATION, MB_OK};

fn std_handle_valid(which: STD_HANDLE) -> bool {
    // SAFETY: GetStdHandle has no preconditions.
    unsafe { GetStdHandle(which) }.is_ok_and(|h| !h.is_invalid() && !h.0.is_null())
}

/// The binary uses the Windows GUI subsystem (no console window at logon).
/// For CLI subcommands, reuse redirected handles if any, else attach to the
/// terminal we were started from. Returns true if output is visible somewhere.
pub fn attach_console() -> bool {
    if std_handle_valid(STD_OUTPUT_HANDLE) {
        return true;
    }
    // SAFETY: plain console API calls.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return false;
        }
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if !std_handle_valid(which) {
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
                    let h = HANDLE(f.into_raw_handle());
                    let _ = SetStdHandle(which, h);
                }
            }
        }
    }
    // The shell printed its prompt before we started writing; start clean.
    println!();
    true
}

fn stdin_is_redirected() -> bool {
    // SAFETY: plain console queries.
    unsafe {
        match GetStdHandle(STD_INPUT_HANDLE) {
            Ok(h) if !h.is_invalid() && !h.0.is_null() => {
                let mut mode = CONSOLE_MODE::default();
                GetConsoleMode(h, &mut mode).is_err()
            }
            _ => false,
        }
    }
}

/// A console window of our own for interactive input. (A terminal we
/// attached to would compete with its shell for keystrokes.)
pub struct OwnConsole {
    out: std::fs::File,
    input: std::fs::File,
}

impl OwnConsole {
    pub fn open(title_line: &str) -> Result<Self> {
        // SAFETY: detach from any parent console, then create our own.
        unsafe {
            let _ = FreeConsole();
            AllocConsole().context("cannot open a console window")?;
        }
        let out = std::fs::OpenOptions::new().write(true).open("CONOUT$")?;
        let input = std::fs::OpenOptions::new().read(true).write(true).open("CONIN$")?;
        let mut c = Self { out, input };
        c.say(title_line);
        Ok(c)
    }

    pub fn say(&mut self, text: &str) {
        let _ = writeln!(self.out, "{text}");
    }

    /// Read one line with echo off.
    pub fn read_hidden(&mut self, prompt: &str) -> Result<String> {
        let h = HANDLE(self.input.as_raw_handle());
        let mut mode = CONSOLE_MODE::default();
        // SAFETY: h is our console input handle.
        unsafe {
            GetConsoleMode(h, &mut mode).context("GetConsoleMode")?;
            SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT).context("SetConsoleMode")?;
        }
        let _ = write!(self.out, "{prompt}");
        let mut line = String::new();
        let r = BufReader::new(&self.input).read_line(&mut line);
        // SAFETY: restore the previous mode.
        unsafe {
            let _ = SetConsoleMode(h, mode);
        }
        let _ = writeln!(self.out);
        r.context("cannot read from the console")?;
        Ok(line.trim().to_string())
    }

    pub fn pause(&mut self, text: &str) {
        let _ = write!(self.out, "{text}");
        let mut line = String::new();
        let _ = BufReader::new(&self.input).read_line(&mut line);
    }
}

/// Read a secret: from a pipe if stdin is redirected, else in a console
/// window of our own with echo off. Returns (secret, console to report in).
pub fn read_secret(what: &str) -> Result<(String, Option<OwnConsole>)> {
    if stdin_is_redirected() {
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        return Ok((s.trim().to_string(), None));
    }
    let mut c = OwnConsole::open("Lantern - store a secret in Windows Credential Manager")?;
    let secret = c.read_hidden(&format!("Paste the {what} and press Enter (input is hidden): "))?;
    Ok((secret, Some(c)))
}

/// True if this is the only running Lantern in this logon session.
pub fn acquire_single_instance() -> Result<bool> {
    // SAFETY: named mutex; the handle is intentionally kept open for the
    // process lifetime (the OS closes it on exit).
    unsafe {
        let _handle = CreateMutexW(None, false, w!("Local\\Lantern.SingleInstance"))
            .context("CreateMutexW failed")?;
        Ok(GetLastError() != ERROR_ALREADY_EXISTS)
    }
}

pub fn message_box(text: &str, error: bool) {
    let flags = MB_OK | if error { MB_ICONERROR } else { MB_ICONINFORMATION };
    // SAFETY: both strings outlive the call.
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("Lantern"), flags);
    }
}

pub fn open_in_notepad(path: &std::path::Path) {
    let _ = std::process::Command::new("notepad.exe").arg(path).spawn();
}

pub fn open_folder(path: &std::path::Path) {
    let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
}

/// The idle monitor runs above normal priority so a CPU-saturating
/// llama-server can't delay the kill path.
pub fn raise_current_thread_priority() {
    // SAFETY: pseudo-handle for the current thread.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

/// Keeps Windows from sleeping while alive (`PowerRequestSystemRequired`).
/// The display may still turn off.
pub struct PowerRequest {
    handle: HANDLE,
    _reason: Vec<u16>,
}

// SAFETY: power request handles are not thread-affine.
unsafe impl Send for PowerRequest {}

impl PowerRequest {
    pub fn system_required(reason: &str) -> Option<Self> {
        let mut wide: Vec<u16> = reason.encode_utf16().chain(std::iter::once(0)).collect();
        let ctx = REASON_CONTEXT {
            Version: 0, // POWER_REQUEST_CONTEXT_VERSION
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: windows::core::PWSTR(wide.as_mut_ptr()),
            },
        };
        // SAFETY: ctx and the string it points to are valid during the call;
        // the string is also kept alive for the request's lifetime.
        unsafe {
            let handle = PowerCreateRequest(&ctx).ok()?;
            if PowerSetRequest(handle, PowerRequestSystemRequired).is_err() {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self {
                handle,
                _reason: wide,
            })
        }
    }
}

impl Drop for PowerRequest {
    fn drop(&mut self) {
        // SAFETY: we own the handle.
        unsafe {
            let _ = PowerClearRequest(self.handle, PowerRequestSystemRequired);
            let _ = CloseHandle(self.handle);
        }
    }
}
