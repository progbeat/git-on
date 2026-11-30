use std::{
    ffi::CString,
    fs::{self, File},
    io,
    mem::MaybeUninit,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
};

const RUN_LOCK_PREFIX: &str = ".git-on-lock-";

pub fn run_lock(directory: &Path, id: &str) -> PathBuf {
    directory.join(format!("{RUN_LOCK_PREFIX}{id}"))
}

pub fn find_run_lock(directory: &Path) -> io::Result<Option<(PathBuf, String)>> {
    let mut found = None;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(RUN_LOCK_PREFIX))
        else {
            continue;
        };
        if !uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id) {
            continue;
        }
        if found.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ambiguous temporary run lock",
            ));
        }
        found = Some((entry.path(), id.to_owned()));
    }
    Ok(found)
}

pub fn validate_run_lock(path: &Path, lock: &File) -> io::Result<()> {
    let uid = unsafe { libc::geteuid() };
    private_directory(path.parent().unwrap())?;
    let file = lock.metadata()?;
    let entry = fs::symlink_metadata(path)?;
    if !file.is_file()
        || file.uid() != uid
        || file.mode() & 0o077 != 0
        || file.nlink() != 1
        || file.len() != 0
        || !entry.is_file()
        || entry.dev() != file.dev()
        || entry.ino() != file.ino()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid temporary run lock",
        ));
    }
    Ok(())
}

fn private_directory(directory: &Path) -> io::Result<()> {
    let dir = fs::symlink_metadata(directory)?;
    if !dir.is_dir() || dir.uid() != unsafe { libc::geteuid() } || dir.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a private runtime directory",
        ));
    }
    Ok(())
}

pub(crate) fn is_memory_fs(path: &Path) -> bool {
    memory_fs(path).is_some()
}

fn available_memory_fs(path: &Path) -> bool {
    memory_fs(path).is_some_and(has_space)
}

fn has_space(fs: libc::statfs) -> bool {
    (fs.f_blocks == 0 || fs.f_bavail != 0) && (fs.f_files == 0 || fs.f_ffree != 0)
}

fn memory_fs(path: &Path) -> Option<libc::statfs> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut storage = MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), storage.as_mut_ptr()) } != 0 {
        return None;
    }
    let stats = unsafe { storage.assume_init() };
    #[cfg(target_os = "linux")]
    let memory = {
        const RAMFS_MAGIC: u32 = 0x8584_58f6;
        stats.f_type == libc::TMPFS_MAGIC || stats.f_type as u32 == RAMFS_MAGIC
    };
    #[cfg(target_os = "macos")]
    let memory = matches!(
        unsafe { std::ffi::CStr::from_ptr(stats.f_fstypename.as_ptr()) }.to_bytes(),
        b"tmpfs" | b"ramfs"
    );
    memory.then_some(stats)
}

#[derive(Clone, Copy)]
pub(crate) enum Scratch {
    Git,
    Ssh,
}

impl Scratch {
    fn marker(self, run: &Path) -> PathBuf {
        run.join(match self {
            Self::Git => ".native-scratch",
            Self::Ssh => ".ssh-recovery",
        })
    }

    fn name(self, id: &str) -> String {
        let kind = match self {
            Self::Git => "native",
            Self::Ssh => "ssh",
        };
        format!("git-on-{kind}-{id}")
    }
}

/// Native Git and OpenSSH need filesystem paths. Keep their private files on
/// an existing memory filesystem when available, with the run itself as fallback.
pub(crate) fn with_temporary_files<T>(
    run: &Path,
    kind: Scratch,
    prepare: impl Fn(&Path) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    temporary_files_in(
        run,
        kind,
        runtime
            .iter()
            .map(PathBuf::as_path)
            .chain(["/dev/shm", "/shm", "/tmpfs"].map(Path::new)),
        prepare,
    )
}

fn scratch_io_failed(error: &anyhow::Error) -> bool {
    fn unavailable(kind: io::ErrorKind) -> bool {
        matches!(
            kind,
            io::ErrorKind::StorageFull
                | io::ErrorKind::QuotaExceeded
                | io::ErrorKind::PermissionDenied
                | io::ErrorKind::ReadOnlyFilesystem
                | io::ErrorKind::Unsupported
        )
    }
    error.chain().any(|cause| {
        cause.downcast_ref::<io::Error>().is_some_and(|error| {
            unavailable(error.kind())
                || matches!(error.raw_os_error(), Some(libc::ENAMETOOLONG | libc::ELOOP))
        }) || cause
            .downcast_ref::<serde_json::Error>()
            .and_then(serde_json::Error::io_error_kind)
            .is_some_and(unavailable)
            || cause
                .downcast_ref::<git2::Error>()
                .is_some_and(|error| error.class() == git2::ErrorClass::Os)
    })
}

fn temporary_files_in<'a, T>(
    run: &Path,
    kind: Scratch,
    candidates: impl Iterator<Item = &'a Path>,
    prepare: impl Fn(&Path) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let id = match find_run_lock(run) {
        Ok(Some((_, id))) => id,
        Ok(None) => return prepare(run),
        // A caller can create scratch entries in a writable, searchable parent
        // without having permission to list it.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return prepare(run),
        Err(error) => return Err(error.into()),
    };
    if let Some(existing) = external_files(run, kind, &id)? {
        // Keep any helper data already registered for stale-run recovery.
        return match prepare(&existing) {
            Err(error) if scratch_io_failed(&error) => prepare(run),
            result => result,
        };
    }
    let name = kind.name(&id);
    let marker = kind.marker(run);
    for parent in candidates
        .filter(|path| path.is_absolute())
        .filter_map(|path| fs::canonicalize(path).ok())
        .filter(|path| available_memory_fs(path))
    {
        let target = parent.join(&name);
        if !matches!(fs::symlink_metadata(&target), Err(error) if error.kind() == io::ErrorKind::NotFound)
        {
            continue;
        }
        // Link the private namespace before it can contain any files. Cleanup
        // can find it even when invoked with a different environment.
        if std::os::unix::fs::symlink(&target, &marker).is_err() {
            break;
        }
        if fs::DirBuilder::new().mode(0o700).create(&target).is_err() {
            fs::remove_file(&marker)?;
            continue;
        }
        match prepare(&target) {
            Err(error) if scratch_io_failed(&error) => {
                // Try another memory filesystem if this attempt left no
                // files that recovery still needs to know about.
                if fs::remove_dir(&target).is_err() {
                    break;
                }
                fs::remove_file(&marker)?;
            }
            result => return result,
        }
    }
    prepare(run)
}

pub(crate) fn recovery_files(run: &Path) -> io::Result<PathBuf> {
    match fs::symlink_metadata(Scratch::Ssh.marker(run)) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(run.to_path_buf()),
        Err(error) => return Err(error),
    }
    let Some((_, id)) = find_run_lock(run)? else {
        // Older runs kept their SSH identity in the run directory.
        return Ok(run.to_path_buf());
    };
    Ok(external_files(run, Scratch::Ssh, &id)?.unwrap_or_else(|| run.to_path_buf()))
}

pub fn cleanup_native_files(run: &Path, id: &str) -> anyhow::Result<()> {
    for kind in [Scratch::Git, Scratch::Ssh] {
        if let Some(target) = external_files(run, kind, id)? {
            crate::platform::ensure_unmounted(&target)?;
            fs::remove_dir_all(target)?;
        }
    }
    Ok(())
}

fn external_files(run: &Path, kind: Scratch, id: &str) -> io::Result<Option<PathBuf>> {
    let target = match fs::read_link(kind.marker(run)) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let id = uuid::Uuid::parse_str(id)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let name = kind.name(&id.to_string());
    if !target.is_absolute() || target.file_name() != Some(name.as_ref()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid native scratch location",
        ));
    }
    match private_directory(&target) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let parent = target.parent().unwrap();
    if fs::canonicalize(parent)? != parent || !is_memory_fs(parent) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native scratch filesystem changed",
        ));
    }
    Ok(Some(target))
}

#[cfg(test)]
#[test]
fn an_unavailable_memory_filesystem_uses_the_private_run() {
    let run = tempfile::tempdir().unwrap();
    let lock = run_lock(run.path(), &uuid::Uuid::new_v4().to_string());
    File::create(lock).unwrap();
    let pending = run.path().join("not-mounted");
    assert_eq!(
        temporary_files_in(
            run.path(),
            Scratch::Git,
            [pending.as_path()].into_iter(),
            |path| Ok(path.to_path_buf())
        )
        .unwrap(),
        run.path()
    );
    assert_eq!(recovery_files(run.path()).unwrap(), run.path());
    assert!(!Scratch::Git.marker(run.path()).exists());
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn existing_shared_scratch_precedes_the_run_directory() {
    let Ok(parent) = fs::canonicalize("/dev/shm") else {
        return;
    };
    let parent = parent.as_path();
    if !available_memory_fs(parent) {
        return;
    }
    let Ok(run) = tempfile::tempdir_in(parent) else {
        return;
    };
    let id = uuid::Uuid::new_v4().to_string();
    if File::create(run_lock(run.path(), &id)).is_err() || !available_memory_fs(parent) {
        return;
    }
    let chosen = temporary_files_in(
        run.path(),
        Scratch::Git,
        [parent].into_iter(),
        |directory| {
            if directory == run.path() {
                // A tmpfs can allow creating the index symlink while disallowing
                // following it. Keep the existing candidate before this run.
                return Err(io::Error::from_raw_os_error(libc::ELOOP).into());
            }
            Ok(directory.to_path_buf())
        },
    )
    .unwrap();
    cleanup_native_files(run.path(), &id).unwrap();
    assert_eq!(chosen.parent(), Some(parent));
    assert_ne!(chosen, run.path());
}

#[cfg(test)]
#[test]
fn scratch_creation_does_not_require_listing_the_parent() {
    use std::os::unix::fs::PermissionsExt;

    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("scratch-parent");
    fs::DirBuilder::new().mode(0o300).create(&parent).unwrap();
    let listing = fs::read_dir(&parent);
    let scratch = temporary_files_in(&parent, Scratch::Git, std::iter::empty(), |directory| {
        Ok(tempfile::tempdir_in(directory)?)
    });
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(listing.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(scratch.unwrap().path().parent(), Some(parent.as_path()));
}
