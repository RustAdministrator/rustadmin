//! The elevated worker takes no paths from the command line. It can only
//! upgrade the registered installation from its own distribution.
use super::*;
use hbb_common::anyhow::Context;
use windows_service::service::Service;

mod files;

const TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const ARG: &str = "--apply-windows-upgrade";
// The Flutter runner also exits with zero if native initialization returns
// early. Require an explicit acknowledgement from the worker.
const APPLIED: i32 = 32001;

pub(super) fn run(debug: bool) -> ResultType<()> {
    if is_root() || is_elevated(None)? {
        return apply();
    }
    let status = runas::Command::new(std::env::current_exe()?)
        .arg(ARG)
        .show(debug)
        .force_prompt(true)
        .status()?;
    if status.code() != Some(APPLIED) {
        bail!(
            "Upgrade cancelled or failed ({status}). See the apply-windows-upgrade log for details"
        );
    }
    Ok(())
}

pub(crate) fn worker() -> ! {
    match apply() {
        Ok(()) => std::process::exit(APPLIED),
        Err(err) => {
            log::error!("Windows upgrade failed: {err:#}");
            std::process::exit(1);
        }
    }
}

fn wait_for_service(service: &Service, expected: ServiceState) -> ResultType<()> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let state = service.query_status()?.current_state;
        if state == expected {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("Service did not reach {expected:?} (last state {state:?})");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn stop_service_if_running(name: &str) -> ResultType<Option<Service>> {
    if !get_service_state()?.running {
        return Ok(None);
    }
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = manager.open_service(
        name,
        ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::STOP,
    )?;
    match service.query_status()?.current_state {
        ServiceState::Stopped => return Ok(None),
        ServiceState::StopPending => {
            wait_for_service(&service, ServiceState::Stopped)?;
            return Ok(None);
        }
        _ => {
            service.stop()?;
            wait_for_service(&service, ServiceState::Stopped)?;
        }
    }
    Ok(Some(service))
}

fn stop_installed_processes(exe: &Path, broker: &Path) -> ResultType<()> {
    use windows::Win32::System::Threading::{TerminateProcess, PROCESS_TERMINATE};

    let deadline = Instant::now() + TIMEOUT;
    let mut system = System::new();
    loop {
        system.refresh_processes();
        let mut found = false;
        for process in system.processes().values() {
            let pid = process.pid().as_u32();
            if pid == std::process::id()
                || ![exe, broker].iter().any(|path| {
                    path.file_name()
                        .is_some_and(|n| n.eq_ignore_ascii_case(process.name()))
                })
            {
                continue;
            }
            // Check and terminate using the same handle. A portable copy or
            // the upgrade window can have exactly the same image name.
            let Ok(handle) = (unsafe {
                WinOpenProcess(
                    WIN_PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                    false,
                    pid,
                )
            }) else {
                // An exited process may already have disappeared. Any remaining
                // file locks will also be checked before the first replacement.
                continue;
            };
            let image = process_image_path(handle, pid);
            let matched = image.as_ref().is_ok_and(|path| {
                path.as_os_str().eq_ignore_ascii_case(exe)
                    || path.as_os_str().eq_ignore_ascii_case(broker)
            });
            unsafe {
                if matched {
                    let _ = TerminateProcess(handle, 1);
                    found = true;
                }
                let _ = WinCloseHandle(handle);
            }
            if matched && Instant::now() >= deadline {
                bail!("Timed out waiting for installed process {pid} to exit");
            }
        }
        if !found {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn publish(subkey: &str, is_msi: Option<bool>, exe: &str, size: u64) -> ResultType<()> {
    let version = crate::VERSION.replace('-', ".");
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or_default());
    let numbers = [parts.next(), parts.next(), parts.next()];
    let size = u32::try_from(size)?;
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    // Keep both uninstall entries at the previous revision if any write fails.
    let transaction = winreg::transaction::Transaction::new()?;
    for key in get_reg_msi_key(subkey, is_msi)
        .iter()
        .map(String::as_str)
        .chain([subkey])
    {
        let path = key
            .strip_prefix("HKEY_LOCAL_MACHINE\\")
            .context("Invalid install key")?;
        let (key, _) = hklm.create_subkey_transacted(path, &transaction)?;
        if !is_msi.unwrap_or(false) {
            key.set_value(
                "DisplayIcon",
                &get_custom_icon("", exe).unwrap_or_else(|| exe.to_owned()),
            )?;
        }
        key.set_value("DisplayVersion", &version)?;
        key.set_value("Version", &version)?;
        key.set_value("BuildDate", &crate::BUILD_DATE)?;
        for (name, value) in ["VersionMajor", "VersionMinor", "VersionBuild"]
            .into_iter()
            .zip(numbers)
        {
            key.set_value(name, &value.unwrap_or_default())?;
        }
        key.set_value("EstimatedSize", &size)?;
        key.set_value("RustAdminRevision", &crate::RUSTADMIN_REVISION)?;
    }
    transaction.commit()?;
    Ok(())
}

fn apply() -> ResultType<()> {
    if config::is_disable_installation() || !(is_root() || is_elevated(None)?) {
        bail!("Upgrade requires installation permission and an administrator token");
    }
    let src = std::env::current_exe()?;
    let (subkey, path, _, exe) = get_install_info();
    if !Path::new(&exe).is_file() {
        bail!("Missing installed executable: {exe}");
    }
    let is_msi = is_msi_installed().ok();
    if paths_equal(&src.to_string_lossy(), &exe) {
        // An in-place metadata refresh has no external payload to copy.
        return publish(&subkey, is_msi, &exe, get_directory_size_kb(&path));
    }

    let source = src.parent().context("Missing upgrade source")?;
    #[cfg(all(feature = "flutter", not(debug_assertions)))]
    for name in ["librustdesk.dll", "flutter_windows.dll", "data/app.so"] {
        if !source.join(name).is_file() {
            bail!("Incomplete Windows upgrade package: missing {name}");
        }
    }
    log::info!(
        "Staging Windows upgrade from {} into {path}",
        source.display()
    );
    let broker = win_topmost_window::INJECTED_PROCESS_EXE;
    let mut files = files::Bundle::stage(
        &src,
        Path::new(&exe),
        Some((Path::new(win_topmost_window::ORIGIN_PROCESS_EXE), broker)),
        is_msi.unwrap_or(true) && crate::is_custom_client(),
    )?;
    let files_size_kb = files.size_kb();
    let name = crate::get_app_name();
    let service = stop_service_if_running(&name)?;
    log::info!(
        "Waiting for installed processes to exit, service stopped by updater: {}",
        service.is_some()
    );
    let result = stop_installed_processes(Path::new(&exe), &Path::new(&path).join(broker))
        .and_then(|_| {
            files.apply(TIMEOUT, || {
                log::info!(
                    "Verified installed files, publishing revision {}",
                    crate::RUSTADMIN_REVISION
                );
                publish(&subkey, is_msi, &exe, files_size_kb)
            })
        });
    if let Some(service) = service {
        // A failed rollback may have left a mixed installation. Never start it.
        if !files.recovery_required {
            let restart = service
                .start::<&str>(&[])
                .map_err(hbb_common::anyhow::Error::from)
                .and_then(|_| wait_for_service(&service, ServiceState::Running));
            if let Err(err) = restart {
                log::error!("Failed to restart the service: {err:#}");
                if result.is_ok() {
                    return Err(err.context("Files verified but service restart failed"));
                }
            }
        }
    }
    result?;
    if is_win_10_or_greater() && remote_printer::is_rd_printer_installed(&name).unwrap_or(false) {
        remote_printer::uninstall_printer(&name);
        allow_err!(remote_printer::install_update_printer(&name));
    }
    Ok(())
}
