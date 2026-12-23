//! Named-pipe server: answers client requests from the in-memory index.

use glint_core::ipc::{self, ServiceHost};
use glint_core::FlatEngine;
use std::fs::File;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tracing::{debug, error, info, warn};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{CloseHandle, LocalFree, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

/// Connections served at once; further clients are turned away.
const MAX_CONNECTIONS: usize = 64;

/// Who may use the pipe:
/// - SYSTEM, Administrators and the pipe's owner: everything
/// - any locally logged-on user: read and write (i.e. send requests)
/// Remote clients are rejected outright by the pipe mode.
const PIPE_SDDL: windows::core::PCWSTR = w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GRGW;;;AU)");

struct Security {
    descriptor: PSECURITY_DESCRIPTOR,
}

// SAFETY: the descriptor is an owned, immutable heap block.
unsafe impl Send for Security {}

impl Security {
    fn new() -> windows::core::Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: valid SDDL string and out pointer; freed in Drop.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PIPE_SDDL, 1, &mut descriptor, None)?;
        }
        Ok(Security { descriptor })
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            let _ = LocalFree(HLOCAL(self.descriptor.0));
        }
    }
}

fn create_instance(name: &HSTRING, security: &Security, first: bool) -> std::io::Result<HANDLE> {
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        // Fail rather than share the name with someone who got there first.
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let attributes = security.attributes();
    // SAFETY: all pointers are valid for the duration of the call.
    let handle = unsafe {
        CreateNamedPipeW(
            name,
            FILE_FLAGS_AND_ATTRIBUTES(open_mode.0),
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            1 << 16,
            1 << 16,
            0,
            Some(&attributes),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
        return Err(std::io::Error::last_os_error());
    }
    Ok(handle)
}

/// Accept and serve clients until `stop` is set.
///
/// Returns once the pipe exists, so callers know clients can connect; serving
/// continues on background threads.
pub fn start(
    engine: Arc<FlatEngine>,
    host: Arc<dyn ServiceHost>,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let name = HSTRING::from(ipc::pipe_name());
    let security = Security::new()?;
    let first = create_instance(&name, &security, true)
        .map_err(|e| anyhow::anyhow!("cannot create pipe {} (is another instance running?): {}", name, e))?;
    info!(pipe = %name, "Listening for clients");

    // Raw handles are plain integers; carry the first one across as such.
    let first = first.0 as isize;
    std::thread::Builder::new().name("pipe-accept".into()).spawn(move || {
        let active = Arc::new(AtomicUsize::new(0));
        let mut pending = HANDLE(first as _);
        loop {
            // SAFETY: `pending` is a valid pipe instance we own.
            let connected = unsafe { ConnectNamedPipe(pending, None) };
            let ok = match connected {
                Ok(()) => true,
                // The client connected between create and connect: fine.
                Err(e) => e.code() == ERROR_PIPE_CONNECTED.to_hresult(),
            };
            if stop.load(Ordering::SeqCst) {
                unsafe {
                    let _ = CloseHandle(pending);
                }
                break;
            }

            // Have the next instance ready before serving this one.
            let next = match create_instance(&name, &security, false) {
                Ok(h) => h,
                Err(e) => {
                    error!(error = %e, "Cannot create pipe instance; no longer accepting clients");
                    unsafe {
                        let _ = CloseHandle(pending);
                    }
                    break;
                }
            };
            let connection = std::mem::replace(&mut pending, next);

            if !ok || active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                if ok {
                    warn!("Too many connections; turning a client away");
                }
                unsafe {
                    let _ = CloseHandle(connection);
                }
                continue;
            }

            let (engine, host, active) = (engine.clone(), host.clone(), active.clone());
            let raw = connection.0 as isize;
            active.fetch_add(1, Ordering::SeqCst);
            let spawned = std::thread::Builder::new().name("pipe-client".into()).spawn(move || {
                // SAFETY: we own this handle; File closes it when dropped.
                let mut stream = unsafe { File::from_raw_handle(raw as _) };
                if let Err(e) = ipc::serve_connection(&mut stream, &engine, &*host) {
                    debug!(error = %e, "Client connection ended with an error");
                }
                active.fetch_sub(1, Ordering::SeqCst);
            });
            if spawned.is_err() {
                unsafe {
                    let _ = CloseHandle(HANDLE(raw as _));
                }
            }
        }
    })?;
    Ok(())
}

/// Unblock the accept loop after `stop` has been set.
pub fn wake() {
    let _ = std::fs::OpenOptions::new().read(true).write(true).open(ipc::pipe_name());
}
