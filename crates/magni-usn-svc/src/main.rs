use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use magni_core::{IgnoreRules, MagniConfig};
use magni_fs::ntfs::{
    DEFAULT_USN_PIPE, enumerate_mft_direct, query_usn_journal_direct, read_usn_deltas_direct,
    read_usn_path_deltas_direct,
};
use magni_ipc::usn::{UsnRequest, UsnResponse, read_bin_frame, write_bin_frame};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use tracing::{info, warn};

const SERVICE_NAME: &str = "MyMagniUsnSvc";
const SERVICE_DISPLAY: &str = "MyMagni NTFS MFT & USN Journal Service";

#[derive(Debug, Parser)]
#[command(
    name = "magni-usn-svc",
    about = "Minimal metadata-only Windows Service for NTFS MFT enumeration & USN Journal tailing"
)]
struct Cli {
    /// Named Pipe endpoint override.
    #[arg(long, default_value = DEFAULT_USN_PIPE)]
    pipe: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run interactively in the current (elevated) console for testing/debugging.
    Run,
    /// Entry point invoked by Windows Service Control Manager (SCM).
    Service,
    /// Register and start `MyMagniUsnSvc` as an automatic LocalSystem Windows Service (requires Admin).
    Install,
    /// Stop and unregister `MyMagniUsnSvc` (requires Admin).
    Uninstall,
}

struct ServiceState {
    shutdown_flag: AtomicBool,
    shutdown_notify: Notify,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "magni_usn_svc=info".into()),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Run => {
            let rt = tokio::runtime::Runtime::new()?;
            let state = Arc::new(ServiceState {
                shutdown_flag: AtomicBool::new(false),
                shutdown_notify: Notify::new(),
            });
            rt.block_on(run_usn_pipe_server(&cli.pipe, state))
        }
        Command::Service => run_as_windows_service(&cli.pipe),
        Command::Install => install_service(&cli.pipe),
        Command::Uninstall => uninstall_service(),
    }
}

async fn handle_usn_request(state: Arc<ServiceState>, req: UsnRequest) -> UsnResponse {
    match req {
        UsnRequest::Ping => UsnResponse::Pong {
            service_version: env!("CARGO_PKG_VERSION").to_string(),
        },
        UsnRequest::QueryJournal { drive } => {
            match tokio::task::spawn_blocking(move || query_usn_journal_direct(drive)).await {
                Ok(Ok(info)) => UsnResponse::Journal(info),
                Ok(Err(e)) => UsnResponse::Error {
                    message: e.to_string(),
                },
                Err(e) => UsnResponse::Error {
                    message: format!("query task failed: {e}"),
                },
            }
        }
        UsnRequest::EnumMft {
            drive,
            excluded_dir_names,
        } => {
            let res = tokio::task::spawn_blocking(move || {
                let mut cfg = MagniConfig::default();
                if !excluded_dir_names.is_empty() {
                    cfg.excluded_dir_names = excluded_dir_names;
                }
                let ignore = IgnoreRules::from_config(&cfg);
                enumerate_mft_direct(drive, &ignore).map(|(snap, _tree)| snap)
            })
            .await;
            match res {
                Ok(Ok(snap)) => UsnResponse::MftSnapshot(snap),
                Ok(Err(e)) => UsnResponse::Error {
                    message: e.to_string(),
                },
                Err(e) => UsnResponse::Error {
                    message: format!("MFT enum task failed: {e}"),
                },
            }
        }
        UsnRequest::ReadDeltas {
            drive,
            journal_id,
            start_usn,
        } => {
            let res = tokio::task::spawn_blocking(move || {
                read_usn_deltas_direct(drive, journal_id, start_usn)
            })
            .await;
            match res {
                Ok(Ok(batch)) => UsnResponse::Deltas(batch),
                Ok(Err(e)) => UsnResponse::Error {
                    message: e.to_string(),
                },
                Err(e) => UsnResponse::Error {
                    message: format!("USN delta task failed: {e}"),
                },
            }
        }
        UsnRequest::ReadPathDeltas {
            drive,
            journal_id,
            start_usn,
            scope_root,
            excluded_dir_names,
        } => {
            let res = tokio::task::spawn_blocking(move || {
                let mut cfg = MagniConfig::default();
                if !excluded_dir_names.is_empty() {
                    cfg.excluded_dir_names = excluded_dir_names;
                }
                let ignore = IgnoreRules::from_config(&cfg);
                read_usn_path_deltas_direct(drive, journal_id, start_usn, &scope_root, &ignore)
            })
            .await;
            match res {
                Ok(Ok(batch)) => UsnResponse::PathDeltas(batch),
                Ok(Err(e)) => UsnResponse::Error {
                    message: e.to_string(),
                },
                Err(e) => UsnResponse::Error {
                    message: format!("USN path delta task failed: {e}"),
                },
            }
        }
        UsnRequest::Shutdown => {
            state.shutdown_flag.store(true, Ordering::SeqCst);
            state.shutdown_notify.notify_waiters();
            UsnResponse::Ack {
                message: "magni-usn-svc shutting down".into(),
            }
        }
    }
}

#[cfg(windows)]
async fn run_usn_pipe_server(pipe_name: &str, state: Arc<ServiceState>) -> Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    info!(pipe = %pipe_name, "magni-usn-svc listening (metadata-only NTFS MFT/USN bridge)");
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(pipe_name)?;

    loop {
        tokio::select! {
            _ = state.shutdown_notify.notified() => {
                info!("magni-usn-svc stopping");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                info!("ctrl-c received, stopping magni-usn-svc");
                break;
            }
            res = server.connect() => {
                res?;
                let connected = server;
                server = ServerOptions::new().create(pipe_name)?;

                let state_conn = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut conn = connected;
                    match read_bin_frame::<_, UsnRequest>(&mut conn).await {
                        Ok(req) => {
                            let resp = handle_usn_request(state_conn, req).await;
                            if let Err(err) = write_bin_frame(&mut conn, &resp).await {
                                warn!(error = %err, "failed writing USN IPC response");
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "failed reading USN IPC request");
                        }
                    }
                });
            }
        }
        if state.shutdown_flag.load(Ordering::SeqCst) {
            break;
        }
    }
    Ok(())
}

#[cfg(not(windows))]
async fn run_usn_pipe_server(_pipe_name: &str, _state: Arc<ServiceState>) -> Result<()> {
    bail!("magni-usn-svc is only supported on Windows NTFS volumes");
}

#[cfg(windows)]
fn install_service(pipe: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    let bin_path = format!("\"{}\" --pipe \"{}\" service", exe.display(), pipe);
    let create = std::process::Command::new("sc.exe")
        .args([
            "create",
            SERVICE_NAME,
            &format!("binPath= {bin_path}"),
            "start=",
            "auto",
            "DisplayName=",
            SERVICE_DISPLAY,
        ])
        .status()?;
    if !create.success() {
        bail!("sc.exe create failed (run from an elevated Administrator PowerShell)");
    }
    let start = std::process::Command::new("sc.exe")
        .args(["start", SERVICE_NAME])
        .status()?;
    if !start.success() {
        bail!("service installed, but `sc.exe start {SERVICE_NAME}` failed");
    }
    println!("Installed and started Windows Service `{SERVICE_NAME}`.");
    Ok(())
}

#[cfg(not(windows))]
fn install_service(_pipe: &str) -> Result<()> {
    bail!("Windows Service installation is only supported on Windows");
}

#[cfg(windows)]
fn uninstall_service() -> Result<()> {
    let _ = std::process::Command::new("sc.exe")
        .args(["stop", SERVICE_NAME])
        .status();
    let del = std::process::Command::new("sc.exe")
        .args(["delete", SERVICE_NAME])
        .status()?;
    if !del.success() {
        bail!("sc.exe delete failed (run from an elevated Administrator PowerShell)");
    }
    println!("Uninstalled Windows Service `{SERVICE_NAME}`.");
    Ok(())
}

#[cfg(not(windows))]
fn uninstall_service() -> Result<()> {
    bail!("Windows Service uninstallation is only supported on Windows");
}

#[cfg(not(windows))]
fn run_as_windows_service(_pipe: &str) -> Result<()> {
    bail!("Windows SCM mode is only supported on Windows");
}

#[cfg(windows)]
fn run_as_windows_service(pipe: &str) -> Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::OnceLock;
    use windows_sys::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
        SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
        SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE,
        SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
        SetServiceStatus, StartServiceCtrlDispatcherW,
    };

    static SVC_PIPE: OnceLock<String> = OnceLock::new();
    static SVC_STATE: OnceLock<Arc<ServiceState>> = OnceLock::new();
    static STATUS_HANDLE: OnceLock<usize> = OnceLock::new();

    let _ = SVC_PIPE.set(pipe.to_string());
    let _ = SVC_STATE.set(Arc::new(ServiceState {
        shutdown_flag: AtomicBool::new(false),
        shutdown_notify: Notify::new(),
    }));

    fn set_status(handle: SERVICE_STATUS_HANDLE, state: u32, controls: u32) {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: 0,
        };
        unsafe {
            SetServiceStatus(handle, &status);
        }
    }

    unsafe extern "system" fn ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut core::ffi::c_void,
        _context: *mut core::ffi::c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                if let Some(&h) = STATUS_HANDLE.get() {
                    set_status(h as SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, 0);
                }
                if let Some(st) = SVC_STATE.get() {
                    st.shutdown_flag.store(true, Ordering::SeqCst);
                    st.shutdown_notify.notify_waiters();
                }
                0
            }
            SERVICE_CONTROL_INTERROGATE => 0,
            _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
        let name_wide: Vec<u16> = OsStr::new(SERVICE_NAME)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(
                name_wide.as_ptr(),
                Some(ctrl_handler),
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() {
            return;
        }
        let _ = STATUS_HANDLE.set(handle as usize);
        set_status(handle, SERVICE_START_PENDING, 0);

        let pipe_name = SVC_PIPE
            .get()
            .map(String::as_str)
            .unwrap_or(DEFAULT_USN_PIPE);
        let state = SVC_STATE.get().expect("service state initialized").clone();

        set_status(
            handle,
            SERVICE_RUNNING,
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        );

        if let Ok(rt) = tokio::runtime::Runtime::new() {
            let _ = rt.block_on(run_usn_pipe_server(pipe_name, state));
        }

        set_status(handle, SERVICE_STOPPED, 0);
    }

    let mut name_wide: Vec<u16> = OsStr::new(SERVICE_NAME)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name_wide.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];

    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        bail!("StartServiceCtrlDispatcherW failed (use `magni-usn-svc run` when running outside SCM)");
    }
    Ok(())
}
