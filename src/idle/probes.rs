//! Real presence probes on Windows: `GetLastInputInfo`, sysinfo process list,
//! Steam's RunningAppID, foreground-window geometry, NVML and free RAM.

use super::monitor::Probes;
use std::ffi::c_void;
use std::time::Duration;
use sysinfo::{MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, System};
use tracing::warn;
use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::RemoteDesktop::{
    WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW, WTS_CURRENT_SESSION,
    WTS_SESSIONSTATE_LOCK,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, GWL_STYLE,
    WS_CAPTION,
};

pub struct WinProbes {
    sys: System,
    nvml: Option<nvml_wrapper::Nvml>,
    gpu_index: u32,
    fullscreen_ignore: Vec<String>,
}

impl WinProbes {
    pub fn new(gpu_index: u32, fullscreen_ignore: &[String]) -> anyhow::Result<Self> {
        let sys = System::new().map_err(|e| anyhow::anyhow!("sysinfo init failed: {e:?}"))?;
        let nvml = match nvml_wrapper::Nvml::init() {
            Ok(n) => match n.device_by_index(gpu_index) {
                Ok(_) => Some(n),
                Err(e) => {
                    warn!("NVML: no GPU at index {gpu_index} ({e}); GPU-quiet check disabled");
                    None
                }
            },
            Err(e) => {
                warn!("NVML unavailable ({e}); GPU-quiet check disabled");
                None
            }
        };
        Ok(Self {
            sys,
            nvml,
            gpu_index,
            fullscreen_ignore: fullscreen_ignore
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect(),
        })
    }

    /// Used memory on the watched GPU in MiB (for kill logs).
    pub fn gpu_memory_used_mib(&self) -> Option<u64> {
        let m = self
            .nvml
            .as_ref()?
            .device_by_index(self.gpu_index)
            .ok()?
            .memory_info()
            .ok()?;
        Some(m.total.saturating_sub(m.free) / (1024 * 1024))
    }
}

impl Probes for WinProbes {
    fn idle_for(&mut self) -> Duration {
        idle_for()
    }

    fn session_locked(&mut self) -> bool {
        session_locked()
    }

    fn blocked_process(&mut self, blocked: &[String]) -> Option<String> {
        if blocked.is_empty() {
            return None;
        }
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        self.sys.processes().values().find_map(|p| {
            let name = p.name().to_string_lossy().to_ascii_lowercase();
            blocked.contains(&name).then_some(name)
        })
    }

    fn steam_game(&mut self) -> Option<u32> {
        steam_running_app_id()
    }

    fn fullscreen_app(&mut self) -> Option<String> {
        fullscreen_app(&self.fullscreen_ignore)
    }

    fn gpu_utilization(&mut self) -> Option<u32> {
        let dev = self.nvml.as_ref()?.device_by_index(self.gpu_index).ok()?;
        dev.utilization_rates().ok().map(|u| u.gpu)
    }

    fn free_ram_bytes(&mut self) -> Option<u64> {
        self.sys
            .refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        Some(self.sys.available_memory())
    }

    fn gpu_available(&self) -> bool {
        self.nvml.is_some()
    }
}

/// Time since the last keyboard/mouse input in this session. On failure
/// returns zero, i.e. "you are here" (fail safe).
pub fn idle_for() -> Duration {
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: lii is a valid, correctly sized LASTINPUTINFO.
    let ok = unsafe { GetLastInputInfo(&mut lii) }.as_bool();
    if !ok {
        return Duration::ZERO;
    }
    // Both are GetTickCount values; wrapping_sub handles the 49.7-day wrap.
    let now = unsafe { GetTickCount() };
    Duration::from_millis(u64::from(now.wrapping_sub(lii.dwTime)))
}

/// True while the workstation is locked (Win+L).
pub fn session_locked() -> bool {
    let mut buf = windows::core::PWSTR::null();
    let mut bytes = 0u32;
    // SAFETY: WTS allocates `buf`; we read it only if the size fits and free it.
    unsafe {
        if WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut buf, &mut bytes)
            .is_err()
            || buf.is_null()
        {
            return false;
        }
        let mut locked = false;
        if bytes as usize >= std::mem::size_of::<WTSINFOEXW>() {
            let info = &*(buf.0 as *const WTSINFOEXW);
            if info.Level == 1 {
                locked = info.Data.WTSInfoExLevel1.SessionFlags == WTS_SESSIONSTATE_LOCK as i32;
            }
        }
        WTSFreeMemory(buf.0 as *mut c_void);
        locked
    }
}

/// Steam writes the running game's app id here (0 when no game runs).
pub fn steam_running_app_id() -> Option<u32> {
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: data/size describe a valid 4-byte buffer for a REG_DWORD.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Valve\\Steam"),
            w!("RunningAppID"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    };
    (rc == ERROR_SUCCESS && data != 0).then_some(data)
}

/// The foreground app if it covers its whole monitor without a title bar
/// (borderless or exclusive fullscreen), or D3D exclusive / presentation mode.
pub fn fullscreen_app(ignore: &[String]) -> Option<String> {
    // SAFETY: plain Win32 queries on the current foreground window.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let class = window_class(hwnd);
        if matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return None; // the desktop / taskbar
        }
        let exe = window_process_name(hwnd).unwrap_or_else(|| class.clone());
        let exe_lc = exe.to_ascii_lowercase();
        if exe_lc.ends_with(".scr") || ignore.contains(&exe_lc) {
            return None;
        }

        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                let m = mi.rcMonitor;
                let covers = rect.left <= m.left
                    && rect.top <= m.top
                    && rect.right >= m.right
                    && rect.bottom >= m.bottom;
                // A maximized window with an auto-hidden taskbar also covers
                // the monitor; real fullscreen windows have no caption.
                let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                let captioned = style & WS_CAPTION.0 == WS_CAPTION.0;
                if covers && !captioned {
                    return Some(exe);
                }
            }
        }
        match SHQueryUserNotificationState() {
            Ok(s) if s == QUNS_RUNNING_D3D_FULL_SCREEN => Some(format!("{exe} (exclusive fullscreen)")),
            Ok(s) if s == QUNS_PRESENTATION_MODE => Some("presentation mode".into()),
            _ => None,
        }
    }
}

unsafe fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: caller passes a window handle; buf is writable.
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe fn window_process_name(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: pid is a valid out pointer; the process handle is closed below.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/']).next().map(str::to_string)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These run against the real machine; they only check the calls work.
    #[test]
    fn real_probes_do_not_fail() {
        let d = idle_for();
        assert!(d < Duration::from_secs(60 * 60 * 24 * 50));
        let _ = session_locked();
        let _ = steam_running_app_id();
        let _ = fullscreen_app(&[]);
        let mut p = WinProbes::new(0, &[]).unwrap();
        assert!(p.free_ram_bytes().unwrap() > 0);
        // A process that surely runs: the test binary's own host is not
        // predictable, but the System process is.
        let found = p.blocked_process(&["system".to_string(), "explorer.exe".to_string()]);
        assert!(found.is_some(), "expected System or explorer.exe in the process list");
    }
}
