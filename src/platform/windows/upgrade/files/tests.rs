use super::*;

struct Fixture {
    root: PathBuf,
    source: PathBuf,
    target: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("upgrade test {}", uuid::Uuid::new_v4()));
        let source = root.join("package");
        let target = root.join("installed");
        fs::create_dir_all(source.join("data")).unwrap();
        fs::create_dir_all(target.join("data")).unwrap();
        fs::write(source.join("setup.exe"), "new exe").unwrap();
        fs::write(source.join("librustdesk.dll"), "new lib").unwrap();
        fs::write(source.join("data/app.so"), "new UI").unwrap();
        fs::write(source.join("plugin.dll"), "new plugin").unwrap();
        fs::write(target.join("RustAdmin.exe"), "old exe").unwrap();
        fs::write(target.join("librustdesk.dll"), "old lib").unwrap();
        fs::write(target.join("data/app.so"), "old UI").unwrap();
        fs::write(target.join("driver.sys"), "existing driver").unwrap();
        Self {
            root,
            source,
            target,
        }
    }

    fn stage(&self) -> Result<Bundle> {
        Bundle::stage(
            &self.source.join("setup.exe"),
            &self.target.join("RustAdmin.exe"),
            None,
            false,
        )
    }

    fn assert_original(&self) {
        self.assert_file("RustAdmin.exe", "old exe");
        self.assert_file("librustdesk.dll", "old lib");
        self.assert_file("data/app.so", "old UI");
        self.assert_file("driver.sys", "existing driver");
        assert!(!self.target.join("plugin.dll").exists());
    }

    fn assert_file(&self, name: &str, expected: &str) {
        assert_eq!(
            fs::read_to_string(self.target.join(name)).unwrap(),
            expected
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn publishes_only_after_full_bundle_is_installed() {
    let f = Fixture::new();
    let mut published = false;
    let mut bundle = f.stage().unwrap();
    f.assert_original();
    bundle
        .apply(Duration::ZERO, || {
            f.assert_file("RustAdmin.exe", "new exe");
            f.assert_file("librustdesk.dll", "new lib");
            f.assert_file("data/app.so", "new UI");
            f.assert_file("plugin.dll", "new plugin");
            f.assert_file("driver.sys", "existing driver");
            assert!(!f.target.join("setup.exe").exists());
            published = true;
            Ok(())
        })
        .unwrap();
    assert!(published);
    drop(bundle);
    assert!(!f.target.join(WORK_DIR).exists());
}

#[test]
fn locked_native_library_prevents_any_install_or_publication() {
    let f = Fixture::new();
    let mut bundle = f.stage().unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(f.target.join("librustdesk.dll"))
        .unwrap();
    let err = bundle
        .apply(Duration::ZERO, || panic!("published despite lock"))
        .unwrap_err();
    assert!(err.to_string().contains("librustdesk.dll"));
    drop(lock);
    f.assert_original();
}

#[test]
fn waits_for_a_transient_lock_before_committing() {
    let f = Fixture::new();
    let mut bundle = f.stage().unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(f.target.join("librustdesk.dll"))
        .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        drop(lock);
    });
    bundle.apply(Duration::from_secs(5), || Ok(())).unwrap();
    release.join().unwrap();
    f.assert_file("librustdesk.dll", "new lib");
}

#[test]
fn same_size_corruption_rolls_back_exe_dll_and_flutter_data() {
    let f = Fixture::new();
    let mut bundle = f.stage().unwrap();
    let change = bundle
        .changes
        .iter()
        .find(|c| c.target.ends_with("librustdesk.dll"))
        .unwrap();
    fs::write(&change.replacement.as_ref().unwrap().0, "bad lib").unwrap();
    let err = bundle
        .apply(Duration::ZERO, || panic!("published corrupt installation"))
        .unwrap_err();
    assert!(err.to_string().contains("SHA-256 mismatch"));
    assert!(!bundle.recovery_required);
    f.assert_original();
}

#[test]
fn failed_last_move_restores_already_replaced_files() {
    let f = Fixture::new();
    let mut bundle = f.stage().unwrap();
    let last = bundle.changes.last().unwrap();
    fs::remove_file(&last.replacement.as_ref().unwrap().0).unwrap();
    assert!(bundle
        .apply(Duration::ZERO, || panic!("published partial installation"))
        .is_err());
    f.assert_original();
}

#[test]
fn failed_metadata_write_restores_broker_and_custom_metadata() {
    let f = Fixture::new();
    fs::write(f.root.join("broker.exe"), "new broker").unwrap();
    fs::write(f.target.join("broker.exe"), "old broker").unwrap();
    fs::write(f.target.join("meta.toml"), "custom").unwrap();
    let mut bundle = Bundle::stage(
        &f.source.join("setup.exe"),
        &f.target.join("RustAdmin.exe"),
        Some((&f.root.join("broker.exe"), "broker.exe")),
        true,
    )
    .unwrap();
    let err = bundle
        .apply(Duration::ZERO, || {
            f.assert_file("broker.exe", "new broker");
            assert!(!f.target.join("meta.toml").exists());
            bail!("registry write failed")
        })
        .unwrap_err();
    assert_eq!(err.to_string(), "registry write failed");
    f.assert_original();
    f.assert_file("broker.exe", "old broker");
    f.assert_file("meta.toml", "custom");
}

#[test]
fn staging_rejects_conflicts_and_overlapping_trees() {
    let f = Fixture::new();
    let first = f.stage().unwrap();
    assert!(f.stage().is_err());
    drop(first);
    assert!(Bundle::stage(
        &f.source.join("setup.exe"),
        &f.source.join("data/RustAdmin.exe"),
        None,
        false
    )
    .is_err());
    fs::write(f.source.join("rustadmin.exe"), "ambiguous").unwrap();
    assert!(f.stage().is_err());
    assert!(!f.target.join(WORK_DIR).exists());
    f.assert_original();
}

#[test]
fn failed_rollback_keeps_named_backups_for_recovery() {
    let f = Fixture::new();
    let mut bundle = f.stage().unwrap();
    let mut lock = None;
    let result = bundle.apply(Duration::ZERO, || {
        lock = Some(
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(f.target.join("librustdesk.dll"))?,
        );
        bail!("simulated failure after verification")
    });
    assert!(result.is_err());
    assert!(bundle.recovery_required);
    drop(bundle);
    drop(lock);
    f.assert_file(".rustadmin-upgrade/backup/librustdesk.dll", "old lib");
    f.assert_file("RustAdmin.exe", "old exe");
    f.assert_file("data/app.so", "old UI");
    assert!(f.stage().is_err());
}

#[test]
fn stops_only_the_installed_copy_of_a_running_image() {
    use std::process::{Command, Stdio};

    let f = Fixture::new();
    let name = format!("upgrade-test-{}.exe", uuid::Uuid::new_v4());
    let installed = f.target.join(&name);
    let portable = f.source.join(&name);
    let spawn = |path: &Path| {
        // A command interpreter with no commands and an open input pipe stays
        // alive until terminated or its input closes. Neither copy is elevated.
        fs::copy(std::env::var_os("ComSpec").unwrap(), path).unwrap();
        Command::new(path)
            .args(["/D", "/Q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut first = spawn(&installed);
    let mut second = spawn(&portable);
    let result = super::super::stop_installed_processes(&installed, &f.target.join("broker.exe"));
    let stopped = first.try_wait().unwrap().is_some();
    let untouched = second.try_wait().unwrap().is_none();
    for mut child in [first, second] {
        drop(child.stdin.take());
        child.wait().unwrap();
    }
    result.unwrap();
    assert!(stopped);
    assert!(untouched);
}

#[test]
#[ignore = "set RUSTADMIN_TEST_OLD_ZIP and RUSTADMIN_TEST_NEW_ZIP to Windows release archives"]
fn upgrade_release_archives_in_isolation() -> Result<()> {
    let f = Fixture::new();
    let old = f.root.join("old release");
    let new = f.root.join("new release");
    for (var, dest) in [
        ("RUSTADMIN_TEST_OLD_ZIP", &old),
        ("RUSTADMIN_TEST_NEW_ZIP", &new),
    ] {
        let archive = fs::File::open(std::env::var(var)?)?;
        zip::ZipArchive::new(archive)?.extract(dest)?;
    }
    let mut bundle = Bundle::stage(
        &new.join("rustadmin.exe"),
        &old.join("RustAdmin.exe"),
        None,
        false,
    )?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(old.join("librustdesk.dll"))?;
    let previous = sha256(&old.join("data/app.so"))?;
    assert!(bundle
        .apply(Duration::ZERO, || panic!("published while locked"))
        .is_err());
    assert_eq!(sha256(&old.join("data/app.so"))?, previous);
    drop(lock);
    bundle.apply(Duration::from_secs(5), || Ok(()))?;
    let mut dirs = vec![new.clone()];
    let mut count = 0;
    while let Some(dir) = dirs.pop() {
        for file in fs::read_dir(dir)? {
            let path = file?.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let installed = old.join(path.strip_prefix(&new)?);
                assert_eq!(sha256(&path)?, sha256(&installed)?, "{}", path.display());
                count += 1;
            }
        }
    }
    assert_eq!(count, bundle.changes.len());
    println!("Verified {count} installed release files after retry");
    Ok(())
}
