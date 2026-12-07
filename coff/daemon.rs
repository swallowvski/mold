//! Windows named-pipe requests and the linker daemon lifecycle.

use std::any::Any;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use mold_common::error::{self, DaemonExit};

use crate::cache::{CacheStats, DaemonState};
use crate::driver::run_link_inner;
use crate::pdb;

const PIPE_PREFIX: &str = "\\\\.\\pipe\\";
const DEFAULT_PIPE: &str = "mold-link-daemon-v1";
const MAX_FRAME: usize = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_INTERVAL: Duration = Duration::from_millis(10);
const ENV: &[&str] = &[
    "LIB",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "MOLD_TIME",
    "MOLD_TRACE_MEMBERS",
    "MOLD_PDB_KINDS",
    "MOLD_PDB_PARTS",
    "MOLD_DEBUG_ICF",
    "MOLD_NO_PDB_REUSE",
    "MOLD_ARGV_LOG",
    "MOLD_NO_DELTA_PE",
    "MOLD_NO_SEL_CACHE",
    "MOLD_NO_TYPE_CACHE",
];

type Handle = *mut c_void;
const INVALID_HANDLE: Handle = -1isize as Handle;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;
const ERROR_NO_DATA: i32 = 232;
const ERROR_PIPE_CONNECTED: i32 = 535;
const PIPE_ACCESS_DUPLEX: u32 = 3;
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
const GENERIC_READ_WRITE: u32 = 0xc000_0000;
const OPEN_EXISTING: u32 = 3;

#[repr(C)]
struct SecurityAttributes {
    len: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCounters {
    cb: u32,
    faults: u32,
    peak_working_set: usize,
    working_set: usize,
    peak_paged_pool: usize,
    paged_pool: usize,
    peak_nonpaged_pool: usize,
    nonpaged_pool: usize,
    pagefile: usize,
    peak_pagefile: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_size: u32,
        in_size: u32,
        timeout: u32,
        attrs: *const SecurityAttributes,
    ) -> Handle;
    fn ConnectNamedPipe(pipe: Handle, overlapped: Handle) -> i32;
    fn DisconnectNamedPipe(pipe: Handle) -> i32;
    fn FlushFileBuffers(pipe: Handle) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        sharing: u32,
        attrs: *const SecurityAttributes,
        disposition: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
    fn GetNamedPipeServerProcessId(pipe: Handle, pid: *mut u32) -> i32;
    fn GetCurrentProcess() -> Handle;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn K32GetProcessMemoryInfo(
        process: Handle,
        counters: *mut ProcessMemoryCounters,
        size: u32,
    ) -> i32;
    fn LocalFree(ptr: Handle) -> Handle;
    fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
    fn TerminateProcess(handle: Handle, code: u32) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string: *const u16,
        revision: u32,
        descriptor: *mut Handle,
        size: *mut u32,
    ) -> i32;
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        buf: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    fn EqualSid(left: *const c_void, right: *const c_void) -> i32;
}

struct LocalAllocation(Handle);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: The descriptor was allocated by the Win32 conversion routine.
        unsafe { LocalFree(self.0) };
    }
}

type DeferredDrops = Vec<Box<dyn Any + Send>>;
enum DropWork {
    Values(DeferredDrops),
    Barrier(Sender<()>),
}

#[derive(Default)]
pub(crate) struct DaemonDropper(Option<Sender<DropWork>>);

impl DaemonDropper {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let worker =
            std::thread::Builder::new().name("mold-link-dropper".into()).spawn(move || {
                while let Ok(work) = rx.recv() {
                    match work {
                        DropWork::Values(values) => drop(values),
                        DropWork::Barrier(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            });
        Self(worker.ok().map(|_| tx))
    }

    fn submit(&self, values: DeferredDrops) {
        if !values.is_empty()
            && let Some(tx) = &self.0
        {
            let _ = tx.send(DropWork::Values(values));
        }
    }

    fn flush(&self) {
        if let Some(tx) = &self.0 {
            let (done, wait) = mpsc::channel();
            if tx.send(DropWork::Barrier(done)).is_ok() {
                let _ = wait.recv();
            }
        }
    }
}

impl CacheStats {
    fn report(&self, pid: u32) -> String {
        let mut counters = ProcessMemoryCounters {
            cb: size_of::<ProcessMemoryCounters>() as u32,
            ..Default::default()
        };
        // SAFETY: The pseudo-handle is valid and counters has the requested size.
        let measured =
            unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        let working_set = if measured == 0 { 0 } else { counters.working_set };
        format!(
            "pid={pid}\nlinks_served={}\ncached_objects={}\ncached_archives={}\n\
             cache_bytes={}\ncache_hits={}\ncache_misses={}\nselection_skips={}\n\
             type_merge_skips={}\ndelta_pe_patches={}\nworking_set_mb={:.2}\n",
            self.links,
            self.objects,
            self.archives,
            self.bytes,
            self.hits,
            self.misses,
            self.selection_skips,
            self.type_merge_skips,
            self.delta_pe_patches,
            working_set as f64 / (1024.0 * 1024.0),
        )
    }
}

struct LinkRequest {
    cwd: PathBuf,
    argv0: OsString,
    args: Vec<OsString>,
    env: Vec<(&'static str, Option<OsString>)>,
}

struct RequestContext {
    cwd: PathBuf,
    env: Vec<(&'static str, Option<OsString>)>,
}

impl RequestContext {
    fn enter(req: &LinkRequest) -> io::Result<Self> {
        let prior = Self {
            cwd: std::env::current_dir()?,
            env: req.env.iter().map(|&(name, _)| (name, std::env::var_os(name))).collect(),
        };
        std::env::set_current_dir(&req.cwd)?;
        set_environment(&req.env);
        Ok(prior)
    }
}

impl Drop for RequestContext {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.cwd);
        set_environment(&self.env);
    }
}

fn set_environment(env: &[(&str, Option<OsString>)]) {
    for (name, value) in env {
        // SAFETY: Windows supports concurrent access to the process environment.
        // Names are fixed and decoding rejects embedded NULs in values.
        unsafe {
            if let Some(value) = value {
                std::env::set_var(name, value);
            } else {
                std::env::remove_var(name);
            }
        }
    }
}

const PING: u8 = 1;
const STATUS: u8 = 2;
const CLEAR: u8 = 3;
const SHUTDOWN: u8 = 4;
const LINK: u8 = 5;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn take<'a>(buf: &mut &'a [u8], len: usize) -> io::Result<&'a [u8]> {
    let (head, rest) = buf.split_at_checked(len).ok_or_else(|| invalid("short daemon frame"))?;
    *buf = rest;
    Ok(head)
}

fn read_u32(buf: &mut &[u8]) -> io::Result<u32> {
    Ok(u32::from_le_bytes(take(buf, 4)?.try_into().unwrap()))
}

fn write_len(buf: &mut Vec<u8>, len: usize) -> io::Result<()> {
    let len = u32::try_from(len).map_err(|_| invalid("daemon field too large"))?;
    buf.extend(len.to_le_bytes());
    Ok(())
}

fn write_os(buf: &mut Vec<u8>, value: &OsStr) -> io::Result<()> {
    write_len(buf, value.encode_wide().count())?;
    buf.extend(value.encode_wide().flat_map(u16::to_le_bytes));
    Ok(())
}

fn read_os(buf: &mut &[u8]) -> io::Result<OsString> {
    let len = (read_u32(buf)? as usize)
        .checked_mul(2)
        .ok_or_else(|| invalid("daemon string too large"))?;
    let bytes = take(buf, len)?;
    let words: Vec<_> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
    if words.contains(&0) {
        return Err(invalid("NUL in daemon string"));
    }
    Ok(OsString::from_wide(&words))
}

impl LinkRequest {
    fn encode(argv0: &OsStr, args: &[OsString]) -> io::Result<Vec<u8>> {
        let mut buf = vec![LINK];
        write_os(&mut buf, std::env::current_dir()?.as_os_str())?;
        write_os(&mut buf, argv0)?;
        write_len(&mut buf, args.len())?;
        for arg in args {
            write_os(&mut buf, arg)?;
        }
        for key in ENV {
            let value = std::env::var_os(key);
            buf.push(u8::from(value.is_some()));
            if let Some(value) = value {
                write_os(&mut buf, &value)?;
            }
        }
        Ok(buf)
    }

    fn decode(mut buf: &[u8]) -> io::Result<Self> {
        let cwd = PathBuf::from(read_os(&mut buf)?);
        if !cwd.is_absolute() {
            return Err(invalid("daemon working directory must be absolute"));
        }
        let argv0 = read_os(&mut buf)?;
        let count = read_u32(&mut buf)? as usize;
        if count > buf.len() / 4 {
            return Err(invalid("invalid daemon argument count"));
        }
        let mut args = Vec::new();
        for _ in 0..count {
            args.push(read_os(&mut buf)?);
        }
        let mut env = Vec::new();
        for &name in ENV {
            let value = match take(&mut buf, 1)?[0] {
                0 => None,
                1 => Some(read_os(&mut buf)?),
                _ => return Err(invalid("invalid daemon environment value")),
            };
            env.push((name, value));
        }
        if !buf.is_empty() {
            return Err(invalid("trailing bytes in daemon link request"));
        }
        Ok(Self { cwd, argv0, args, env })
    }
}

#[derive(Default)]
struct Reply {
    status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Reply {
    fn stdout(stdout: Vec<u8>) -> Self {
        Self { stdout, ..Default::default() }
    }

    fn error(err: impl std::fmt::Display) -> Self {
        Self { status: 1, stdout: Vec::new(), stderr: format!("mold-link: {err}\n").into_bytes() }
    }

    fn read(pipe: &mut File) -> io::Result<Self> {
        let frame = read_frame(pipe)?;
        let buf = &mut frame.as_slice();
        let status = read_u32(buf)? as i32;
        let stdout_len = read_u32(buf)? as usize;
        let stdout = take(buf, stdout_len)?.to_vec();
        Ok(Self { status, stdout, stderr: buf.to_vec() })
    }

    fn write(&self, pipe: &mut File) -> io::Result<()> {
        let size = 8 + self.stdout.len() + self.stderr.len();
        let header = [frame_size(size)?, self.status as u32, self.stdout.len() as u32];
        let header = header.map(u32::to_le_bytes);
        pipe.write_all(header.as_flattened())?;
        pipe.write_all(&self.stdout)?;
        pipe.write_all(&self.stderr)
    }

    fn forward(self) -> i32 {
        error::write_stdout(&self.stdout);
        error::write_stderr(&self.stderr);
        let _ = io::stdout().flush();
        self.status
    }
}

fn frame_size(len: usize) -> io::Result<u32> {
    if len > MAX_FRAME { Err(invalid("daemon frame too large")) } else { Ok(len as u32) }
}

fn read_frame(pipe: &mut File) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    pipe.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    frame_size(len)?;
    let mut buf = vec![0; len];
    pipe.read_exact(&mut buf)?;
    Ok(buf)
}

fn exchange(mut pipe: File, request: &[u8]) -> io::Result<Reply> {
    pipe.write_all(&frame_size(request.len())?.to_le_bytes())?;
    pipe.write_all(request)?;
    Reply::read(&mut pipe)
}

struct PipeName {
    text: OsString,
    wide: Vec<u16>,
}

impl PipeName {
    fn new(name: OsString) -> io::Result<Self> {
        let mut text = OsString::from(PIPE_PREFIX);
        let name = name.to_str().ok_or_else(|| invalid("invalid daemon pipe name"))?;
        let short = name.get(PIPE_PREFIX.len()..).filter(|_| {
            name.get(..PIPE_PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(PIPE_PREFIX))
        });
        let short = short.unwrap_or(name);
        if short.is_empty() || short.contains(['\\', '/', '"', '\0']) {
            return Err(invalid("invalid daemon pipe name"));
        }
        text.push(short);
        let wide = text.encode_wide().chain([0]).collect();
        Ok(Self { text, wide })
    }
}

fn token_user(process: Handle) -> io::Result<Vec<usize>> {
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER: u32 = 1;
    let mut token = null_mut();
    // SAFETY: process is a live handle, and token is a valid out parameter.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: A successful OpenProcessToken transfers ownership.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut len = 0;
    // SAFETY: A null buffer and zero size query the required length.
    unsafe { GetTokenInformation(token.as_raw_handle(), TOKEN_USER, null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    // TOKEN_USER contains a pointer, so use aligned storage for the result.
    let mut data = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    // SAFETY: The buffer is aligned, writable and at least len bytes long.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TOKEN_USER,
            data.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    };
    if ok == 0 { Err(io::Error::last_os_error()) } else { Ok(data) }
}

fn verify_server(pipe: &File) -> io::Result<()> {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let mut pid = 0;
    // SAFETY: The pipe handle is live, and pid is a valid out parameter.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The API accepts the reported PID and returns a new handle.
    let server = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if server.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcess succeeded and GetCurrentProcess returns a pseudo-handle.
    let (server, client) = unsafe { (OwnedHandle::from_raw_handle(server), GetCurrentProcess()) };
    let server = token_user(server.as_raw_handle())?;
    let client = token_user(client)?;
    // SAFETY: TOKEN_USER starts with a SID pointer into its own buffer.
    if unsafe { EqualSid(server[0] as *const c_void, client[0] as *const c_void) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "daemon belongs to another user",
        ));
    }
    Ok(())
}

fn connect(name: &PipeName, timeout: Duration) -> io::Result<File> {
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: name is terminated, and no optional pointers are used.
        let handle = unsafe {
            CreateFileW(
                name.wide.as_ptr(),
                GENERIC_READ_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE {
            // SAFETY: CreateFileW returned a new owned handle.
            let pipe = unsafe { File::from_raw_handle(handle) };
            verify_server(&pipe)?;
            return Ok(pipe);
        }
        let err = io::Error::last_os_error();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if err.raw_os_error() != Some(ERROR_PIPE_BUSY) || remaining.is_zero() {
            return Err(err);
        }
        // SAFETY: the pipe name remains valid for this synchronous call.
        if unsafe { WaitNamedPipeW(name.wide.as_ptr(), remaining.as_millis().max(1) as u32) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
}

fn start(name: &PipeName) -> io::Result<Reply> {
    match connect(name, TIMEOUT) {
        Ok(pipe) => return exchange(pipe, &[PING]),
        Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {}
        Err(err) => return Err(err),
    }
    let child = crate::fork_exit::spawn_daemon(&name.text)?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(pipe) = connect(name, Duration::ZERO) {
            return exchange(pipe, &[PING]);
        }
        // SAFETY: child owns the process handle for the entire loop.
        if unsafe { WaitForSingleObject(child.as_raw_handle(), 0) } == 0 {
            return Err(io::Error::other("daemon exited before becoming ready"));
        }
        if Instant::now() >= deadline {
            // SAFETY: This is the process started above, which never became ready.
            unsafe { TerminateProcess(child.as_raw_handle(), 1) };
            return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon did not become ready"));
        }
        std::thread::sleep(RETRY_INTERVAL);
    }
}

fn run_request(req: LinkRequest, state: &mut DaemonState) -> Reply {
    let context = match RequestContext::enter(&req) {
        Ok(context) => context,
        Err(err) => return Reply::error(format_args!("{}: {err}", req.cwd.display())),
    };
    error::begin_daemon_request();
    pdb::reset_kind_counts();
    mold_common::output_file::set_tmpfile(None);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_link_inner(&req.args, &req.argv0, Some(state))
    }));
    let status = match result {
        Ok(status) => status,
        Err(payload) => match payload.downcast_ref::<DaemonExit>() {
            Some(exit) => exit.0,
            None => {
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                mold_common::notice!("mold-link: daemon link panicked: {message}");
                1
            }
        },
    };
    mold_common::output_file::cleanup();
    state.finish_request();
    let (stdout, stderr) = error::end_daemon_request();
    drop(context);
    Reply { status, stdout, stderr }
}

fn serve(name: &PipeName) -> io::Result<()> {
    // Allow duplex access only to the object's owner and LocalSystem.
    let sddl: Vec<_> = OsStr::new("D:P(A;;GA;;;OW)(A;;GA;;;SY)").encode_wide().chain([0]).collect();
    let mut descriptor = null_mut();
    // SAFETY: SDDL is terminated and descriptor is a writable out parameter.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let descriptor = LocalAllocation(descriptor);
    let attrs = SecurityAttributes {
        len: size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.0,
        inherit: 0,
    };
    // SAFETY: The name and security descriptor are valid for the call.
    let handle = unsafe {
        CreateNamedPipeW(
            name.wide.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            65536,
            TIMEOUT.as_millis() as u32,
            &attrs,
        )
    };
    if handle == INVALID_HANDLE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateNamedPipeW returned a new owned handle.
    let mut pipe = unsafe { File::from_raw_handle(handle) };
    let mut state = DaemonState {
        pid: std::process::id(),
        dropper: DaemonDropper::new(),
        ..Default::default()
    };
    loop {
        let handle = pipe.as_raw_handle();
        // SAFETY: The pipe is open and synchronous.
        if unsafe { ConnectNamedPipe(handle, null_mut()) } == 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(ERROR_PIPE_CONNECTED) => {}
                Some(ERROR_NO_DATA) => {
                    // SAFETY: Discard a client that disconnected before the accept.
                    unsafe { DisconnectNamedPipe(handle) };
                    continue;
                }
                _ => return Err(err),
            }
        }
        let mut shutdown = false;
        let reply = match read_frame(&mut pipe) {
            Ok(frame) => match frame.as_slice() {
                [PING] => Reply::stdout(state.pid.to_string().into_bytes()),
                [STATUS] => Reply::stdout(state.stats.report(state.pid).into_bytes()),
                [CLEAR] => {
                    state.cached_installed_dirs = None;
                    state.dropper.submit(vec![Box::new((
                        std::mem::take(&mut state.file_cache),
                        std::mem::take(&mut state.target_cache),
                    ))]);
                    state.dropper.flush();
                    state.stats = CacheStats { links: state.stats.links, ..Default::default() };
                    Reply::default()
                }
                [SHUTDOWN] => {
                    shutdown = true;
                    Reply::default()
                }
                [LINK, request @ ..] => match LinkRequest::decode(request) {
                    Ok(req) => {
                        state.stats.links += 1;
                        state.epoch += 1;
                        run_request(req, &mut state)
                    }
                    Err(err) => Reply::error(err),
                },
                _ => Reply::error("unknown daemon operation"),
            },
            Err(err) => Reply::error(err),
        };
        if reply.write(&mut pipe).is_ok() {
            // SAFETY: The pipe remains connected while the client reads the reply.
            unsafe { FlushFileBuffers(handle) };
        }
        // SAFETY: End this client connection without closing the server instance.
        unsafe { DisconnectNamedPipe(handle) };
        state.dropper.submit(std::mem::take(&mut state.pending_drops));
        if shutdown {
            drop(pipe);
            state.dropper.flush();
            return Ok(());
        }
    }
}

pub(crate) fn dispatch(argv0: &OsStr, args: &mut Vec<OsString>) -> Option<i32> {
    let mut control = None;
    let mut use_daemon = false;
    let mut pipe = None;
    args.retain(|arg| {
        let Some(option) =
            arg.to_str().and_then(|s| s.strip_prefix("--").or_else(|| s.strip_prefix('/')))
        else {
            return true;
        };
        let (key, value) = option.split_once('=').unwrap_or((option, ""));
        if !key.get(..6).is_some_and(|head| head.eq_ignore_ascii_case("daemon"))
            && !key.eq_ignore_ascii_case("use-daemon")
        {
            return true;
        }
        match key.to_ascii_lowercase().as_str() {
            "daemon" => control = Some(0),
            "daemon-start" => control = Some(PING),
            "daemon-status" => control = Some(STATUS),
            "daemon-clear" => control = Some(CLEAR),
            "daemon-stop" => control = Some(SHUTDOWN),
            "use-daemon" => use_daemon = true,
            "daemon-pipe" => pipe = Some(OsString::from(value)),
            _ => return true,
        }
        false
    });
    let mode = std::env::var_os("MOLD_DAEMON").unwrap_or_default().to_ascii_lowercase();
    let mode = mode.to_str().unwrap_or_default();
    let auto_start = matches!(mode, "auto" | "start");
    let require = mode == "require";
    if control.is_none() && !use_daemon && !matches!(mode, "1" | "true") && !auto_start && !require
    {
        return None;
    }
    let result = (|| {
        let name = PipeName::new(
            pipe.or_else(|| std::env::var_os("MOLD_DAEMON_PIPE"))
                .unwrap_or_else(|| DEFAULT_PIPE.into()),
        )?;
        match control {
            Some(0 | PING) if cfg!(panic = "abort") => {
                return Err(io::Error::other("daemon requires a panic=unwind build"));
            }
            Some(0) => serve(&name)?,
            Some(PING) => {
                let reply = start(&name)?;
                if reply.status != 0 {
                    return Ok(Some(reply.forward()));
                }
                mold_common::out!(
                    "mold-link: daemon started (pid={})",
                    String::from_utf8_lossy(&reply.stdout)
                );
            }
            Some(op) => match connect(&name, TIMEOUT) {
                Ok(pipe) => return Ok(Some(exchange(pipe, &[op])?.forward())),
                Err(err) if op == SHUTDOWN && err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                    mold_common::notice!("mold-link: daemon not running");
                }
                Err(err) => return Err(err),
            },
            None => {
                let mut connection = connect(&name, TIMEOUT);
                if auto_start
                    && cfg!(panic = "unwind")
                    && connection
                        .as_ref()
                        .is_err_and(|err| err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND))
                    && start(&name).is_ok()
                {
                    connection = connect(&name, TIMEOUT);
                }
                let pipe = match connection {
                    Ok(pipe) => pipe,
                    Err(_) if !require => return Ok(None),
                    Err(err) => {
                        return Err(io::Error::other(format!("daemon not running: {err}")));
                    }
                };
                // A transport error after submitting the link is ambiguous. Replaying
                // the request could overwrite a published output or duplicate an argv log.
                let request = LinkRequest::encode(argv0, args)?;
                return Ok(Some(exchange(pipe, &request)?.forward()));
            }
        }
        Ok(Some(0))
    })();
    match result {
        Ok(status) => status,
        Err(err) => Some(Reply::error(err).forward()),
    }
}
