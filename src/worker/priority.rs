//! Low priority for everything that the worker starts, so that the desktop stays usable while agents build
//! and render: below-normal CPU priority and, on Windows, the idle GPU scheduling class. New processes
//! appear all the time, so it is applied again and again.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// How often new processes are looked for.
const EVERY: Duration = Duration::from_secs(5);
const STEP: Duration = Duration::from_millis(100);

/// The word in a job's priority file.
pub const LOW: &str = "low";
pub const NORMAL: &str = "normal";

pub const SUPPORTED: bool = cfg!(windows);

/// True when the processes are to run low now: the job's file says so, else the setting.
pub fn wanted(file: &Path, setting: bool) -> bool {
    match std::fs::read_to_string(file) {
        Ok(text) => text.trim() == LOW,
        Err(_) => setting,
    }
}

/// Watches the worker's processes until it is dropped.
pub struct Watcher {
    end: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    pub fn start(file: std::path::PathBuf, setting: bool) -> Self {
        let end = Arc::new(AtomicBool::new(false));
        let stop = end.clone();
        let thread = thread::spawn(move || {
            let mut known = Default::default();
            let mut lowered = false;
            let mut waited = EVERY;
            while !stop.load(Ordering::Relaxed) {
                let low = wanted(&file, setting);
                // At once when the choice changes, else every few seconds.
                if low != lowered || (low && waited >= EVERY) {
                    apply(&mut known, low);
                    lowered = low;
                    waited = Duration::ZERO;
                }
                thread::sleep(STEP);
                waited += STEP;
            }
        });
        Self {
            end,
            thread: Some(thread),
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.end.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(not(windows))]
fn apply(_known: &mut std::collections::HashSet<u32>, _low: bool) {}

#[cfg(windows)]
fn apply(known: &mut std::collections::HashSet<u32>, low: bool) {
    for id in descendants(known, std::process::id()) {
        windows::set(id, low);
    }
}

/// Every process that this one started, directly or not. A process that was seen once stays known, so its
/// children are found after it ends.
#[cfg(windows)]
fn descendants(known: &mut std::collections::HashSet<u32>, root: u32) -> Vec<u32> {
    let processes = windows::processes();
    let alive: std::collections::HashSet<u32> = processes.iter().map(|(id, _)| *id).collect();
    let mut found = std::collections::HashSet::new();
    loop {
        let before = found.len();
        for (id, parent) in &processes {
            if *id != root && (*parent == root || found.contains(parent) || known.contains(parent))
            {
                found.insert(*id);
            }
        }
        if found.len() == before {
            break;
        }
    }
    found.extend(known.intersection(&alive).copied());
    known.extend(found.iter().copied());
    found.into_iter().collect()
}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetPriorityClass, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
        OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_SET_INFORMATION, SetPriorityClass,
    };

    // D3DKMT_SCHEDULINGPRIORITYCLASS
    const GPU_IDLE: i32 = 0;
    const GPU_NORMAL: i32 = 2;

    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn D3DKMTSetProcessSchedulingPriorityClass(process: HANDLE, class: i32) -> i32;
    }

    /// Each running process with its parent.
    pub fn processes() -> Vec<(u32, u32)> {
        let mut all = Vec::new();
        // SAFETY: the entry is plain data with its size set, and the snapshot handle is closed once.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return all;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                all.push((entry.th32ProcessID, entry.th32ParentProcessID));
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        all
    }

    /// Lowers or restores one process. A process that ended or refuses is left as it is.
    pub fn set(id: u32, low: bool) {
        // SAFETY: the handle is checked, used for the calls it was opened for and closed once.
        unsafe {
            let handle = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_INFORMATION, 0, id);
            if handle.is_null() {
                return;
            }
            // A process that chose to be idle stays idle while the others are lowered.
            if !(low && GetPriorityClass(handle) == IDLE_PRIORITY_CLASS) {
                let class = if low {
                    BELOW_NORMAL_PRIORITY_CLASS
                } else {
                    NORMAL_PRIORITY_CLASS
                };
                SetPriorityClass(handle, class);
            }
            let gpu = if low { GPU_IDLE } else { GPU_NORMAL };
            D3DKMTSetProcessSchedulingPriorityClass(handle, gpu);
            CloseHandle(handle);
        }
    }
}
