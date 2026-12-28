#![windows_subsystem = "windows"]

use std::{
    ffi::c_void,
    io,
    ptr::null_mut,
    sync::atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::System::Services::*;
use zz_file_index::pipe;
static STOP: AtomicBool = AtomicBool::new(false);
unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => STOP.store(true, Ordering::Release),
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return 120,
    }
    0
}
fn name() -> Vec<u16> {
    pipe::SERVICE.encode_utf16().chain([0]).collect()
}
unsafe extern "system" fn start(_: u32, _: *mut *mut u16) {
    let handle =
        unsafe { RegisterServiceCtrlHandlerExW(name().as_ptr(), Some(control), null_mut()) };
    if handle.is_null() {
        return;
    }
    let report = |state, code| {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
            } else {
                0
            },
            dwWin32ExitCode: code,
            ..Default::default()
        };
        unsafe { SetServiceStatus(handle, &status) };
    };
    let result = (|| -> io::Result<()> {
        let root = std::env::current_exe()?.with_file_name("Cache");
        let listener = pipe::listener()?;
        report(SERVICE_RUNNING, 0);
        pipe::serve(listener, root, || STOP.load(Ordering::Acquire))
    })();
    report(
        SERVICE_STOPPED,
        result
            .err()
            .map(|e| e.raw_os_error().unwrap_or(13) as u32)
            .unwrap_or(0),
    );
}
fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--portable") {
        let pid = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let nonce = args.next().unwrap_or_default();
        let scan = match args.next().as_deref() {
            Some("scan") => true,
            Some("fast") => false,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        return pipe::portable(pid, &nonce, scan);
    }
    let mut name = name();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(start),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
