use hbb_common::anyhow::{anyhow, bail, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, ErrorKind},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT;

const WORK_DIR: &str = ".rustadmin-upgrade";

fn sha256(path: &Path) -> Result<[u8; 32]> {
    let mut file = fs::File::open(path).with_context(|| format!("Opening {}", path.display()))?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash).with_context(|| format!("Hashing {}", path.display()))?;
    Ok(hash.finalize().into())
}

fn check_path(path: &Path, directory: bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || meta.is_dir() != directory =>
        {
            bail!("Unexpected file type at {}", path.display())
        }
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("Checking {}", path.display())),
    }
}

struct Change {
    target: PathBuf,
    // None means remove the custom MSI metadata file.
    replacement: Option<(PathBuf, [u8; 32])>,
    backup: Option<PathBuf>,
    installed: bool,
}

/// Stage on the destination volume so each rename either succeeds or leaves
/// the original intact. Only files in the payload are replaced.
pub(super) struct Bundle {
    work: PathBuf,
    size: u64,
    changes: Vec<Change>,
    pub(super) recovery_required: bool,
}

impl Bundle {
    pub(super) fn stage(
        source_exe: &Path,
        target_exe: &Path,
        broker: Option<(&Path, &str)>,
        remove_meta: bool,
    ) -> Result<Self> {
        let source = source_exe.parent().context("Missing source directory")?;
        let target = target_exe.parent().context("Missing install directory")?;
        let source_name = source_exe
            .file_name()
            .context("Missing source executable name")?;
        let target_name = target_exe
            .file_name()
            .context("Missing installed executable name")?;
        let src = PathBuf::from(fs::canonicalize(source)?.to_string_lossy().to_lowercase());
        let dst = PathBuf::from(fs::canonicalize(target)?.to_string_lossy().to_lowercase());
        if src.starts_with(&dst) || dst.starts_with(&src) {
            bail!(
                "Upgrade directories overlap: {} and {}",
                source.display(),
                target.display()
            );
        }
        check_path(target, true)?;
        let work = target.join(WORK_DIR);
        // A concurrent upgrade or an interrupted rollback must not be overwritten.
        fs::create_dir(&work).with_context(|| format!("Creating {}", work.display()))?;
        let mut bundle = Self {
            work,
            size: 0,
            changes: Vec::new(),
            recovery_required: false,
        };
        let mut dirs = vec![(source.to_owned(), target.to_owned())];
        while let Some((from, to)) = dirs.pop() {
            check_path(&from, true)?;
            check_path(&to, true)?;
            for entry in fs::read_dir(&from)? {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name();
                let dest = to.join(&name);
                if from == source {
                    if name.eq_ignore_ascii_case(WORK_DIR) {
                        bail!("Reserved upgrade directory in source");
                    }
                    if name.eq_ignore_ascii_case(source_name) {
                        bundle.add(Some(&path), target_exe.to_owned())?;
                        continue;
                    }
                    if name.eq_ignore_ascii_case(target_name) {
                        bail!(
                            "Multiple executables would replace {}",
                            target_exe.display()
                        );
                    }
                    if (remove_meta && name.eq_ignore_ascii_case("meta.toml"))
                        || broker.is_some_and(|(_, n)| name.eq_ignore_ascii_case(n))
                    {
                        continue;
                    }
                }
                if entry.file_type()?.is_dir() {
                    dirs.push((path, dest));
                } else {
                    bundle.add(Some(&path), dest)?;
                }
            }
        }
        if !bundle
            .changes
            .iter()
            .any(|change| change.target == target_exe)
        {
            bail!("Upgrade executable missing from source");
        }
        if let Some((path, name)) = broker {
            bundle.add(Some(path), target.join(name))?;
        }
        if remove_meta {
            bundle.add(None, target.join("meta.toml"))?;
        }
        Ok(bundle)
    }

    fn add(&mut self, source: Option<&Path>, target: PathBuf) -> Result<()> {
        check_path(&target, false)?;
        let replacement = if let Some(source) = source {
            check_path(source, false)?;
            let staged = self.work.join(format!("new-{}", self.changes.len()));
            let hash = sha256(source)?;
            self.size += fs::copy(source, &staged)
                .with_context(|| format!("Staging {}", source.display()))?;
            Some((staged, hash))
        } else {
            None
        };
        self.changes.push(Change {
            target,
            replacement,
            backup: None,
            installed: false,
        });
        Ok(())
    }

    pub(super) fn size_kb(&self) -> u64 {
        self.size / 1024
    }

    fn wait_for_files(&self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        for change in &self.changes {
            loop {
                match fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .share_mode(0)
                    .open(&change.target)
                {
                    Ok(_) => break,
                    Err(e) if e.kind() == ErrorKind::NotFound => break,
                    Err(e)
                        if matches!(e.raw_os_error(), Some(5 | 32 | 33))
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("Cannot replace {}", change.target.display()))
                    }
                }
            }
        }
        Ok(())
    }

    fn replace_and_verify(&mut self) -> Result<()> {
        let install_dir = self.work.parent().context("Missing install directory")?;
        for change in &mut self.changes {
            let dest = &change.target;
            if check_path(dest, false)? {
                let backup = self
                    .work
                    .join("backup")
                    .join(dest.strip_prefix(install_dir)?);
                fs::create_dir_all(backup.parent().context("Missing backup directory")?)?;
                fs::rename(dest, &backup)
                    .with_context(|| format!("Backing up {}", dest.display()))?;
                change.backup = Some(backup);
            }
            if let Some((file, _)) = &change.replacement {
                fs::create_dir_all(dest.parent().context("Missing parent")?)?;
                fs::rename(file, dest).with_context(|| format!("Installing {}", dest.display()))?;
                change.installed = true;
            }
        }
        for change in &self.changes {
            if let Some((_, expected)) = &change.replacement {
                if sha256(&change.target)? != *expected {
                    bail!("SHA-256 mismatch for {}", change.target.display());
                }
            }
        }
        Ok(())
    }

    pub(super) fn apply(
        &mut self,
        timeout: Duration,
        publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.wait_for_files(timeout)?;
        if let Err(error) = self.replace_and_verify().and_then(|_| publish()) {
            for change in self.changes.iter().rev() {
                let restored = if let Some(backup) = &change.backup {
                    fs::rename(backup, &change.target)
                } else if change.installed {
                    fs::remove_file(&change.target)
                } else {
                    continue;
                };
                if let Err(err) = restored {
                    self.recovery_required = true;
                    hbb_common::log::error!(
                        "Unable to restore {}: {}",
                        change.target.display(),
                        err
                    );
                }
            }
            if self.recovery_required {
                return Err(anyhow!(
                    "{error:#}. Rollback failed. Backups retained at {}",
                    self.work.display()
                ));
            }
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for Bundle {
    fn drop(&mut self) {
        if !self.recovery_required {
            if let Err(e) = fs::remove_dir_all(&self.work) {
                hbb_common::log::warn!("Could not clean up {}: {}", self.work.display(), e);
            }
        }
    }
}

#[cfg(test)]
mod tests;
