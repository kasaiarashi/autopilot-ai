//! Starts the worker in the background. It must outlive the shell or agent session that starts it, and it
//! must not keep that caller's output pipe open (the caller would wait for the worker to end).

use anyhow::Result;
use std::path::Path;

#[cfg(windows)]
pub fn start(program: &Path, arguments: &[&str], workdir: &Path) -> Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError};
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    let wide = |text: &std::ffi::OsStr| -> Vec<u16> { text.encode_wide().chain([0]).collect() };
    // Windows paths cannot hold quotes, and the arguments are fixed words, job ids and the home folder.
    // A backslash before the closing quote is doubled, so that it does not escape the quote.
    let quote = |text: &str| {
        let trailing = text.len() - text.trim_end_matches('\\').len();
        format!("\"{text}{}\"", "\\".repeat(trailing))
    };
    let line = std::iter::once(quote(&program.to_string_lossy()))
        .chain(arguments.iter().map(|a| quote(a)))
        .collect::<Vec<_>>()
        .join(" ");

    let create = |flags: u32| -> std::result::Result<u32, u32> {
        let application = wide(program.as_os_str());
        let mut command_line = wide(line.as_ref());
        let directory = wide(workdir.as_os_str());
        // SAFETY: both structures are plain data for which all zeros is valid; the strings end with 0 and
        // outlive the call; the handles that come back are closed once.
        unsafe {
            let mut startup: STARTUPINFOW = std::mem::zeroed();
            startup.cb = size_of::<STARTUPINFOW>() as u32;
            let mut process: PROCESS_INFORMATION = std::mem::zeroed();
            // bInheritHandles = 0: the worker gets none of the caller's pipes. Rust's Command cannot do this.
            let created = CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                flags,
                std::ptr::null(),
                directory.as_ptr(),
                &startup,
                &mut process,
            );
            if created == 0 {
                return Err(GetLastError());
            }
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
            Ok(process.dwProcessId)
        }
    };

    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    // Breaking away keeps the worker alive when the caller's job object is closed. Some jobs forbid it.
    let result = match create(flags | CREATE_BREAKAWAY_FROM_JOB) {
        Err(ERROR_ACCESS_DENIED) => create(flags),
        other => other,
    };
    result.map_err(|code| {
        anyhow::anyhow!(
            "cannot start the worker: {}",
            std::io::Error::from_raw_os_error(code as i32)
        )
    })
}

#[cfg(unix)]
pub fn start(program: &Path, arguments: &[&str], workdir: &Path) -> Result<u32> {
    use anyhow::Context;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut command = Command::new(program);
    command
        .args(arguments)
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is safe to call between fork and exec.
    unsafe {
        command.pre_exec(|| {
            // A new session: closing the caller's terminal or killing its process group does not reach the worker.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().context("cannot start the worker")?;
    Ok(child.id())
}
