use crate::cli::RecoveryCommand;
use crate::machine::MachineConfig;
use crate::machine::config::installed_service_exe_path;
use crate::machine::config::service_bin_dir;
use crate::machine::security::service_sddl;
use crate::machine::security::verify_no_reparse_point_in_path;
use crate::windows_utils::string::EasyPCWSTR;
use eyre::WrapErr;
use std::ffi::c_void;
use std::path::Path;
use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows::Win32::Foundation::ERROR_SERVICE_ALREADY_RUNNING;
use windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
use windows::Win32::Foundation::ERROR_SERVICE_MARKED_FOR_DELETE;
use windows::Win32::Foundation::ERROR_SERVICE_NOT_ACTIVE;
use windows::Win32::Foundation::HLOCAL;
use windows::Win32::Foundation::LocalFree;
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::Authorization::SDDL_REVISION_1;
use windows::Win32::Security::DACL_SECURITY_INFORMATION;
use windows::Win32::Security::PSECURITY_DESCRIPTOR;
use windows::Win32::System::Services::ChangeServiceConfig2W;
use windows::Win32::System::Services::ChangeServiceConfigW;
use windows::Win32::System::Services::ControlService;
use windows::Win32::System::Services::CreateServiceW;
use windows::Win32::System::Services::DeleteService;
use windows::Win32::System::Services::ENUM_SERVICE_TYPE;
use windows::Win32::System::Services::OpenSCManagerW;
use windows::Win32::System::Services::OpenServiceW;
use windows::Win32::System::Services::QueryServiceStatusEx;
use windows::Win32::System::Services::SC_HANDLE;
use windows::Win32::System::Services::SC_MANAGER_CONNECT;
use windows::Win32::System::Services::SC_MANAGER_CREATE_SERVICE;
use windows::Win32::System::Services::SC_STATUS_PROCESS_INFO;
use windows::Win32::System::Services::SERVICE_ALL_ACCESS;
use windows::Win32::System::Services::SERVICE_CONFIG_DESCRIPTION;
use windows::Win32::System::Services::SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO;
use windows::Win32::System::Services::SERVICE_CONFIG_SERVICE_SID_INFO;
use windows::Win32::System::Services::SERVICE_CONTROL_STOP;
use windows::Win32::System::Services::SERVICE_DEMAND_START;
use windows::Win32::System::Services::SERVICE_DESCRIPTIONW;
use windows::Win32::System::Services::SERVICE_ERROR;
use windows::Win32::System::Services::SERVICE_ERROR_NORMAL;
use windows::Win32::System::Services::SERVICE_NO_CHANGE;
use windows::Win32::System::Services::SERVICE_QUERY_STATUS;
use windows::Win32::System::Services::SERVICE_REQUIRED_PRIVILEGES_INFOW;
use windows::Win32::System::Services::SERVICE_RUNNING;
use windows::Win32::System::Services::SERVICE_SID_INFO;
use windows::Win32::System::Services::SERVICE_SID_TYPE_UNRESTRICTED;
use windows::Win32::System::Services::SERVICE_START;
use windows::Win32::System::Services::SERVICE_START_PENDING;
use windows::Win32::System::Services::SERVICE_START_TYPE;
use windows::Win32::System::Services::SERVICE_STATUS;
use windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE;
use windows::Win32::System::Services::SERVICE_STATUS_PROCESS;
use windows::Win32::System::Services::SERVICE_STOP;
use windows::Win32::System::Services::SERVICE_STOP_PENDING;
use windows::Win32::System::Services::SERVICE_STOPPED;
use windows::Win32::System::Services::SERVICE_WIN32_OWN_PROCESS;
use windows::Win32::System::Services::SetServiceObjectSecurity;
use windows::Win32::System::Services::StartServiceW;
use windows::core::Error as WindowsError;
use windows::core::HRESULT;
use windows::core::Owned;
use windows::core::PCWSTR;
use windows::core::PWSTR;

// The daemon intentionally runs as `LocalSystem` with an unrestricted service SID
// instead of a lower-privileged account. Raw NTFS volume handles (`\\.\X:`) are
// restricted by Windows to `SYSTEM`/`Administrators`, and MFT/USN acquisition plus
// ACL repair need backup/restore/security/manage-volume access. The service SID
// (`NT SERVICE\teamy-mft-daemon`) provides a least-privilege identity for future
// ACL grants, while `SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO` strips every
// privilege except the exact set the daemon needs from the `LocalSystem` token.

/// Privileges required by the daemon for raw NTFS reads, USN access and ACL repair.
#[must_use]
pub fn required_service_privileges() -> &'static [&'static str] {
    &[
        "SeBackupPrivilege",
        "SeRestorePrivilege",
        "SeSecurityPrivilege",
        "SeManageVolumePrivilege",
        "SeChangeNotifyPrivilege",
    ]
}

/// Encode strings as a Windows `MULTI_SZ` (double-NUL-terminated UTF-16) buffer.
#[must_use]
pub fn encode_multi_sz(values: &[&str]) -> Vec<u16> {
    let mut encoded = Vec::new();
    for value in values {
        encoded.extend(value.encode_utf16());
        encoded.push(0);
    }
    encoded.push(0);
    encoded
}

/// Reject Cargo build outputs as the installed service binary source.
///
/// # Errors
///
/// Returns an error when `path` is under `target/debug` or `target/release`.
pub fn reject_development_target_exe(path: &Path) -> eyre::Result<()> {
    if is_development_target_exe(path) {
        eyre::bail!(
            "Refusing to install the machine service from a Cargo build output path: {}. \
             Build and invoke the real binary instead, for example via the repo's install.ps1 workflow.",
            path.display()
        );
    }
    Ok(())
}

#[derive(Debug)]
pub struct ServiceQueryError {
    pub service_name: String,
    pub source: WindowsError,
}

impl ServiceQueryError {
    #[must_use]
    pub fn is_access_denied(&self) -> bool {
        self.source.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
    }
}

impl std::fmt::Display for ServiceQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Failed querying Windows service {}: {}",
            self.service_name, self.source
        )
    }
}

impl std::error::Error for ServiceQueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsServiceState {
    Missing,
    Stopped,
    StartPending,
    Running,
    StopPending,
    Unknown(u32),
}

impl WindowsServiceState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Stopped => "stopped",
            Self::StartPending => "start-pending",
            Self::Running => "running",
            Self::StopPending => "stop-pending",
            Self::Unknown(_) => "unknown",
        }
    }
}

#[must_use]
fn map_service_current_state(state: SERVICE_STATUS_CURRENT_STATE) -> WindowsServiceState {
    match state {
        SERVICE_START_PENDING => WindowsServiceState::StartPending,
        SERVICE_RUNNING => WindowsServiceState::Running,
        SERVICE_STOP_PENDING => WindowsServiceState::StopPending,
        SERVICE_STOPPED => WindowsServiceState::Stopped,
        other => WindowsServiceState::Unknown(other.0),
    }
}

#[must_use]
pub fn is_development_target_exe(path: &Path) -> bool {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>()
        .windows(2)
        .any(|pair| pair[0] == "target" && (pair[1] == "debug" || pair[1] == "release"))
}

/// Register the daemon service, pointing the SCM at the admin-owned binary copy.
///
/// # Errors
///
/// Returns an error if the service cannot be registered or configured through the SCM APIs.
pub fn install_windows_service(service_exe: &Path, config: &MachineConfig) -> eyre::Result<()> {
    reject_development_target_exe(service_exe)?;
    if !matches!(
        query_service_state(&config.service_name)?,
        WindowsServiceState::Missing
    ) {
        eyre::bail!(
            "Service {} is already installed. Run `{}` first.",
            config.service_name,
            RecoveryCommand::Uninstall.render()?
        );
    }

    let binary_path = format!("\"{}\" service run --service", service_exe.display());
    // SAFETY: Null machine/database names select the local default SCM database and the returned
    // handle is wrapped in `Owned` for `CloseServiceHandle` cleanup.
    let manager = unsafe {
        Owned::new(
            OpenSCManagerW(
                PCWSTR::null(),
                PCWSTR::null(),
                SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE,
            )
            .wrap_err("Failed opening the Windows service control manager")?,
        )
    };
    let service_name_wide = config.service_name.as_str().easy_pcwstr()?;
    let binary_path_wide = binary_path.as_str().easy_pcwstr()?;
    let local_system = "LocalSystem".easy_pcwstr()?;
    // SAFETY: All wide strings are NUL-terminated and live for the duration of the call, and the
    // returned service handle is wrapped in `Owned` for automatic cleanup.
    let service = unsafe {
        Owned::new(
            CreateServiceW(
                *manager,
                service_name_wide.as_ref(),
                service_name_wide.as_ref(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_DEMAND_START,
                SERVICE_ERROR_NORMAL,
                binary_path_wide.as_ref(),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                local_system.as_ref(),
                PCWSTR::null(),
            )
            .wrap_err_with(|| {
                format!(
                    "Failed creating Windows service {} through the SCM",
                    config.service_name
                )
            })?,
        )
    };
    configure_service_metadata(*service, config)?;
    Ok(())
}

/// Update an existing service registration in place.
///
/// This migrates services registered against an older, user-writable binary path
/// (for example `CARGO_HOME\bin`) to the admin-owned service copy without deleting
/// and recreating the service.
///
/// # Errors
///
/// Returns an error if the service is missing or cannot be reconfigured.
pub fn update_windows_service(
    service_name: &str,
    service_exe: &Path,
    config: &MachineConfig,
) -> eyre::Result<()> {
    reject_development_target_exe(service_exe)?;
    // SAFETY: Null machine/database names select the local default SCM database and the returned
    // handle is wrapped in `Owned` for `CloseServiceHandle` cleanup.
    let manager = unsafe {
        Owned::new(
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .wrap_err("Failed opening the Windows service control manager")?,
        )
    };
    let service_name_wide = service_name.easy_pcwstr()?;
    // SAFETY: `service_name_wide` is NUL-terminated and lives across the call; the returned
    // handle is wrapped in `Owned` for automatic cleanup.
    let service = match unsafe {
        OpenServiceW(*manager, service_name_wide.as_ref(), SERVICE_ALL_ACCESS)
    } {
        // SAFETY: The opened handle is valid on success and `Owned` ensures cleanup.
        Ok(service) => unsafe { Owned::new(service) },
        Err(error) if error.code() == HRESULT::from_win32(ERROR_SERVICE_DOES_NOT_EXIST.0) => {
            eyre::bail!(
                "Service {service_name} is not installed. Run `teamy-mft install --daemon` first."
            );
        }
        Err(error) => {
            return Err(error)
                .wrap_err_with(|| format!("Failed opening Windows service {service_name}"));
        }
    };

    let binary_path = format!("\"{}\" service run --service", service_exe.display());
    let binary_path_wide = binary_path.as_str().easy_pcwstr()?;
    // SAFETY: The binary path is NUL-terminated and lives across the call. Null optional strings
    // and SERVICE_NO_CHANGE values leave every unrelated service setting untouched.
    unsafe {
        ChangeServiceConfigW(
            *service,
            ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
            SERVICE_START_TYPE(SERVICE_NO_CHANGE),
            SERVICE_ERROR(SERVICE_NO_CHANGE),
            binary_path_wide.as_ref(),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    }
    .wrap_err_with(|| format!("Failed updating binary path for Windows service {service_name}"))?;
    configure_service_metadata(*service, config)?;
    Ok(())
}

fn configure_service_metadata(service: SC_HANDLE, config: &MachineConfig) -> eyre::Result<()> {
    configure_service_description(service, &config.service_name)?;
    configure_service_sid_and_privileges(service, &config.service_name)?;
    apply_service_security_descriptor(service, config)
}

fn configure_service_description(service: SC_HANDLE, service_name: &str) -> eyre::Result<()> {
    let description_text = "Privileged NTFS sync/query daemon for teamy-mft".easy_pcwstr()?;
    let description = SERVICE_DESCRIPTIONW {
        // SAFETY: `description_text` owns a live NUL-terminated buffer for the duration of the
        // API call below, and Windows only borrows this string while updating service metadata.
        lpDescription: unsafe { PWSTR(description_text.as_ptr().0.cast_mut()) },
    };
    // SAFETY: `service` is a valid SCM handle and `description` points at a live, NUL-terminated
    // buffer for the duration of the call.
    unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_DESCRIPTION,
            Some(std::ptr::from_ref(&description).cast::<c_void>()),
        )
    }
    .wrap_err_with(|| format!("Failed setting description for Windows service {service_name}"))?;
    Ok(())
}

fn configure_service_sid_and_privileges(
    service: SC_HANDLE,
    service_name: &str,
) -> eyre::Result<()> {
    let sid_info = SERVICE_SID_INFO {
        dwServiceSidType: SERVICE_SID_TYPE_UNRESTRICTED,
    };
    // SAFETY: `service` is valid and `sid_info` is a live struct for the duration of the call.
    unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_SERVICE_SID_INFO,
            Some(std::ptr::from_ref(&sid_info).cast::<c_void>()),
        )
    }
    .wrap_err_with(|| {
        format!("Failed configuring service SID for Windows service {service_name}")
    })?;

    let mut privileges = encode_multi_sz(required_service_privileges());
    let privileges_info = SERVICE_REQUIRED_PRIVILEGES_INFOW {
        pmszRequiredPrivileges: PWSTR(privileges.as_mut_ptr()),
    };
    // SAFETY: `service` is valid, `privileges_info` points at a live MULTI_SZ buffer for the
    // duration of the call, and Windows only reads the buffer.
    unsafe {
        ChangeServiceConfig2W(
            service,
            SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO,
            Some(std::ptr::from_ref(&privileges_info).cast::<c_void>()),
        )
    }
    .wrap_err_with(|| {
        format!("Failed configuring required privileges for Windows service {service_name}")
    })?;
    Ok(())
}

fn apply_service_security_descriptor(
    service: SC_HANDLE,
    config: &MachineConfig,
) -> eyre::Result<()> {
    let sddl = service_sddl(&config.owner_sid);
    let sddl = sddl.easy_pcwstr()?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: The input SDDL buffer is NUL-terminated and Windows initializes `descriptor` on
    // success. `descriptor` is released via `LocalFreeSecurityDescriptor`.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ref(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            None,
        )
        .wrap_err_with(|| {
            format!(
                "Failed building security descriptor for Windows service {}",
                config.service_name
            )
        })?;
    };
    let descriptor_guard = LocalFreeSecurityDescriptor(descriptor);
    // SAFETY: `service` is a valid SCM handle and `descriptor_guard` owns a valid security
    // descriptor until after the call returns.
    unsafe { SetServiceObjectSecurity(service, DACL_SECURITY_INFORMATION, descriptor_guard.0) }
        .wrap_err_with(|| {
            format!(
                "Failed applying security descriptor to Windows service {}",
                config.service_name
            )
        })?;
    Ok(())
}

/// Stage `source_exe` into the admin-owned service directory and atomically replace
/// `destination`.
///
/// The caller supplies the protection function so tests can exercise staging and
/// replacement in disposable directories without touching the live service ACL.
///
/// # Errors
///
/// Returns an error if the destination path crosses a reparse point, copying fails,
/// protection fails, or the atomic replacement fails.
pub fn stage_service_binary(
    source_exe: &Path,
    service_bin_dir: &Path,
    destination: &Path,
    protect: impl FnOnce(&Path) -> eyre::Result<()>,
) -> eyre::Result<()> {
    if source_exe == destination {
        return Ok(());
    }
    verify_no_reparse_point_in_path(service_bin_dir)?;
    std::fs::create_dir_all(service_bin_dir).wrap_err_with(|| {
        format!(
            "Failed creating service binary directory {}",
            service_bin_dir.display()
        )
    })?;
    verify_no_reparse_point_in_path(service_bin_dir)?;

    let mut source = std::fs::File::open(source_exe).wrap_err_with(|| {
        format!(
            "Failed opening service binary source {}",
            source_exe.display()
        )
    })?;
    let mut staged = tempfile::Builder::new()
        .prefix(".teamy-mft-service-")
        .tempfile_in(service_bin_dir)
        .wrap_err_with(|| {
            format!(
                "Failed creating service binary staging file in {}",
                service_bin_dir.display()
            )
        })?;
    std::io::copy(&mut source, staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    protect(staged.path())?;
    staged.persist(destination).map_err(|error| {
        eyre::eyre!(
            "Failed atomically replacing {}: {}",
            destination.display(),
            error.error
        )
    })?;
    Ok(())
}

/// Remove the installed service binary and its directory when empty.
///
/// Missing files and directories are treated as already clean so uninstall is idempotent.
///
/// # Errors
///
/// Returns an error if an existing binary cannot be removed or the directory is
/// non-empty for a reason other than retaining cache contents.
pub fn remove_service_binary(service_bin_dir: &Path, installed_exe: &Path) -> eyre::Result<()> {
    match std::fs::remove_file(installed_exe) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| {
                format!("Failed removing service binary {}", installed_exe.display())
            });
        }
    }
    match std::fs::remove_dir(service_bin_dir) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| {
                format!(
                    "Failed removing service binary directory {}",
                    service_bin_dir.display()
                )
            });
        }
    }
    Ok(())
}

/// # Errors
///
/// Returns an error if the service cannot be stopped or deleted.
pub fn uninstall_windows_service(service_name: &str) -> eyre::Result<()> {
    if !matches!(
        query_service_state(service_name)?,
        WindowsServiceState::Missing
    ) {
        let _ = stop_service_if_running(service_name);
        // SAFETY: Null machine/database names select the local default SCM database and the returned
        // handle is wrapped in `Owned` for `CloseServiceHandle` cleanup.
        let manager = unsafe {
            Owned::new(
                OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                    .wrap_err("Failed opening the Windows service control manager")?,
            )
        };
        let service_name_wide = service_name.easy_pcwstr()?;
        // SAFETY: `service_name_wide` is NUL-terminated and lives across the call; the returned
        // handle is wrapped in `Owned` for automatic cleanup.
        let service = unsafe {
            Owned::new(
                OpenServiceW(*manager, service_name_wide.as_ref(), SERVICE_ALL_ACCESS)
                    .wrap_err_with(|| format!("Failed opening Windows service {service_name}"))?,
            )
        };
        // SAFETY: `service` is a live handle opened from the SCM above.
        if let Err(error) = unsafe { DeleteService(*service) }
            && error.code() != HRESULT::from_win32(ERROR_SERVICE_MARKED_FOR_DELETE.0)
        {
            return Err(error)
                .wrap_err_with(|| format!("Failed deleting Windows service {service_name}"));
        }
        wait_for_missing(service_name, std::time::Duration::from_secs(10))?;
    }
    remove_service_binary(&service_bin_dir(), &installed_service_exe_path())?;
    Ok(())
}

/// # Errors
///
/// Returns an error if the service state cannot be queried.
pub fn query_service_state(service_name: &str) -> eyre::Result<WindowsServiceState> {
    // SAFETY: Null machine/database names select the local default SCM database and the returned
    // handle is wrapped in `Owned` for `CloseServiceHandle` cleanup.
    let manager = unsafe {
        Owned::new(
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .wrap_err("Failed opening the Windows service control manager")?,
        )
    };
    let service_name_wide = service_name.easy_pcwstr()?;
    // SAFETY: `service_name_wide` is NUL-terminated and lives across the call.
    let service =
        match unsafe { OpenServiceW(*manager, service_name_wide.as_ref(), SERVICE_QUERY_STATUS) } {
            // SAFETY: The opened handle is valid on success and `Owned` ensures cleanup.
            Ok(service) => unsafe { Owned::new(service) },
            Err(error) if error.code() == HRESULT::from_win32(ERROR_SERVICE_DOES_NOT_EXIST.0) => {
                return Ok(WindowsServiceState::Missing);
            }
            Err(error) => {
                return Err(ServiceQueryError {
                    service_name: service_name.to_owned(),
                    source: error,
                }
                .into());
            }
        };

    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut bytes_needed = 0;
    // SAFETY: `status` is a POD buffer, and we expose its exact byte span for the API to fill in
    // place.
    let status_buffer = unsafe {
        std::slice::from_raw_parts_mut(
            std::ptr::from_mut(&mut status).cast::<u8>(),
            std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
        )
    };
    // SAFETY: `service` is valid, `status_buffer` points at writable storage of the documented
    // size, and `bytes_needed` points at writable storage for the returned byte count.
    if let Err(error) = unsafe {
        QueryServiceStatusEx(
            *service,
            SC_STATUS_PROCESS_INFO,
            Some(status_buffer),
            &raw mut bytes_needed,
        )
    } {
        return Err(ServiceQueryError {
            service_name: service_name.to_owned(),
            source: error,
        }
        .into());
    }

    Ok(map_service_current_state(status.dwCurrentState))
}

#[must_use]
pub fn is_service_query_access_denied(error: &eyre::Report) -> bool {
    error
        .chain()
        .filter_map(|source| source.downcast_ref::<ServiceQueryError>())
        .any(ServiceQueryError::is_access_denied)
}

/// # Errors
///
/// Returns an error if the service cannot be started.
pub fn start_service_if_needed(service_name: &str) -> eyre::Result<()> {
    match query_service_state(service_name)? {
        WindowsServiceState::Running | WindowsServiceState::StartPending => return Ok(()),
        WindowsServiceState::Missing => {
            eyre::bail!("Service {} is not installed", service_name);
        }
        WindowsServiceState::StopPending => {
            wait_for_stopped(service_name, std::time::Duration::from_secs(10))?;
        }
        WindowsServiceState::Stopped | WindowsServiceState::Unknown(_) => {}
    }

    tracing::info!(service_name, "Starting daemon service from client");
    // SAFETY: Null machine/database names select the local default SCM database and the returned
    // handle is wrapped in `Owned` for `CloseServiceHandle` cleanup.
    let manager = unsafe {
        Owned::new(
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .wrap_err("Failed opening the Windows service control manager")?,
        )
    };
    let service_name_wide = service_name.easy_pcwstr()?;
    // SAFETY: `service_name_wide` is NUL-terminated and lives across the call; the returned
    // handle is wrapped in `Owned` for automatic cleanup.
    let service = unsafe {
        Owned::new(
            OpenServiceW(*manager, service_name_wide.as_ref(), SERVICE_START)
                .wrap_err_with(|| format!("Failed opening Windows service {service_name}"))?,
        )
    };
    // SAFETY: `service` is a valid SCM handle and we intentionally pass no service arguments.
    if let Err(error) = unsafe { StartServiceW(*service, None) }
        && error.code() != HRESULT::from_win32(ERROR_SERVICE_ALREADY_RUNNING.0)
    {
        return Err(error)
            .wrap_err_with(|| format!("Failed starting Windows service {service_name}"));
    }

    wait_for_running(service_name, std::time::Duration::from_secs(10))?;
    tracing::info!(service_name, "Daemon service reached running state");
    Ok(())
}

/// # Errors
///
/// Returns an error if the service cannot be stopped.
pub fn stop_service_if_running(service_name: &str) -> eyre::Result<bool> {
    match query_service_state(service_name)? {
        WindowsServiceState::Running | WindowsServiceState::StartPending => {}
        WindowsServiceState::StopPending => {
            wait_for_stopped(service_name, std::time::Duration::from_secs(10))?;
            return Ok(true);
        }
        WindowsServiceState::Stopped
        | WindowsServiceState::Missing
        | WindowsServiceState::Unknown(_) => return Ok(false),
    }

    // SAFETY: Null machine/database names select the local default SCM database and the returned
    // handle is wrapped in `Owned` for `CloseServiceHandle` cleanup.
    let manager = unsafe {
        Owned::new(
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .wrap_err("Failed opening the Windows service control manager")?,
        )
    };
    let service_name_wide = service_name.easy_pcwstr()?;
    // SAFETY: `service_name_wide` is NUL-terminated and lives across the call; the returned
    // handle is wrapped in `Owned` for automatic cleanup.
    let service = unsafe {
        Owned::new(
            OpenServiceW(*manager, service_name_wide.as_ref(), SERVICE_STOP)
                .wrap_err_with(|| format!("Failed opening Windows service {service_name}"))?,
        )
    };
    let mut status = SERVICE_STATUS::default();
    // SAFETY: `service` is a valid SCM handle and `status` points at writable storage for the
    // control API to populate.
    if let Err(error) = unsafe { ControlService(*service, SERVICE_CONTROL_STOP, &raw mut status) }
        && error.code() != HRESULT::from_win32(ERROR_SERVICE_NOT_ACTIVE.0)
    {
        return Err(error)
            .wrap_err_with(|| format!("Failed stopping Windows service {service_name}"));
    }

    wait_for_stopped(service_name, std::time::Duration::from_secs(10))?;
    Ok(true)
}

fn wait_for_running(service_name: &str, timeout: std::time::Duration) -> eyre::Result<()> {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        match query_service_state(service_name)? {
            WindowsServiceState::Running => return Ok(()),
            WindowsServiceState::Missing => {
                eyre::bail!("Service {} disappeared while starting", service_name);
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(150)),
        }
    }
    eyre::bail!(
        "Timed out waiting for {} to enter running state",
        service_name
    );
}

/// # Errors
///
/// Returns an error if the service does not reach the stopped state before `timeout`.
pub fn wait_for_stopped(service_name: &str, timeout: std::time::Duration) -> eyre::Result<()> {
    wait_for_stopped_with(
        service_name,
        timeout,
        std::time::Duration::from_millis(100),
        || query_service_state(service_name),
    )
}

fn wait_for_stopped_with<F>(
    service_name: &str,
    timeout: std::time::Duration,
    poll_interval: std::time::Duration,
    mut query_state: F,
) -> eyre::Result<()>
where
    F: FnMut() -> eyre::Result<WindowsServiceState>,
{
    let start = std::time::Instant::now();
    loop {
        match query_state()? {
            WindowsServiceState::Stopped | WindowsServiceState::Missing => return Ok(()),
            WindowsServiceState::Running
            | WindowsServiceState::StartPending
            | WindowsServiceState::StopPending
            | WindowsServiceState::Unknown(_) => {
                if start.elapsed() >= timeout {
                    eyre::bail!("Timed out waiting for {} to stop", service_name);
                }
                std::thread::sleep(poll_interval);
            }
        }
    }
}

fn wait_for_missing(service_name: &str, timeout: std::time::Duration) -> eyre::Result<()> {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if matches!(
            query_service_state(service_name)?,
            WindowsServiceState::Missing
        ) {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }

    eyre::bail!(
        "Timed out waiting for {} to be deleted from the service manager",
        service_name
    );
}

struct LocalFreeSecurityDescriptor(PSECURITY_DESCRIPTOR);

impl Drop for LocalFreeSecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: The descriptor came from `ConvertStringSecurityDescriptorToSecurityDescriptorW`
            // and must be released with `LocalFree`.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0.cast()))) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ServiceQueryError;
    use super::WindowsServiceState;
    use super::encode_multi_sz;
    use super::is_development_target_exe;
    use super::map_service_current_state;
    use super::remove_service_binary;
    use super::required_service_privileges;
    use super::stage_service_binary;
    use super::wait_for_stopped_with;
    use std::path::Path;
    use std::time::Duration;
    use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
    use windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
    use windows::Win32::System::Services::SERVICE_RUNNING;
    use windows::Win32::System::Services::SERVICE_START_PENDING;
    use windows::Win32::System::Services::SERVICE_STOP_PENDING;
    use windows::Win32::System::Services::SERVICE_STOPPED;
    use windows::core::Error as WindowsError;
    use windows::core::HRESULT;

    #[test]
    fn maps_stop_pending_distinct_from_stopped() {
        assert_eq!(
            map_service_current_state(SERVICE_START_PENDING),
            WindowsServiceState::StartPending
        );
        assert_eq!(
            map_service_current_state(SERVICE_RUNNING),
            WindowsServiceState::Running
        );
        assert_eq!(
            map_service_current_state(SERVICE_STOP_PENDING),
            WindowsServiceState::StopPending
        );
        assert_eq!(
            map_service_current_state(SERVICE_STOPPED),
            WindowsServiceState::Stopped
        );
    }

    #[test]
    fn wait_for_stopped_waits_through_stop_pending_until_stopped() -> eyre::Result<()> {
        let mut states = [
            WindowsServiceState::Running,
            WindowsServiceState::StopPending,
            WindowsServiceState::StopPending,
            WindowsServiceState::Stopped,
        ]
        .into_iter();
        let mut polls = 0usize;
        wait_for_stopped_with(
            "teamy-mft-daemon",
            Duration::from_secs(1),
            Duration::from_millis(1),
            || {
                polls += 1;
                Ok(states.next().unwrap_or(WindowsServiceState::Stopped))
            },
        )?;
        assert_eq!(polls, 4);
        Ok(())
    }

    #[test]
    fn detects_cargo_debug_and_release_exes() {
        assert!(is_development_target_exe(Path::new(
            r"G:\repo\target\debug\teamy-mft.exe"
        )));
        assert!(is_development_target_exe(Path::new(
            r"G:\repo\target\release\teamy-mft.exe"
        )));
    }

    #[test]
    fn rejects_non_cargo_target_paths() {
        assert!(!is_development_target_exe(Path::new(
            r"C:\Program Files\teamy-mft\teamy-mft.exe"
        )));
        assert!(!is_development_target_exe(Path::new(
            r"G:\repo\target\profile\teamy-mft.exe"
        )));
    }

    #[test]
    fn detects_access_denied_service_query_errors() {
        let error = ServiceQueryError {
            service_name: String::from("teamy-mft-daemon"),
            source: WindowsError::from_hresult(HRESULT::from_win32(ERROR_ACCESS_DENIED.0)),
        };

        assert!(error.is_access_denied());
    }

    #[test]
    fn ignores_non_access_denied_service_query_errors() {
        let error = ServiceQueryError {
            service_name: String::from("teamy-mft-daemon"),
            source: WindowsError::from_hresult(HRESULT::from_win32(ERROR_SERVICE_DOES_NOT_EXIST.0)),
        };

        assert!(!error.is_access_denied());
    }

    #[test]
    fn required_privileges_are_the_least_privilege_set() {
        assert_eq!(
            required_service_privileges(),
            &[
                "SeBackupPrivilege",
                "SeRestorePrivilege",
                "SeSecurityPrivilege",
                "SeManageVolumePrivilege",
                "SeChangeNotifyPrivilege",
            ]
        );
        for stripped in [
            "SeTcbPrivilege",
            "SeDebugPrivilege",
            "SeImpersonatePrivilege",
            "SeAssignPrimaryTokenPrivilege",
            "SeLoadDriverPrivilege",
            "SeTakeOwnershipPrivilege",
        ] {
            assert!(!required_service_privileges().contains(&stripped));
        }
    }

    #[test]
    fn multi_sz_encoding_is_double_nul_terminated() {
        let encoded = encode_multi_sz(&["SeBackupPrivilege", "SeRestorePrivilege"]);
        let expected = "SeBackupPrivilege\0SeRestorePrivilege\0\0"
            .encode_utf16()
            .collect::<Vec<_>>();
        assert_eq!(encoded, expected);
    }

    #[test]
    fn stages_replaces_and_removes_service_binary() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let bin_dir = root.path().join("bin");
        let destination = bin_dir.join("teamy-mft.exe");
        let first = root.path().join("first.exe");
        std::fs::write(&first, b"first")?;

        stage_service_binary(&first, &bin_dir, &destination, |_path| Ok(()))?;
        assert_eq!(std::fs::read(&destination)?, b"first");

        let second = root.path().join("second.exe");
        std::fs::write(&second, b"second")?;
        stage_service_binary(&second, &bin_dir, &destination, |_path| Ok(()))?;
        assert_eq!(std::fs::read(&destination)?, b"second");

        remove_service_binary(&bin_dir, &destination)?;
        assert!(!destination.exists());
        assert!(!bin_dir.exists());

        remove_service_binary(&bin_dir, &destination)?;
        Ok(())
    }

    #[test]
    fn staging_skips_when_source_is_the_installed_binary() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let bin_dir = root.path().join("bin");
        std::fs::create_dir(&bin_dir)?;
        let destination = bin_dir.join("teamy-mft.exe");
        std::fs::write(&destination, b"installed")?;

        stage_service_binary(&destination, &bin_dir, &destination, |_path| Ok(()))?;
        assert_eq!(std::fs::read(&destination)?, b"installed");
        Ok(())
    }

    #[test]
    fn cleanup_keeps_a_non_empty_service_directory() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let bin_dir = root.path().join("bin");
        std::fs::create_dir(&bin_dir)?;
        std::fs::write(bin_dir.join("unrelated.log"), b"keep")?;

        remove_service_binary(&bin_dir, &bin_dir.join("teamy-mft.exe"))?;
        assert!(bin_dir.exists());
        Ok(())
    }
}
