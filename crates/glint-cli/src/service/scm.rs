//! Running under the Windows Service Control Manager.

use super::SERVICE_NAME;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{ERROR_FAILED_SERVICE_CONTROLLER_CONNECT, NO_ERROR};
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS,
};

static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
static BODY: OnceLock<fn(Arc<AtomicBool>) -> anyhow::Result<()>> = OnceLock::new();

fn report(state: SERVICE_STATUS_CURRENT_STATE, exit_code: u32) {
    let handle = STATUS_HANDLE.load(Ordering::SeqCst);
    if handle == 0 {
        return;
    }
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: pending as u32,
        // Saving a large index on stop can take a few seconds.
        dwWaitHint: if pending { 30_000 } else { 0 },
    };
    // SAFETY: handle came from RegisterServiceCtrlHandlerExW; status is valid.
    unsafe {
        let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(handle as _), &status);
    }
}

unsafe extern "system" fn control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut core::ffi::c_void,
    _context: *mut core::ffi::c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report(SERVICE_STOP_PENDING, NO_ERROR.0);
            if let Some(stop) = STOP.get() {
                stop.store(true, Ordering::SeqCst);
            }
            super::pipe::wake();
        }
        SERVICE_CONTROL_INTERROGATE => {}
        _ => {}
    }
    NO_ERROR.0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = windows::core::HSTRING::from(SERVICE_NAME);
    let Ok(handle) = RegisterServiceCtrlHandlerExW(&name, Some(control_handler), None) else {
        return;
    };
    STATUS_HANDLE.store(handle.0 as isize, Ordering::SeqCst);

    // Report "running" straight away: loading or building the index happens
    // while the service is already up (clients see it as busy).
    report(SERVICE_RUNNING, NO_ERROR.0);
    let stop = STOP.get_or_init(|| Arc::new(AtomicBool::new(false))).clone();
    let result = std::panic::catch_unwind(|| (BODY.get().expect("service body"))(stop));
    let code = match result {
        Ok(Ok(())) => NO_ERROR.0,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "Service failed");
            1
        }
        Err(_) => {
            tracing::error!("Service panicked");
            1
        }
    };
    report(SERVICE_STOPPED, code);
}

/// Hand control to the Service Control Manager and run `body` as the service.
///
/// Returns `Ok(false)` without running anything if this process was not
/// started by the SCM (i.e. it was launched from a console).
pub fn dispatch(body: fn(Arc<AtomicBool>) -> anyhow::Result<()>) -> anyhow::Result<bool> {
    let _ = BODY.set(body);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(w!("GlintIndexService").as_ptr() as *mut u16),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table is valid and null-terminated; blocks until the
    // service has stopped.
    match unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT.to_hresult() => Ok(false),
        Err(e) => Err(e.into()),
    }
}
