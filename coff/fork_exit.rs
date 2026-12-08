//! Link worker startup and process exit.

/// Hides Windows kernel teardown latency (~1.0-1.7 s when releasing multi-GB
/// private heaps and mapped views) by spawning a worker child that signals an
/// anonymous pipe once all outputs are flushed/published and standard handles
/// are closed, allowing the parent to exit immediately while the OS reclaims the
/// worker in the background. Mirrors Linux mold's `fork_child()` design.
#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const DONE_PIPE_ENV: &str = "MOLD_LINK_DONE_PIPE";
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    #[repr(C)]
    struct SecurityAttributes {
        length: u32,
        security_descriptor: *mut c_void,
        inherit_handle: i32,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count_chars: u32,
        y_count_chars: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        cb_reserved2: u16,
        reserved2: *mut u8,
        std_input: *mut c_void,
        std_output: *mut c_void,
        std_error: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        process: *mut c_void,
        thread: *mut c_void,
        process_id: u32,
        thread_id: u32,
    }

    unsafe extern "system" {
        fn CreatePipe(
            read_pipe: *mut *mut c_void,
            write_pipe: *mut *mut c_void,
            pipe_attrs: *const SecurityAttributes,
            size: u32,
        ) -> i32;
        fn SetHandleInformation(obj: *mut c_void, mask: u32, flags: u32) -> i32;
        fn SetEnvironmentVariableW(name: *const u16, value: *const u16) -> i32;
        fn GetModuleFileNameW(module: *mut c_void, filename: *mut u16, size: u32) -> u32;
        fn GetCommandLineW() -> *const u16;
        fn CreateProcessW(
            application_name: *const u16,
            command_line: *mut u16,
            process_attrs: *const c_void,
            thread_attrs: *const c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *const c_void,
            current_directory: *const u16,
            startup_info: *const StartupInfoW,
            process_info: *mut ProcessInformation,
        ) -> i32;
        fn ReadFile(
            file: *mut c_void,
            buffer: *mut c_void,
            to_read: u32,
            bytes_read: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn WriteFile(
            file: *mut c_void,
            buffer: *const c_void,
            to_write: u32,
            bytes_written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn GetStdHandle(std_handle: u32) -> *mut c_void;
        fn SetStdHandle(std_handle: u32, handle: *mut c_void) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    fn wide_str(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(crate) fn spawn_daemon(
        pipe: &std::ffi::OsStr,
    ) -> std::io::Result<std::os::windows::io::OwnedHandle> {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::{FromRawHandle, OwnedHandle};

        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe = std::env::current_exe()?;
        let app: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
        let mut line = std::ffi::OsString::from("\"");
        line.push(exe);
        line.push("\" --daemon \"--daemon-pipe=");
        line.push(pipe);
        line.push("\"");
        let mut line: Vec<_> = line.encode_wide().chain([0]).collect();
        // SAFETY: Zero is valid for all fields of these Win32 structures.
        let mut startup: StartupInfoW = unsafe { std::mem::zeroed() };
        let mut process: ProcessInformation = unsafe { std::mem::zeroed() };
        startup.cb = size_of::<StartupInfoW>() as u32;
        // SAFETY: Both strings are NUL-terminated, the command line is mutable,
        // and the structures stay live through the call. No handle is inherited.
        let ok = unsafe {
            CreateProcessW(
                app.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                0,
                DETACHED_PROCESS | CREATE_NO_WINDOW,
                null(),
                null(),
                &startup,
                &mut process,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: A successful CreateProcessW transfers both handles.
        unsafe {
            CloseHandle(process.thread);
            Ok(OwnedHandle::from_raw_handle(process.process))
        }
    }

    fn should_fork() -> bool {
        if std::env::var_os("MOLD_NO_FORK").is_some() || std::env::var_os(DONE_PIPE_ENV).is_some() {
            return false;
        }
        if std::env::var_os("MOLD_FORK").is_some() {
            return true;
        }
        let mut arg_count = 0usize;
        for arg in std::env::args_os().skip(1) {
            arg_count += 1;
            if arg_count >= 256 {
                return true;
            }
            if let Some(path) = arg.to_str().and_then(|s| s.strip_prefix('@'))
                && std::fs::metadata(path).is_ok_and(|m| m.len() >= 2 * 1024)
            {
                return true;
            }
        }
        false
    }

    fn current_exe_wide() -> Option<Vec<u16>> {
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: `buf` is valid for `buf.len()` wide chars.
            let len = unsafe { GetModuleFileNameW(null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
            if len == 0 {
                return None;
            }
            if (len as usize) < buf.len() {
                buf.truncate(len as usize + 1);
                return Some(buf);
            }
            if buf.len() >= 32768 {
                return None;
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    /// When invoked on large links, spawns an identical worker child with an
    /// inherited completion pipe and exits immediately once the worker signals
    /// success (leaving multi-GB kernel VM teardown in the background).
    pub(crate) fn maybe_spawn_worker() {
        if !should_fork() {
            return;
        }
        let Some(exe_w) = current_exe_wide() else {
            return;
        };
        let sa = SecurityAttributes {
            length: size_of::<SecurityAttributes>() as u32,
            security_descriptor: null_mut(),
            inherit_handle: 1,
        };
        let mut read_h = null_mut();
        let mut write_h = null_mut();
        // SAFETY: `CreatePipe` initializes `read_h` and `write_h` on success.
        if unsafe { CreatePipe(&mut read_h, &mut write_h, &sa, 0) } == 0 {
            return;
        }
        // Keep `read_h` out of the worker so worker crash closes the sole writer.
        // SAFETY: `read_h` is a valid pipe handle.
        if unsafe { SetHandleInformation(read_h, HANDLE_FLAG_INHERIT, 0) } == 0 {
            unsafe {
                CloseHandle(read_h);
                CloseHandle(write_h);
            }
            return;
        }

        let name_w = wide_str(DONE_PIPE_ENV);
        let val_w = wide_str(&(write_h as usize).to_string());
        // SAFETY: parent process is still single-threaded before pool startup.
        unsafe {
            SetEnvironmentVariableW(name_w.as_ptr(), val_w.as_ptr());
        }

        // SAFETY: `GetCommandLineW` returns a NUL-terminated command string.
        let mut cmd_w: Vec<u16> = unsafe {
            let ptr = GetCommandLineW();
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let mut v = std::slice::from_raw_parts(ptr, len).to_vec();
            v.push(0);
            v
        };

        let mut si: StartupInfoW = unsafe { std::mem::zeroed() };
        si.cb = size_of::<StartupInfoW>() as u32;
        let mut pi = ProcessInformation {
            process: null_mut(),
            thread: null_mut(),
            process_id: 0,
            thread_id: 0,
        };
        // SAFETY: pointers and structs conform to Win32 `CreateProcessW`.
        let ok = unsafe {
            CreateProcessW(
                exe_w.as_ptr(),
                cmd_w.as_mut_ptr(),
                null(),
                null(),
                1,
                0,
                null(),
                null(),
                &si,
                &mut pi,
            )
        };
        // Parent no longer needs `write_h` or `DONE_PIPE_ENV`; clear the env
        // var unconditionally so parent `fast_exit` never calls `notify_parent_done`
        // on the already-closed `write_h` (which caused 0xC0000008 on Windows).
        unsafe {
            CloseHandle(write_h);
            SetEnvironmentVariableW(name_w.as_ptr(), null());
        }
        if ok == 0 {
            unsafe {
                CloseHandle(read_h);
            }
            return;
        }
        unsafe {
            CloseHandle(pi.thread);
        }

        let mut byte = 0u8;
        let mut got = 0u32;
        // SAFETY: `read_h` is open and `&mut byte` is valid for 1 byte.
        let read_ok = unsafe { ReadFile(read_h, (&raw mut byte).cast(), 1, &mut got, null_mut()) };
        unsafe {
            CloseHandle(read_h);
        }
        if read_ok != 0 && got == 1 && byte == 1 {
            unsafe {
                CloseHandle(pi.process);
            }
            super::fast_exit(0);
        }

        let mut exit_code = 1u32;
        // SAFETY: `pi.process` is a valid process handle.
        unsafe {
            WaitForSingleObject(pi.process, INFINITE);
            GetExitCodeProcess(pi.process, &mut exit_code);
            CloseHandle(pi.process);
        }
        super::fast_exit(exit_code as i32);
    }

    /// Closes standard handles so piped callers see immediate EOF, then wakes
    /// the lightweight parent process before background VM teardown.
    pub fn notify_parent_done() {
        let Some(val) = std::env::var_os(DONE_PIPE_ENV) else {
            return;
        };
        let Ok(raw) = val.to_string_lossy().parse::<usize>() else {
            return;
        };
        if raw == 0 {
            return;
        }
        let pipe = raw as *mut c_void;
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let _ = std::io::Write::flush(&mut std::io::stderr());

        // Clear and close distinct standard handles so stdout/stderr pipe
        // consumers receive EOF immediately when the parent exits.
        let mut closed = [null_mut(); 3];
        let mut n_closed = 0usize;
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: querying/closing process standard handles right before termination.
            let sh = unsafe { GetStdHandle(which) };
            if !sh.is_null() && sh != INVALID_HANDLE_VALUE {
                unsafe {
                    SetStdHandle(which, INVALID_HANDLE_VALUE);
                }
                if !closed[..n_closed].contains(&sh) {
                    closed[n_closed] = sh;
                    n_closed += 1;
                    unsafe {
                        CloseHandle(sh);
                    }
                }
            }
        }

        let sig = [1u8];
        let mut written = 0u32;
        // SAFETY: `pipe` was inherited from the launcher parent.
        unsafe {
            WriteFile(pipe, sig.as_ptr().cast(), 1, &mut written, null_mut());
            CloseHandle(pipe);
        }
    }
}

/// Terminates the process immediately after cleaning up partial temp files and
/// flushing standard streams, skipping slow Windows CRT/allocator teardown.
pub(crate) fn fast_exit(status: i32) -> ! {
    mold_common::output_file::cleanup();
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    #[cfg(windows)]
    {
        if status == 0 {
            windows::notify_parent_done();
        }
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
        }
        // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle
        // and all user-space outputs/diagnostics have been flushed/published.
        unsafe {
            TerminateProcess(GetCurrentProcess(), status as u32);
        }
    }
    mold_common::error::exit_after_cleanup(status)
}

#[cfg(windows)]
pub(crate) use windows::{maybe_spawn_worker, spawn_daemon};
