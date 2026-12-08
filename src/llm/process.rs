//! llama-server as a child process inside a Windows Job Object.
//!
//! * The job has `KILL_ON_JOB_CLOSE`: if Lantern exits or crashes, Windows
//!   closes the job handle and kills llama-server with it.
//! * The child starts suspended and is put in the job before its first
//!   instruction runs, so nothing it spawns can escape the job.
//! * Killing = `TerminateJobObject` (whole tree at once), then waiting for the
//!   process to be gone. VRAM is released when the process exits.

use crate::config::LlmConfig;
use crate::idle::{KillReport, ModelControl};
use anyhow::{bail, Context, Result};
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{
    OpenThread, ResumeThread, WaitForSingleObject, BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
    CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
};

/// An anonymous job object that kills its processes when its last handle closes.
pub struct JobObject(HANDLE);

// SAFETY: job handles may be used from any thread.
unsafe impl Send for JobObject {}
unsafe impl Sync for JobObject {}

impl JobObject {
    pub fn new() -> Result<Self> {
        // SAFETY: anonymous, non-inheritable job; `info` is fully initialised.
        unsafe {
            let h = CreateJobObjectW(None, PCWSTR::null()).context("CreateJobObjectW failed")?;
            let job = JobObject(h);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .context("SetInformationJobObject failed")?;
            Ok(job)
        }
    }

    pub fn assign(&self, process: HANDLE) -> Result<()> {
        // SAFETY: both handles are valid for the duration of the call.
        unsafe { AssignProcessToJobObject(self.0, process) }.context("AssignProcessToJobObject failed")
    }

    /// Kill every process in the job (the whole llama-server tree).
    pub fn terminate(&self) -> Result<()> {
        // SAFETY: valid job handle.
        unsafe { TerminateJobObject(self.0, 1) }.context("TerminateJobObject failed")
    }

    pub fn active_processes(&self) -> u32 {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: `info` is a correctly sized out buffer.
        let ok = unsafe {
            QueryInformationJobObject(
                Some(self.0),
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                None,
            )
        };
        if ok.is_ok() {
            info.ActiveProcesses
        } else {
            0
        }
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        // SAFETY: we own the handle. Closing it kills any remaining processes.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Resume the (single, suspended) main thread of a just-created process.
fn resume_process(pid: u32) -> Result<()> {
    // SAFETY: snapshot handle closed below; thread handles closed after use.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).context("thread snapshot failed")?;
        let mut te = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut resumed = 0;
        if Thread32First(snap, &mut te).is_ok() {
            loop {
                if te.th32OwnerProcessID == pid {
                    if let Ok(h) = OpenThread(THREAD_SUSPEND_RESUME, false, te.th32ThreadID) {
                        ResumeThread(h);
                        let _ = CloseHandle(h);
                        resumed += 1;
                    }
                }
                if Thread32Next(snap, &mut te).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        if resumed == 0 {
            bail!("could not find the main thread of pid {pid} to resume it");
        }
    }
    Ok(())
}

fn wait_for_exit(child: &Child, timeout: Duration) -> bool {
    let h = HANDLE(child.as_raw_handle());
    // SAFETY: the Child owns a valid process handle for this call.
    unsafe { WaitForSingleObject(h, timeout.as_millis() as u32) == WAIT_OBJECT_0 }
}

#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    #[error("the gate is closed")]
    Revoked,
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

struct SupState {
    allowed: bool,
    child: Option<Child>,
}

/// Owns the job object and (at most) one llama-server process.
pub struct ServerSupervisor {
    job: JobObject,
    state: Mutex<SupState>,
    program: PathBuf,
    args: Vec<String>,
    log_path: PathBuf,
    nvml: Option<(nvml_wrapper::Nvml, u32)>,
}

impl ServerSupervisor {
    pub fn new(cfg: &LlmConfig, log_path: PathBuf, gpu_index: u32) -> Result<Self> {
        Ok(Self {
            job: JobObject::new()?,
            state: Mutex::new(SupState {
                allowed: false,
                child: None,
            }),
            program: cfg.server_path.clone(),
            args: server_args(cfg),
            log_path,
            nvml: nvml_wrapper::Nvml::init().ok().map(|n| (n, gpu_index)),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SupState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Start llama-server if the gate allows it and it isn't already running.
    pub fn spawn(&self) -> Result<u32, SpawnError> {
        let mut st = self.lock();
        if !st.allowed {
            return Err(SpawnError::Revoked);
        }
        if let Some(c) = st.child.as_mut() {
            if matches!(c.try_wait(), Ok(None)) {
                return Ok(c.id());
            }
            st.child = None;
        }
        let child = self.spawn_in_job()?;
        let pid = child.id();
        info!(pid, program = %self.program.display(), "llama-server started (in job object)");
        st.child = Some(child);
        Ok(pid)
    }

    fn spawn_in_job(&self) -> Result<Child> {
        rotate_log(&self.log_path, 20 * 1024 * 1024);
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
            .with_context(|| format!("cannot open {}", self.log_path.display()))?;
        let log_err = log.try_clone()?;
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err))
            .creation_flags((CREATE_NO_WINDOW | CREATE_SUSPENDED | BELOW_NORMAL_PRIORITY_CLASS).0)
            .spawn()
            .with_context(|| format!("cannot start {}", self.program.display()))?;
        let assigned = self
            .job
            .assign(HANDLE(child.as_raw_handle()))
            .and_then(|_| resume_process(child.id()));
        if let Err(e) = assigned {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok(child)
    }

    pub fn is_alive(&self) -> bool {
        let mut st = self.lock();
        match st.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Exit status if the process has died on its own.
    pub fn exit_status(&self) -> Option<String> {
        let mut st = self.lock();
        let c = st.child.as_mut()?;
        match c.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            _ => None,
        }
    }

    /// Kill the tree (if any) without changing whether the gate allows starts.
    pub fn stop(&self) -> KillReport {
        let mut st = self.lock();
        self.kill_locked(&mut st)
    }

    fn vram_used_mib(&self) -> Option<u64> {
        let (nvml, idx) = self.nvml.as_ref()?;
        let m = nvml.device_by_index(*idx).ok()?.memory_info().ok()?;
        Some(m.total.saturating_sub(m.free) / (1024 * 1024))
    }

    fn kill_locked(&self, st: &mut SupState) -> KillReport {
        let Some(mut child) = st.child.take() else {
            return KillReport::default();
        };
        let start = Instant::now();
        let pid = child.id();
        let vram_before = self.vram_used_mib();
        if let Err(e) = self.job.terminate() {
            warn!("{e:#}; falling back to killing the process");
            let _ = child.kill();
        }
        let exited = wait_for_exit(&child, Duration::from_millis(1800));
        // Children of llama-server (if any) are in the job too.
        while self.job.active_processes() > 0 && start.elapsed() < Duration::from_millis(1900) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = child.try_wait();
        let elapsed = start.elapsed();
        if !exited || self.job.active_processes() > 0 {
            warn!(pid, "llama-server tree still alive after {} ms", elapsed.as_millis());
        }
        let vram_after = self.vram_used_mib();
        info!(
            pid,
            elapsed_ms = elapsed.as_millis() as u64,
            vram_before_mib = ?vram_before,
            vram_after_mib = ?vram_after,
            "llama-server tree terminated"
        );
        KillReport {
            was_running: true,
            elapsed,
        }
    }

    /// Last lines of llama-server's own log, for error messages.
    pub fn log_tail(&self, lines: usize) -> String {
        log_tail(&self.log_path, lines)
    }
}

impl ModelControl for ServerSupervisor {
    fn gate_opened(&self) {
        self.lock().allowed = true;
    }

    fn gate_closed(&self) -> KillReport {
        let mut st = self.lock();
        st.allowed = false;
        self.kill_locked(&mut st)
    }
}

/// `args` from the config, then model/host/port (which Lantern owns).
pub fn server_args(cfg: &LlmConfig) -> Vec<String> {
    let mut a = cfg.args.clone();
    a.push("-m".into());
    a.push(cfg.model_path.to_string_lossy().into_owned());
    a.push("--host".into());
    a.push(cfg.host.clone());
    a.push("--port".into());
    a.push(cfg.port.to_string());
    a
}

fn rotate_log(path: &Path, max_bytes: u64) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > max_bytes) {
        let old = path.with_extension("old.log");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(path, &old);
    }
}

fn log_tail(path: &Path, lines: usize) -> String {
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(4096)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// cmd.exe that starts ping.exe as a grandchild and lives ~30 s. The
    /// trailing `-m … --host … --port …` land in a `rem` comment.
    fn fake_server_cfg() -> LlmConfig {
        LlmConfig {
            server_path: PathBuf::from(r"C:\Windows\System32\cmd.exe"),
            args: ["/c", r"C:\Windows\System32\PING.EXE", "-n", "30", "127.0.0.1", ">nul", "&", "rem"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            ..LlmConfig::default()
        }
    }

    fn temp_log(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("lantern-test-{name}-{}.log", std::process::id()))
    }

    #[test]
    fn server_args_put_lantern_flags_last() {
        let a = server_args(&LlmConfig::default());
        let n = a.len();
        assert_eq!(&a[n - 4..], &["--host", "127.0.0.1", "--port", "8089"]);
        assert_eq!(a[0], "-ngl");
    }

    #[test]
    fn kills_whole_tree_within_two_seconds() {
        let sup = ServerSupervisor::new(&fake_server_cfg(), temp_log("tree"), 0).unwrap();
        assert!(matches!(sup.spawn(), Err(SpawnError::Revoked)), "gate starts closed");
        sup.gate_opened();
        sup.spawn().unwrap();
        // Wait for cmd.exe to start ping.exe.
        let t = Instant::now();
        while sup.job.active_processes() < 2 && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(sup.job.active_processes() >= 2, "cmd.exe + ping.exe in the job");
        assert!(sup.is_alive());

        let report = sup.gate_closed();
        eprintln!("tree kill took {:?}", report.elapsed);
        assert!(report.was_running);
        assert!(report.elapsed < Duration::from_secs(2), "took {:?}", report.elapsed);
        assert_eq!(sup.job.active_processes(), 0, "grandchild must die too");
        assert!(!sup.is_alive());
        assert!(matches!(sup.spawn(), Err(SpawnError::Revoked)));
        assert!(!sup.gate_closed().was_running, "second close is a no-op");
    }

    #[test]
    fn dropping_the_job_kills_the_child() {
        let job = JobObject::new().unwrap();
        let mut child = Command::new(r"C:\Windows\System32\ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .creation_flags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0)
            .spawn()
            .unwrap();
        job.assign(HANDLE(child.as_raw_handle())).unwrap();
        resume_process(child.id()).unwrap();
        drop(job); // what happens to the handle when Lantern crashes
        assert!(wait_for_exit(&child, Duration::from_secs(2)));
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn missing_binary_is_a_clean_error() {
        let cfg = LlmConfig {
            server_path: PathBuf::from(r"C:\definitely\not\llama-server.exe"),
            ..LlmConfig::default()
        };
        let sup = ServerSupervisor::new(&cfg, temp_log("missing"), 0).unwrap();
        sup.gate_opened();
        assert!(matches!(sup.spawn(), Err(SpawnError::Failed(_))));
        assert!(!sup.is_alive());
    }
}
