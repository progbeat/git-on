//! Explicit exact-object fetches. Git's promisor auto-fetch is never the loader.
use crate::{
    git::{Git, ProcessExitWakeup},
    pack_stream,
    recovery::{with_temporary_files, Scratch},
    transport,
};
use anyhow::{bail, Context, Result};
use git2::{Oid, Repository};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirEntryExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        io::{AsRawFd, FromRawFd},
        net::{SocketAddr, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const SSH_CONTROL_OWNER_FILE: &str = "ssh-control-owner";
const SSH_CONTROL_SOCKET: &str = "ssh-control";
const SHORT_SSH_CONTROL_SOCKET: &str = "ssh";
const SSH_MASTER_MARKER: &str = ".ssh-master";
const SSH_STANDBY_DELAY: Duration = Duration::from_millis(250);
const SSH_STANDBY_CHANNELS: usize = 2;

fn ssh_control_path(run: &Path) -> PathBuf {
    let path = run.join(SSH_CONTROL_SOCKET);
    let mut listener = path.as_os_str().to_os_string();
    // OpenSSH appends a dot and sixteen random characters while binding.
    listener.push(".XXXXXXXXXXXXXXXX");
    if SocketAddr::from_pathname(&listener).is_ok() {
        path
    } else {
        run.join(SHORT_SSH_CONTROL_SOCKET)
    }
}

fn alternate_ssh_control_path(socket: &Path) -> PathBuf {
    socket.with_file_name(if socket.ends_with(SHORT_SSH_CONTROL_SOCKET) {
        SSH_CONTROL_SOCKET
    } else {
        SHORT_SSH_CONTROL_SOCKET
    })
}

fn register_ssh_master_start(run: &Path, socket: &Path) -> Result<File> {
    let name = socket
        .file_name()
        .and_then(OsStr::to_str)
        .context("missing SSH control socket name")?;
    write_recovery_record_directly(run, SSH_MASTER_MARKER, |marker| {
        Ok(writeln!(marker, "{name}")?)
    })
    .context("register SSH master startup")
}

struct LibrarySshStart {
    file: File,
    created: bool,
}

#[derive(Default)]
struct SshShutdown {
    confirmed: bool,
    library_record: Option<File>,
    master: Option<(libc::pid_t, ProcessExitWakeup)>,
}

fn lock_library_ssh_start(run: &Path, socket: &Path) -> Result<LibrarySshStart> {
    let path = run.join(SSH_MASTER_MARKER);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let (mut lock, created) = match options.create_new(true).open(&path) {
        Ok(file) => (file, true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            (options.create_new(false).open(&path)?, false)
        }
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(lock.metadata()?.is_file(), "invalid SSH startup lock");
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error()).context("lock library SSH run");
    }
    // A caller can open the inode just before the previous owner unlinks it.
    // Reserve only the inode that is still published at the lock path.
    anyhow::ensure!(same_file(&path, &lock)?, "SSH startup lock was replaced");
    let name = socket
        .file_name()
        .and_then(OsStr::to_str)
        .context("missing SSH control socket name")?;
    let marker = format!("{name}\ngit-on-library-ssh-v1\n");
    if created {
        if let Err(error) = lock.write_all(marker.as_bytes()) {
            remove_owned_file(&path, &lock).with_context(|| {
                format!("remove incomplete SSH startup marker after write failed: {error}")
            })?;
            return Err(error).context("write SSH startup marker");
        }
    } else {
        let mut existing = Vec::new();
        (&mut lock)
            .take((marker.len() + 1) as u64)
            .read_to_end(&mut existing)?;
        // An empty lock can be left by an interruption before the first write.
        // Preserve any file that was already present, including reused locks.
        anyhow::ensure!(
            existing.is_empty() || existing == marker.as_bytes(),
            "SSH startup marker already exists"
        );
    }
    Ok(LibrarySshStart {
        file: lock,
        created,
    })
}

fn require_native_git(cwd: &Path) -> Result<()> {
    let mut command = Command::new("git");
    crate::git::read_only(&mut command)
        .current_dir(cwd)
        .arg("--version")
        .stdin(Stdio::null());
    let output = crate::git::run(command, true).map_err(|error| {
        let missing = error.chain().any(|cause| {
            cause.downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        });
        error.context(if missing {
            "native Git was not found on PATH; remote execution requires Git 2.45.1 or newer; install a supported Git with your distribution tools and check PATH"
        } else {
            "cannot run native Git --version; remote execution requires Git 2.45.1 or newer; check the Git executable on PATH"
        })
    })?;
    if !output.status.success() {
        bail!("native Git --version failed: {}; remote execution requires Git 2.45.1 or newer; check the Git executable on PATH", String::from_utf8_lossy(&output.stderr).trim());
    }
    let detected = String::from_utf8_lossy(&output.stdout);
    let version = detected
        .strip_prefix("git version ")
        .and_then(|value| value.split_whitespace().next());
    let numbers = version
        .map(|value| {
            value
                .split('.')
                .take(3)
                .map(str::parse::<u32>)
                .collect::<std::result::Result<Vec<_>, _>>()
        })
        .transpose()
        .ok()
        .flatten()
        .filter(|numbers| numbers.len() == 3);
    let Some(numbers) = numbers else {
        bail!("unrecognized native Git version {:?}; remote execution requires Git 2.45.1 or newer; install a supported Git and check PATH", detected.trim());
    };
    if numbers.as_slice() < [2, 45, 1].as_slice() {
        bail!("detected native Git {}; remote execution requires Git 2.45.1 or newer to disable automatic promisor fetches; upgrade Git with your distribution tools or select a supported Git on PATH", version.unwrap());
    }
    Ok(())
}

fn github_https_alternative(source: &str) -> Option<String> {
    let path = source.strip_prefix("git@github.com:").or_else(|| {
        let (authority, path) = source.strip_prefix("ssh://")?.split_once('/')?;
        matches!(
            authority,
            "git@github.com" | "git@github.com:22" | "github.com" | "github.com:22"
        )
        .then_some(path)
    })?;
    let components: Vec<_> = path.split('/').collect();
    // Only a plain GitHub owner/repository path becomes a suggested URL. Never
    // reinterpret arbitrary hosts, URL credentials, query strings or escapes.
    if components.len() != 2
        || components.iter().any(|component| {
            component.is_empty()
                || matches!(*component, "." | "..")
                || !component
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
    {
        return None;
    }
    Some(format!("https://github.com/{path}"))
}

fn authentication_advice(stderr: &str, https_alternative: Option<&str>) -> String {
    if !stderr.to_ascii_lowercase().contains("publickey") {
        return String::new();
    }
    let mut advice = String::from("; check your existing SSH key/agent and repository access");
    if let Some(url) = https_alternative {
        advice.push_str(&format!("; if this GitHub repository is public, try {url} instead (public HTTPS needs no SSH key; private HTTPS still requires your existing credentials)"));
    }
    advice
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SocketOwner {
    format: String,
    device: u64,
    inode: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client: Option<ControlClient>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "observed_master"
    )]
    master: Option<SshMasterIdentity>,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct SshMasterIdentity {
    pid: libc::pid_t,
    scope: SshMasterScope,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SshMasterScope {
    boot: [u8; 16],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_namespace: Option<[u64; 2]>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlClient {
    path: Vec<u8>,
    device: u64,
    inode: u64,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_sha256: Option<[u8; 32]>,
}

pub struct Remote {
    pub git: Git,
    run: PathBuf,
    run_id: Option<String>,
    https_alternative: Option<String>,
    completed_fetches: u64,
    session_fetch_operations: u64,
    session_decode_operations: u64,
    session_starts: u64,
    session_received_pack_bytes: u64,
    eager_http2_fetches: u64,
    session: Option<crate::transport::Session>,
    forecast_seen: HashSet<Oid>,
    demand_pool: Option<crate::demand::Pool>,
    pub(crate) response_completion: Arc<crate::demand::ResponseCompletion>,
    demand_url: OsString,
    socket: Option<PathBuf>,
    socket_owner: Option<SocketOwner>,
    ssh_start_marker: Option<File>,
    library_start_lock: Option<LibrarySshStart>,
    ssh_shutdown: Mutex<SshShutdown>,
    ssh: Option<OsString>,
    ssh_directory: PathBuf,
    failed: Option<String>,
    eager_loaded: bool,
    pub(crate) raw_blobs: crate::raw_blob::RawBlobs,
    #[cfg(feature = "test-metrics")]
    metadata_oids: HashSet<Oid>,
}
pub(crate) enum Source {
    Local(PathBuf),
    Network { git: Git, url: OsString },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SshMode {
    Copy,
    Master,
    Channel,
}

impl SshMode {
    fn name(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Master => "master",
            Self::Channel => "channel",
        }
    }
}

pub(crate) fn resolve_source(cwd: &Path, source: &OsStr) -> Result<Source> {
    let mut git = Git::capture(cwd).map_err(|error| {
        if error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        }) {
            error.context("remote execution requires native Git 2.45.1 or newer; install a supported Git with your distribution tools and check PATH")
        } else {
            error
        }
    })?;
    let named = git.select_remote(source);
    let url = git.source_url(source)?;
    let url = url.strip_suffix(b"\n").unwrap_or(&url);
    let path = if let Some(file) = url.strip_prefix(b"file://") {
        let start = file
            .iter()
            .position(|&byte| byte == b'/')
            .context("file URL requires an absolute repository path")?;
        decode_url_path(&file[start..])?
    } else if remote_separator(url).is_some() {
        return Ok(Source::Network {
            git,
            url: OsStr::from_bytes(url).to_os_string(),
        });
    } else {
        anyhow::ensure!(!url.is_empty(), "missing local repository path");
        url.to_vec()
    };
    let worktree = if named && Path::new(OsStr::from_bytes(&path)).is_relative() {
        git.worktree_root()?
    } else {
        None
    };
    // Native Git uses the invocation directory when there is no worktree.
    let base = worktree.as_deref().unwrap_or(cwd);
    let path = if path.starts_with(b"~") && !base.join(OsStr::from_bytes(&path)).exists() {
        let mut entry = b"git-on.sourcePath=".to_vec();
        entry.extend(path);
        let path = git.output(
            None,
            &[
                OsStr::new("-c"),
                OsStr::from_bytes(&entry),
                OsStr::new("config"),
                OsStr::new("--path"),
                OsStr::new("--get"),
                OsStr::new("git-on.sourcePath"),
            ],
        )?;
        path.strip_suffix(b"\n").unwrap_or(&path).to_vec()
    } else {
        path
    };
    let path = Path::new(OsStr::from_bytes(&path));
    let path: PathBuf = base.join(path).components().collect();
    let path = if !path.exists() {
        let mut suffixed = path.as_os_str().to_os_string();
        suffixed.push(".git");
        let suffixed = PathBuf::from(suffixed);
        if suffixed.exists() {
            suffixed
        } else {
            path
        }
    } else {
        path
    };
    let path = if path.is_file() {
        let resolved = git.output(
            None,
            &[
                OsStr::new("rev-parse"),
                OsStr::new("--resolve-git-dir"),
                path.as_os_str(),
            ],
        )?;
        cwd.join(OsStr::from_bytes(
            resolved.strip_suffix(b"\n").unwrap_or(&resolved),
        ))
    } else {
        path
    };
    anyhow::ensure!(
        path.is_dir(),
        "local repository path is unavailable: {}",
        path.display()
    );
    Ok(Source::Local(path))
}

fn decode_url_path(mut bytes: &[u8]) -> Result<Vec<u8>> {
    let mut result = Vec::with_capacity(bytes.len());
    while let Some((&byte, tail)) = bytes.split_first() {
        if byte == b'%' && tail.len() >= 2 {
            if let (Some(high), Some(low)) = (
                char::from(tail[0]).to_digit(16),
                char::from(tail[1]).to_digit(16),
            ) {
                let value = (high * 16 + low) as u8;
                anyhow::ensure!(value != 0, "repository URL contains a NUL byte");
                result.push(value);
                bytes = &tail[2..];
                continue;
            }
        }
        result.push(byte);
        bytes = tail;
    }
    Ok(result)
}

// A slash before the separator makes the source an explicit local path.
fn remote_separator(bytes: &[u8]) -> Option<usize> {
    let mut bracketed = false;
    let boundary = bytes.iter().position(|&byte| {
        match byte {
            b'[' => bracketed = true,
            b']' => bracketed = false,
            _ => (),
        }
        byte == b'/' || byte == b':' && !bracketed
    })?;
    (bytes[boundary] == b':').then_some(boundary)
}

fn scp_separator(bytes: &[u8]) -> Option<usize> {
    let boundary = remote_separator(bytes)?;
    let path = &bytes[boundary + 1..];
    (!path.starts_with(b"//") && !path.starts_with(b":")).then_some(boundary)
}

fn ssh_target(url: &OsStr) -> Result<(OsString, Option<u16>, Vec<u8>)> {
    let bytes = url.as_bytes();
    let (endpoint, port, path) = if let Some(uri) = bytes.strip_prefix(b"ssh://") {
        let slash = uri
            .iter()
            .position(|&byte| byte == b'/')
            .context("SSH URL requires a repository path")?;
        // Keep Git's original path. URL normalization must not remove a
        // parent component on the far side of a symlink.
        let authority = std::str::from_utf8(&uri[..slash])?;
        let parsed = url::Url::parse(&format!("ssh://{authority}/"))?;
        anyhow::ensure!(
            parsed.password().is_none(),
            "SSH URLs cannot include a password"
        );
        let host = parsed.host_str().context("SSH URL requires a host")?;
        let mut endpoint = decode_url_path(parsed.username().as_bytes())?;
        if !endpoint.is_empty() {
            endpoint.push(b'@');
        }
        endpoint.extend_from_slice(host.as_bytes());
        let path = decode_url_path(&uri[slash..])?;
        let path = if path.starts_with(b"/~") {
            path[1..].to_vec()
        } else {
            path
        };
        (endpoint, parsed.port(), path)
    } else {
        let separator = scp_separator(bytes).context("SSH source requires a host and path")?;
        (
            bytes[..separator].to_vec(),
            None,
            bytes[separator + 1..].to_vec(),
        )
    };
    let host_start = endpoint
        .iter()
        .rposition(|&byte| byte == b'@')
        .map_or(0, |index| index + 1);
    let host = &endpoint[host_start..];
    let host = host
        .strip_prefix(b"[")
        .and_then(|host| host.strip_suffix(b"]"))
        .unwrap_or(host);
    anyhow::ensure!(
        !host.is_empty() && !path.is_empty(),
        "SSH source requires a host and path"
    );
    let mut arguments = endpoint[..host_start].to_vec();
    arguments.extend_from_slice(host);
    anyhow::ensure!(
        !arguments.starts_with(b"-"),
        "OpenSSH host cannot be an option"
    );
    Ok((OsString::from_vec(arguments), port, path))
}

fn selection(revision: &OsStr) -> Result<(Option<Oid>, Option<transport::BranchQuery>)> {
    let exact = revision
        .to_str()
        .filter(|revision| revision.len() == 40)
        .and_then(|revision| Oid::from_str(revision).ok());
    let branch = if exact.is_none() {
        transport::BranchQuery::new(revision)
    } else {
        None
    };
    anyhow::ensure!(
        exact.is_some() || branch.is_some(),
        "select a single remote ref or full object ID"
    );
    Ok((exact, branch))
}

fn memory_repository() -> Result<Repository> {
    let odb = git2::Odb::new()?;
    odb.add_new_mempack_backend(100)?;
    Ok(Repository::from_odb(odb)?)
}

impl Remote {
    pub(crate) fn open_for_execution(
        git: Git,
        url: OsString,
        revision: &OsStr,
        run: &Path,
        run_id: Option<&str>,
        materialized: bool,
    ) -> Result<(Self, Repository, Oid)> {
        let cwd = &git.cwd;
        require_native_git(cwd)?;
        let text = url.to_string_lossy();
        let ssh_transport = text.starts_with("ssh://") || scp_separator(url.as_bytes()).is_some();
        anyhow::ensure!(
            ssh_transport || text.starts_with("https://"),
            "remote transport must be direct HTTPS or OpenSSH"
        );
        anyhow::ensure!(
            git.demand_session_compatible(),
            "Git configuration requires a transport outside the Git protocol v2 profile"
        );
        let socket = ssh_transport.then(|| ssh_control_path(run));
        let ssh = socket
            .as_ref()
            .map(|_| git.ssh_command().unwrap_or_else(|| OsString::from("ssh")));
        if let Some(ssh) = &ssh {
            validate_ssh_command(ssh)?;
            if git
                .ssh_variant()
                .is_some_and(|variant| variant != "ssh" && variant != "auto")
            {
                bail!("persistent SSH requires the OpenSSH variant (ssh or auto); non-OpenSSH variants are unsupported");
            }
        }
        let ssh_directory = if ssh_transport {
            git.transport_directory()?
        } else {
            cwd.clone()
        };
        let mut remote = Self {
            git,
            run: run.to_path_buf(),
            run_id: run_id.map(str::to_owned),
            https_alternative: github_https_alternative(&text),
            completed_fetches: 0,
            session_fetch_operations: 0,
            session_decode_operations: 0,
            session_starts: 0,
            session_received_pack_bytes: 0,
            eager_http2_fetches: 0,
            session: None,
            forecast_seen: HashSet::new(),
            demand_pool: None,
            response_completion: Arc::default(),
            demand_url: url,
            socket,
            socket_owner: None,
            ssh_start_marker: None,
            library_start_lock: None,
            ssh_shutdown: Mutex::default(),
            ssh,
            ssh_directory,
            failed: None,
            eager_loaded: false,
            raw_blobs: crate::raw_blob::RawBlobs::new(run)?,
            #[cfg(feature = "test-metrics")]
            metadata_oids: HashSet::new(),
        };
        let (exact, branch) = selection(revision)?;
        if materialized {
            let (repo, oid) = remote
                .fetch_eager(exact, branch.as_ref())?
                .context("copy requires direct Git v2 and a single available revision")?;
            return Ok((remote, repo, oid));
        }
        let repo = memory_repository()?;
        let oid = if ssh_transport {
            remote
                .select_ssh(&repo, exact, branch.as_ref())
                .map_err(|error| remote.ssh_error(error))?
                .context("OpenSSH could not select a revision using filtered Git protocol v2")?
        } else {
            let selected = remote.open_http2_pool(branch)?;
            let oid = exact
                .or(selected)
                .context("remote did not select a revision")?;
            remote.fetch(&repo, &[oid])?;
            oid
        };
        Ok((remote, repo, oid))
    }
    fn ssh_error(&self, error: anyhow::Error) -> anyhow::Error {
        let advice =
            authentication_advice(&format!("{error:#}"), self.https_alternative.as_deref());
        if advice.is_empty() {
            error
        } else {
            anyhow::anyhow!("{error:#}{advice}")
        }
    }

    fn fetch_eager(
        &mut self,
        exact: Option<Oid>,
        branch: Option<&transport::BranchQuery>,
    ) -> Result<Option<(Repository, Oid)>> {
        self.raw_blobs
            .enable_copy_cache(crate::raw_blob::COPY_MEMORY_BUDGET);
        let selection = if self.socket.is_some() {
            self.fetch_eager_ssh(exact, branch)
                .map_err(|error| self.ssh_error(error))?
        } else {
            self.fetch_eager_http2(exact, branch)?
        };
        let Some((oid, pack)) = selection else {
            return Ok(None);
        };
        let repo = memory_repository()?;
        for object in pack.objects.into_values() {
            crate::object::check_transfer()?;
            self.publish_received(&repo, object.decode()?)?;
        }
        self.eager_loaded = true;
        self.eager_http2_fetches += u64::from(self.socket.is_none());
        self.session_received_pack_bytes += pack.bytes;
        self.session_starts += 1;
        self.session_fetch_operations += 1;
        self.session_decode_operations += 1;
        self.completed_fetches += 1;
        Ok(Some((repo, oid)))
    }

    pub(crate) fn prepare_copy(&mut self, oid: Oid) -> Result<Repository> {
        self.stop_demand_channels()?;
        let (repo, _) = self
            .fetch_eager(Some(oid), None)?
            .context("cannot materialize the pinned remote revision")?;
        Ok(repo)
    }

    fn fetch_eager_http2(
        &self,
        exact: Option<Oid>,
        branch: Option<&transport::BranchQuery>,
    ) -> Result<Option<(Oid, crate::pack_stream::Received)>> {
        let configuration = crate::http2::Configuration::new(&self.demand_url, &self.git)?;
        let Some((mut client, selected)) =
            crate::http2::Client::negotiate(configuration, Default::default(), branch)?
        else {
            return Ok(None);
        };
        let oid = exact
            .or(selected)
            .context("remote did not select a revision")?;
        let pack = client.fetch_eager(oid, self.raw_blobs.eager_response(oid))?;
        Ok(Some((oid, pack)))
    }

    fn fetch_eager_ssh(
        &self,
        exact: Option<Oid>,
        branch: Option<&transport::BranchQuery>,
    ) -> Result<Option<(Oid, crate::pack_stream::Received)>> {
        if !self.git.transport_allowed("ssh") {
            return Ok(None);
        }
        let mut starting = if let Some(socket) = self.ssh_socket() {
            let command = self.ssh_command(SshMode::Channel)?;
            transport::Connection::new(command, socket).start_additional()?
        } else {
            transport::StartingSession::spawn_foreground(self.ssh_command(SshMode::Copy)?)?
        };
        starting.queue_selection(exact, branch, true)?;
        let Some(mut session) = starting.negotiate()? else {
            return Ok(None);
        };
        let selected = if let Some(query) = branch {
            session.select_branch(query)?
        } else {
            None
        };
        let oid = exact
            .or(selected)
            .context("remote did not select a revision")?;
        let pack = session.fetch_eager(oid, self.raw_blobs.eager_response(oid))?;
        Ok(Some((oid, pack)))
    }

    pub(crate) fn verify(&self, repo: &Repository, oid: Oid, kind: git2::ObjectType) -> Result<()> {
        self.git
            .verify_with_run(oid, kind, Some((repo, &self.run)), self.run_id.as_deref())
    }

    pub(crate) fn eager_loaded(&self) -> bool {
        self.eager_loaded
    }
    pub(crate) fn ensure_in(&mut self, repo: &Repository, oid: Oid) -> Result<()> {
        self.ensure_batch_in(repo, &[oid])
    }

    pub(crate) fn ensure_batch_in(&mut self, repo: &Repository, oids: &[Oid]) -> Result<()> {
        let outcome = (|| {
            let odb = repo.odb()?;
            let mut missing = Vec::new();
            for &oid in oids {
                if self.raw_blobs.get(oid)?.is_some() || odb.exists(oid) {
                    if let Some(pool) = &self.demand_pool {
                        pool.observe_cached(oid)?;
                    }
                    continue;
                }
                if let Some(object) = self.raw_blobs.packed_object(oid) {
                    self.publish_received(repo, object.decode()?)?;
                } else {
                    missing.push(oid);
                }
            }
            if missing.is_empty() {
                return Ok(());
            }
            anyhow::ensure!(!self.eager_loaded, "eager pack omitted {}", missing[0]);
            self.fetch(repo, &missing)
        })();
        self.record_result(outcome)
    }

    pub(crate) fn reusable_transport(&self) -> bool {
        self.demand_pool.is_some() || self.session.is_some()
    }

    pub(crate) fn start_demand<I: Iterator<Item = Oid>>(
        &mut self,
        repo: &Repository,
        oid: Oid,
        candidates: Option<impl FnOnce(bool) -> I>,
    ) -> Result<Option<crate::demand::Demand>> {
        let outcome = (|| {
            if !self.reusable_transport() || self.failure().is_some() {
                return Ok(None);
            }
            let odb = repo.odb()?;
            let wanted = !self.raw_blobs.available(oid) && !odb.exists(oid);
            if !wanted && candidates.is_none() {
                return Ok(None);
            }
            self.prepare_pool()?;
            let Some(pool) = &self.demand_pool else {
                return Ok(None);
            };
            let demand = wanted.then(|| pool.request(oid)).transpose()?;
            if let Some(candidates) = candidates.filter(|_| self.forecast_seen.insert(oid)) {
                pool.prefetch(oid, candidates, |oid| odb.exists(oid));
            }
            Ok(demand)
        })();
        self.record_result(outcome)
    }

    fn prepare_pool(&mut self) -> Result<()> {
        if self.demand_pool.is_none() && !crate::terminal_ui::preparing() {
            self.open_ssh_pool()?;
        }
        Ok(())
    }

    fn open_ssh_pool(&mut self) -> Result<()> {
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        let command = self.ssh_command(SshMode::Channel)?;
        let socket = self
            .ssh_socket()
            .context("missing owned OpenSSH connection")?;
        let connection = transport::Connection::new(command, socket);
        self.demand_pool = Some(crate::demand::Pool::new(
            session,
            connection,
            &self.raw_blobs,
            &self.response_completion,
        )?);
        Ok(())
    }

    fn open_http2_pool(
        &mut self,
        branch: Option<crate::transport::BranchQuery>,
    ) -> Result<Option<Oid>> {
        let configuration = crate::http2::Configuration::new(&self.demand_url, &self.git)?;
        let (pool, selected) = crate::demand::Pool::http2(
            configuration,
            branch,
            &self.raw_blobs,
            &self.response_completion,
        )?
        .context("HTTPS requires filtered Git protocol v2 over HTTP/2")?;
        self.demand_pool = Some(pool);
        self.session_starts += 1;
        Ok(selected)
    }

    pub(crate) fn finish_demand(
        &mut self,
        repo: &Repository,
        batch: &crate::demand::Batch,
    ) -> Result<()> {
        batch.publish(|acquired| {
            let outcome = acquired.and_then(|acquired| match acquired {
                crate::demand::Acquired::Stored => Ok(()),
                crate::demand::Acquired::Packed(object) => {
                    self.publish_received(repo, object.decode()?)
                }
                crate::demand::Acquired::Object(object) => self.publish_received(repo, object),
            });
            self.demand_pool.as_ref().unwrap().retire(&batch.oids);
            self.record_result(outcome)
        })
    }
    fn record_result<T>(&mut self, outcome: Result<T>) -> Result<T> {
        if let Err(error) = &outcome {
            // ODB failures are just as incomplete as a failed fetch. Keep
            // the original failure even when later demands retry that operation.
            if !crate::object::is_cancelled(error)
                && !crate::raw_blob::is_retryable_spill(error)
                && self.failed.is_none()
                && self.raw_blobs.failure().is_none()
            {
                self.failed = Some(format!("{error:#}"));
                let _drawing = crate::terminal_ui::native_terminal_lease(true);
                eprintln!("git-on: remote object loading failed: {error:#}");
            }
        }
        outcome
    }
    fn fetch(&mut self, repo: &Repository, oids: &[Oid]) -> Result<()> {
        if let Some(error) = self.failure() {
            bail!("remote object transport previously failed: {error}");
        }
        if oids.len() > 1 && self.demand_pool.is_none() {
            self.open_ssh_pool()?;
        }
        if let Some(pool) = &self.demand_pool {
            let pending: Vec<_> = oids
                .iter()
                .map(|&oid| pool.request(oid))
                .collect::<Result<_>>()?;
            for request in pending {
                let batch = request.wait(&self.response_completion);
                self.finish_demand(repo, &batch)?;
            }
        } else {
            for &oid in oids {
                self.fetch_in_session(repo, oid)?;
            }
        }
        Ok(())
    }

    fn ssh_socket(&self) -> Option<crate::transport::SshSocket> {
        let path = self.socket.clone()?;
        let owner = self.socket_owner.as_ref()?;
        Some(crate::transport::SshSocket {
            path,
            device: owner.device,
            inode: owner.inode,
        })
    }

    fn select_ssh(
        &mut self,
        repo: &Repository,
        exact: Option<Oid>,
        branch: Option<&crate::transport::BranchQuery>,
    ) -> Result<Option<Oid>> {
        if !self.git.transport_allowed("ssh") {
            return Ok(None);
        }
        let command = self.ssh_command(SshMode::Master)?;
        let ssh = self
            .ssh
            .as_deref()
            .context("no OpenSSH command configured")?;
        let client = ControlClient::resolve(&self.ssh_directory, ssh)?;
        let started = Instant::now();
        let mut additional = transport::copy_command(&command);
        additional
            .env("GIT_ON_SSH_MODE", SshMode::Channel.name())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/bin/false")
            .env("SSH_ASKPASS", "/bin/false");
        let socket = self.socket.as_deref().context("no SSH control socket")?;
        if self.run_id.is_some() {
            self.ssh_start_marker = Some(register_ssh_master_start(&self.run, socket)?);
        } else {
            let lock = lock_library_ssh_start(&self.run, socket)?;
            let recovering = !lock.created;
            self.library_start_lock = Some(lock);
            // A crash releases the lock. Require any still-published owner or
            // live endpoint to be recovered before launching another master.
            if metadata_if_present(&self.run.join(SSH_CONTROL_OWNER_FILE))?.is_some() {
                return Err(std::io::Error::from_raw_os_error(libc::EEXIST))
                    .context("record owned SSH control socket");
            }
            if let Some(metadata) = metadata_if_present(socket)? {
                anyhow::ensure!(
                    metadata.file_type().is_socket(),
                    "owned SSH control path is not a socket"
                );
                anyhow::ensure!(
                    endpoint_absent(socket)?,
                    "SSH control socket is already live"
                );
            }
            if recovering {
                // The previous start may have stopped before recording ownership.
                let other = alternate_ssh_control_path(socket);
                if metadata_if_present(&other)?.is_some_and(|entry| entry.file_type().is_socket()) {
                    anyhow::ensure!(
                        endpoint_absent(&other)?,
                        "alternate SSH control socket is already live"
                    );
                }
            }
        }
        let mut candidates = vec![transport::StartingSession::spawn_foreground(command)?];
        let mut connection = None;
        let session = (|| -> Result<_> {
            if let Some(primary) = candidates.first_mut() {
                // Queue the first request while the server advertises v2.
                primary.queue_selection(exact, branch, false)?;
            }
            let mut failure = None;
            while !candidates.is_empty() {
                if let Some(index) =
                    transport::StartingSession::wait_for_advertisement(&mut candidates)?
                {
                    match candidates.swap_remove(index).negotiate() {
                        Ok(Some(session)) => return Ok(Some(session)),
                        Ok(None) => (),
                        Err(error) => failure = Some(error),
                    }
                } else if connection.is_none() && started.elapsed() >= SSH_STANDBY_DELAY {
                    self.record_socket_owner(&client)?;
                    if let Some(socket) = self.ssh_socket() {
                        let owned = transport::Connection::new(
                            transport::copy_command(&additional),
                            socket,
                        );
                        for _ in 0..SSH_STANDBY_CHANNELS {
                            if let Ok(candidate) = owned.start_additional() {
                                candidates.push(candidate);
                            }
                        }
                        connection = Some(owned);
                    }
                }
            }
            failure.map_or(Ok(None), Err)
        })();
        self.record_socket_owner(&client)?;
        crate::object::check_transfer()?;
        let Some(mut session) = session? else {
            return Ok(None);
        };
        anyhow::ensure!(
            self.socket_owner.is_some(),
            "OpenSSH did not create the owned control socket"
        );
        let oid = match (exact, branch) {
            (Some(oid), _) => oid,
            (None, Some(branch)) => match session.select_branch(branch) {
                Ok(Some(oid)) => oid,
                _ => {
                    crate::object::check_transfer()?;
                    return Ok(None);
                }
            },
            (None, None) => return Ok(None),
        };
        // A candidate with an outstanding selection is not a clean demand
        // channel if another candidate won startup.
        candidates.retain(|candidate| !candidate.has_queued_selection());
        self.fetch_selected_ssh(repo, oid, session, connection, candidates)
    }

    fn fetch_selected_ssh(
        &mut self,
        repo: &Repository,
        oid: Oid,
        session: transport::Session,
        connection: Option<transport::Connection>,
        mut candidates: Vec<transport::StartingSession>,
    ) -> Result<Option<Oid>> {
        self.session = Some(session);
        self.session_starts += 1;
        let fetch_started = Instant::now();
        self.fetch_in_session(repo, oid)?;
        if let Some(connection) = connection {
            if fetch_started.elapsed() >= crate::demand::SLOW_REPLY {
                // Let the first fetch finish before negotiating the next
                // spares, so they can open while the root is being fetched.
                for _ in 0..SSH_STANDBY_CHANNELS {
                    if let Ok(candidate) = connection.start_additional() {
                        candidates.push(candidate);
                    }
                }
            }
            let mut pool = crate::demand::Pool::prepare_native(
                &connection,
                &self.raw_blobs,
                &self.response_completion,
                candidates,
            )?;
            let primary = self
                .session
                .take()
                .context("missing selected SSH channel")?;
            pool.attach_primary(primary, connection)?;
            self.demand_pool = Some(pool);
        }
        Ok(Some(oid))
    }

    fn ssh_command(&self, mode: SshMode) -> Result<Command> {
        let (host, port, path) = ssh_target(&self.demand_url)?;
        if let Some(error) = self.failure() {
            bail!("remote object transport previously failed: {error}");
        }
        let (socket, ssh) = self
            .socket
            .as_ref()
            .zip(self.ssh.as_ref())
            .context("no OpenSSH command configured")?;
        // The outer function counts transport argv before expanding user SSH
        // options. The wrapper puts the owned -S between those options and
        // the host, and removes the short -M override.
        let mut script = OsString::from(SSH_WRAPPER);
        script.push("; git_on_ssh() { git_on_git_argc=$#; git_on_ssh_command ");
        script.push(ssh);
        script.push(" \"$@\"; }; git_on_ssh");
        let mut command = Command::new("/bin/sh");
        self.git.set_helper_environment(&mut command);
        command
            .env("GIT_ON_SSH_CONTROL_PATH", socket)
            .env("GIT_ON_SSH_MODE", mode.name())
            .env("GIT_ON_SSH_PLATFORM", std::env::consts::OS)
            .env("GIT_SSH_COMMAND", &script)
            .env("GIT_SSH_VARIANT", "ssh");
        if mode == SshMode::Channel
            && !(crate::terminal_ui::preparing() && crate::terminal_ui::owns_terminal())
        {
            command
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_ASKPASS", "/bin/false")
                .env("SSH_ASKPASS", "/bin/false");
        }
        script.push(" \"$@\"");
        command.args([OsStr::new("-c"), &script, OsStr::new("git-on-ssh")]);
        command.args(["-o", "SendEnv=GIT_PROTOCOL"]);
        if let Some(port) = port {
            command.arg("-p").arg(port.to_string());
        }
        command.arg(host);
        let mut remote = b"git-upload-pack ".to_vec();
        remote.extend_from_slice(&gix_quote::single(path.as_slice().into()));
        command.arg(OsString::from_vec(remote));
        command.current_dir(&self.ssh_directory);
        // Match native Git's local transport child environment for this exact
        // installed Git version, including config/object-location overrides.
        let local = self.git.output(
            None,
            &[OsStr::new("rev-parse"), OsStr::new("--local-env-vars")],
        )?;
        for key in local
            .split(|byte| *byte == b'\n')
            .filter(|key| !key.is_empty())
        {
            command.env_remove(OsStr::from_bytes(key));
        }
        command.env("GIT_PROTOCOL", "version=2");
        Ok(command)
    }
    fn fetch_in_session(&mut self, repo: &Repository, oid: Oid) -> Result<()> {
        let ready = Arc::new(std::sync::Mutex::new(None));
        let received = ready.clone();
        let response = pack_stream::Response::new(
            vec![oid],
            Box::new(move |object| {
                if object.kind() != git2::ObjectType::Blob {
                    *received.lock().unwrap() = Some(object);
                }
                Ok(())
            }),
        )
        .with_output(self.raw_blobs.pack_output());
        let session = self
            .session
            .as_mut()
            .context("no open Git v2 demand channel")?;
        let mut pack = session.fetch_stream(&[oid], response)?;
        if let Some(error) = pack.object_errors.remove(&oid) {
            return Err(error);
        }
        if let Some(object) = ready.lock().unwrap().take() {
            self.publish_received(repo, object)?;
        }
        for object in pack.objects.into_values() {
            self.raw_blobs.remember_packed(object);
        }
        self.completed_fetches += 1;
        self.session_fetch_operations += 1;
        self.session_decode_operations += 1;
        self.session_received_pack_bytes += pack.bytes;
        Ok(())
    }

    #[cfg(feature = "test-metrics")]
    pub(crate) fn received_oids(&self) -> impl Iterator<Item = Oid> + '_ {
        self.raw_blobs
            .packed_oids()
            .into_iter()
            .chain(self.metadata_oids.iter().copied())
    }

    fn retain_metadata(
        &mut self,
        odb: &git2::Odb<'_>,
        object: &pack_stream::VerifiedObject,
    ) -> Result<()> {
        anyhow::ensure!(
            odb.write(object.kind(), object.data())? == object.oid(),
            "received metadata OID changed"
        );
        #[cfg(feature = "test-metrics")]
        self.metadata_oids.insert(object.oid());
        Ok(())
    }

    fn publish_received(
        &mut self,
        repo: &Repository,
        object: pack_stream::VerifiedObject,
    ) -> Result<()> {
        let oid = object.oid();
        match object.kind() {
            git2::ObjectType::Blob => self.raw_blobs.insert_verified_blob(&object)?,
            git2::ObjectType::Tree => self.raw_blobs.insert_verified_tree(&object)?,
            _ => self.retain_metadata(&repo.odb()?, &object)?,
        }
        self.raw_blobs.forget_packed(oid);
        Ok(())
    }
    fn stop_demand_channels(&self) -> Result<()> {
        if let Some(pool) = &self.demand_pool {
            pool.stop()?;
        }
        if let Some(session) = &self.session {
            session.stop()?;
        }
        Ok(())
    }

    pub fn stop_transport(&self) -> Result<()> {
        require_confirmed_shutdown(self.stop_transport_for_cleanup(false)?)
    }

    pub(crate) fn stop_transport_for_cleanup(&self, check_alternate: bool) -> Result<bool> {
        self.stop_demand_channels()?;
        let mut shutdown = self
            .ssh_shutdown
            .lock()
            .map_err(|_| anyhow::anyhow!("SSH shutdown lock poisoned"))?;
        if !shutdown.confirmed {
            let (Some(socket), Some(owner)) = (&self.socket, &self.socket_owner) else {
                return Ok(false);
            };
            let alternate = (check_alternate || shutdown.library_record.is_some())
                .then(|| alternate_ssh_control_path(socket));
            let mut lookup_error = None;
            let stopped = stop_owned_paths(
                [Some(socket.as_path()), alternate.as_deref()],
                owner,
                &mut lookup_error,
                |path| stop_matched_connection(path, owner),
            )?;
            if !stopped {
                // An absent path is insufficient evidence. Check the process
                // identified through the owned socket during startup.
                if !shutdown.master.as_ref().is_some_and(|(pid, exit)| {
                    exit.wait_for_exit(Duration::from_secs(1)) || ssh_master_has_exited(*pid)
                }) {
                    if let Some(error) = lookup_error {
                        return Err(error.into());
                    }
                    return Ok(true);
                }
            }
            shutdown.confirmed = true;
            shutdown.master = None;
        }
        if let Some(record) = &shutdown.library_record {
            remove_owned_file(&self.run.join(SSH_CONTROL_OWNER_FILE), record)
                .context("remove owned SSH recovery record")?;
            shutdown.library_record = None;
        }
        Ok(false)
    }
    fn record_socket_owner(&mut self, client: &ControlClient) -> Result<()> {
        let Some(socket) = &self.socket else {
            return Ok(());
        };
        if let Some(owner) = &self.socket_owner {
            anyhow::ensure!(
                owned_socket(socket, owner)?,
                "owned SSH control connection changed during preparation"
            );
            return Ok(());
        }
        let Some(metadata) =
            metadata_if_present(socket).context("inspect owned SSH control socket")?
        else {
            return Ok(());
        };
        if !metadata.file_type().is_socket() {
            bail!("owned SSH control path is not a socket");
        }
        let owner = SocketOwner {
            format: "git-on-ssh-control-v1".into(),
            device: metadata.dev(),
            inode: metadata.ino(),
            client: Some(client.clone()),
            master: None,
        };
        let owner = self.socket_owner.insert(owner);
        if let Some(mut marker) = self.ssh_start_marker.take() {
            // Keep enough identity in the run to recognize a moved endpoint
            // even if its full ownership record is unavailable to cleanup.
            let identity = serde_json::to_vec(&[owner.device, owner.inode])?;
            // The full record can still be written when this filesystem
            // cannot extend the marker.
            let _ = marker.write_all(&identity);
        }
        let pid = owned_ssh_master_pid(socket, owner).ok();
        owner.master = pid.and_then(SshMasterIdentity::observe);
        let run = socket.parent().unwrap();
        let record = with_temporary_files(run, self.run_id.as_deref(), Scratch::Ssh, |directory| {
            use std::io::ErrorKind::{PermissionDenied, Unsupported};

            let unavailable =
                |error: &std::io::Error| matches!(error.kind(), PermissionDenied | Unsupported);
            let mut pending = tempfile::NamedTempFile::new_in(directory)?;
            serde_json::to_writer(&mut pending, owner)?;
            let path = directory.join(SSH_CONTROL_OWNER_FILE);
            let publication = pending.persist_noclobber(&path).or_else(|failure| {
                if unavailable(&failure.error) {
                    // Some filesystems allow links but reject exclusive rename.
                    fs::hard_link(failure.file.path(), &path)?;
                    Ok(failure.file.into_file())
                } else {
                    Err(failure.error)
                }
            });
            match publication {
                Err(error) if directory == run && unavailable(&error) => {
                    // Keep the original exclusive-create path when neither
                    // atomic operation is available in the run directory.
                    // The startup marker protects a live endpoint if this
                    // write is interrupted.
                    write_recovery_record_directly(directory, SSH_CONTROL_OWNER_FILE, |record| {
                        Ok(serde_json::to_writer(record, owner)?)
                    })
                }
                outcome => Ok(outcome?),
            }
        })
        .context("record owned SSH control socket")?;
        self.ssh_shutdown = Mutex::new(SshShutdown {
            confirmed: false,
            library_record: self.run_id.is_none().then_some(record),
            master: pid.map(|pid| (pid, ProcessExitWakeup::new(pid as u32))),
        });
        Ok(())
    }
    pub fn failure(&self) -> Option<String> {
        self.failed
            .clone()
            .or_else(|| self.raw_blobs.failure())
            .or_else(|| {
                self.demand_pool
                    .as_ref()
                    .and_then(crate::demand::Pool::failure)
            })
    }
    fn pool_metrics(&self) -> crate::demand::Metrics {
        self.demand_pool
            .as_ref()
            .map_or_else(Default::default, crate::demand::Pool::metrics)
    }
    pub(crate) fn completed_fetches(&self) -> u64 {
        self.completed_fetches + self.pool_metrics().oids
    }
    pub(crate) fn response_metrics(&self) -> (u64, u64, u64) {
        let pool = self.pool_metrics();
        (pool.streamed_packs, pool.prefetches, pool.prefetched_blobs)
    }
    pub(crate) fn fetch_operations(&self) -> u64 {
        0
    }
    pub(crate) fn omitted_wants(&self) -> u64 {
        self.pool_metrics().omitted_wants
    }
    pub(crate) fn decode_operations(&self) -> u64 {
        0
    }
    pub(crate) fn session_operations(&self) -> (u64, u64, u64) {
        let pool = self.pool_metrics();
        (
            self.session_fetch_operations + pool.packs,
            self.session_decode_operations + pool.streamed_packs,
            self.session_starts
                + self
                    .demand_pool
                    .as_ref()
                    .map_or(0, crate::demand::Pool::additional_starts),
        )
    }
    pub(crate) fn received_pack_bytes(&self) -> (u64, u64) {
        (
            0,
            self.session_received_pack_bytes + self.pool_metrics().bytes,
        )
    }
    pub(crate) fn http2_metrics(&self) -> (u64, u64) {
        let (demands, peak) = self
            .demand_pool
            .as_ref()
            .map_or((0, 0), crate::demand::Pool::http2_metrics);
        (
            demands + self.eager_http2_fetches,
            peak.max(u64::from(self.eager_http2_fetches != 0)),
        )
    }
}
impl Drop for Remote {
    fn drop(&mut self) {
        let recovery_needed = match self.stop_transport_for_cleanup(false) {
            Ok(recovery_needed) => recovery_needed,
            Err(error) => {
                let _drawing = crate::terminal_ui::native_terminal_lease(true);
                eprintln!("git-on: owned remote transport shutdown failed: {error:#}");
                true
            }
        };
        if let Some(lock) = self.library_start_lock.as_ref().filter(|lock| {
            lock.created
                && !recovery_needed
                && self.socket.as_deref().is_some_and(|socket| {
                    metadata_if_present(socket).is_ok_and(|metadata| {
                        metadata.is_none_or(|entry| !entry.file_type().is_socket())
                    })
                })
        }) {
            if let Err(error) = remove_owned_file(&self.run.join(SSH_MASTER_MARKER), &lock.file) {
                eprintln!("git-on: failed to remove SSH startup lock: {error:#}");
            }
        }
    }
}

pub(crate) fn require_confirmed_shutdown(recovery_needed: bool) -> Result<()> {
    anyhow::ensure!(
        !recovery_needed,
        "could not confirm SSH master shutdown, recovery state retained"
    );
    Ok(())
}

/// Stop only the control connection in a validated run's private directory.
/// Recovery callers must validate and lock that run before invoking this.
/// Runs with older markers can still match either socket name by recorded identity.
pub fn stop_connection(socket: &Path) -> Result<()> {
    let run = socket.parent().unwrap();
    let directory = crate::recovery::recovery_files(run);
    let open_record = |directory: &Path| {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join(SSH_CONTROL_OWNER_FILE))
    };
    let short = run.join(SHORT_SSH_CONTROL_SOCKET);
    let alternate =
        (socket.file_name() == Some(OsStr::new(SSH_CONTROL_SOCKET))).then_some(short.as_path());
    // Scratch preparation may have stored ownership in the run directory.
    // That record can identify the endpoint even when scratch is inaccessible.
    let external = directory.as_deref().ok().filter(|path| *path != run);
    let mut lookup_error = None;
    let marker = std::cell::OnceCell::new();
    let mut confirmed_exit = false;
    let mut unconfirmed_record = false;
    for location in external.into_iter().chain([run]) {
        let Some((identity, value)) = open_record(location).ok().and_then(read_socket_record)
        else {
            continue;
        };
        if identity
            .master
            .is_some_and(|master| master.has_exited(Duration::ZERO))
            && marker
                .get_or_init(|| read_ssh_start_marker(run))
                .as_ref()
                .ok()
                .and_then(|marker| marker.as_deref())
                .and_then(|marker| parse_ssh_start_marker(marker).1)
                == Some([identity.device, identity.inode])
        {
            // The marker associates this process with the startup in this run.
            confirmed_exit = true;
            continue;
        }
        unconfirmed_record = true;
        if stop_owned_paths(
            [Some(socket), alternate],
            &identity,
            &mut lookup_error,
            |path| {
                // A matching record with malformed client provenance must retain
                // the run so shutdown can be retried.
                let owner = serde::Deserialize::deserialize(&value)
                    .context("invalid owned SSH recovery record; retain the run for --cleanup")?;
                stop_matched_connection(path, &owner)
            },
        )? {
            return Ok(());
        }
    }
    if confirmed_exit && !unconfirmed_record {
        return Ok(());
    }
    // Either name can identify the owned socket. Retain the run if a lookup
    // failed and no record could identify it through another path.
    if let Some(error) = lookup_error {
        return Err(error.into());
    }
    // Preserve the run when scratch could not be inspected and no record
    // established ownership.
    directory?;
    // Once the startup marker has an identity, match it at either name.
    // A name-only marker keeps the conservative check at the selected path.
    if let Some(marker) = marker
        .into_inner()
        .unwrap_or_else(|| read_ssh_start_marker(run))?
    {
        let standard = run.join(SSH_CONTROL_SOCKET);
        let (name, identity) = parse_ssh_start_marker(&marker);
        let selection = match name {
            Some(SSH_CONTROL_SOCKET) => Some((standard.as_path(), short.as_path())),
            Some(SHORT_SSH_CONTROL_SOCKET) => Some((short.as_path(), standard.as_path())),
            _ => None,
        };
        let paths = match selection {
            Some((selected, other)) => [
                Some((selected, identity)),
                identity.map(|id| (other, Some(id))),
            ],
            // Legacy empty markers and interrupted name writes lack an exact name.
            None => [Some((socket, None)), Some((short.as_path(), None))],
        };
        for (path, expected) in paths.into_iter().flatten() {
            if metadata_if_present(path)?.is_some_and(|metadata| {
                metadata.file_type().is_socket()
                    && expected.is_none_or(|id| id == [metadata.dev(), metadata.ino()])
            }) && !endpoint_absent(path)?
            {
                bail!("SSH ownership record is unavailable for a live control socket");
            }
        }
    }
    Ok(())
}

fn parse_ssh_start_marker(marker: &[u8]) -> (Option<&'static str>, Option<[u64; 2]>) {
    let mut fields = marker.splitn(2, |byte| *byte == b'\n');
    let name = fields.next().unwrap_or_default();
    let Some(identity) = fields.next() else {
        return (None, None);
    };
    let name = match name {
        b"ssh-control" => SSH_CONTROL_SOCKET,
        b"ssh" => SHORT_SSH_CONTROL_SOCKET,
        _ => return (None, None),
    };
    (Some(name), serde_json::from_slice(identity).ok())
}

fn read_ssh_start_marker(run: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let path = run.join(SSH_MASTER_MARKER);
    let Some(metadata) = metadata_if_present(&path)?.filter(fs::Metadata::is_file) else {
        return Ok(None);
    };
    if metadata.len() == 0 {
        return Ok(Some(Vec::new()));
    }
    let mut name = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?
        // A socket name plus two JSON-encoded u64 values takes at most 55 bytes.
        .take(64)
        .read_to_end(&mut name)?;
    Ok(Some(name))
}
fn write_recovery_record_directly(
    directory: &Path,
    name: &str,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<File> {
    // Create the exact name exclusively and remove it on a returned write
    // error. On Unix, keeping the file needs neither rename nor hard links.
    let mut record = tempfile::Builder::new()
        .prefix(name)
        .rand_bytes(0)
        .tempfile_in(directory)?;
    write(record.as_file_mut())?;
    Ok(record.keep()?.0)
}

fn read_socket_record(file: File) -> Option<(SocketOwner, serde_json::Value)> {
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut value: serde_json::Value = serde_json::from_reader(file).ok()?;
    let fields = value.as_object_mut()?;
    // The PID from older Linux records was relative to OpenSSH's namespace.
    // On macOS the old and new records use the same PID source.
    if let Some(master) = fields.remove("master") {
        if cfg!(not(target_os = "linux")) {
            fields.entry("observed_master").or_insert(master);
        }
    }
    let format = fields.get("format")?.as_str()?;
    if format != "git-on-ssh-control-v1" {
        return None;
    }
    let identity = SocketOwner {
        format: format.to_owned(),
        device: fields.get("device")?.as_u64()?,
        inode: fields.get("inode")?.as_u64()?,
        client: None,
        master: fields
            .get("observed_master")
            .and_then(|master| serde::Deserialize::deserialize(master).ok()),
    };
    Some((identity, value))
}
fn metadata_if_present(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
fn same_file(path: &Path, file: &File) -> std::io::Result<bool> {
    let Some(entry) = metadata_if_present(path)? else {
        return Ok(false);
    };
    let opened = file.metadata()?;
    Ok(entry.dev() == opened.dev() && entry.ino() == opened.ino())
}
fn remove_owned_file(path: &Path, file: &File) -> std::io::Result<()> {
    if same_file(path, file)? {
        match fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    } else {
        Ok(())
    }
}
fn owned_socket(socket: &Path, owner: &SocketOwner) -> std::io::Result<bool> {
    // Type alone is insufficient: a socket may be hardlinked or replaced after
    // a crash. Match the recorded identity and never follow symbolic links.
    Ok(metadata_if_present(socket)?.is_some_and(|metadata| {
        metadata.file_type().is_socket()
            && metadata.dev() == owner.device
            && metadata.ino() == owner.inode
    }))
}

fn stop_owned_paths(
    paths: [Option<&Path>; 2],
    identity: &SocketOwner,
    lookup_error: &mut Option<std::io::Error>,
    mut stop: impl FnMut(&Path) -> Result<bool>,
) -> Result<bool> {
    for _ in 0..2 {
        let mut lost_match = false;
        for path in paths.into_iter().flatten() {
            match owned_socket(path, identity) {
                Ok(true) => {
                    if stop(path)? {
                        return Ok(true);
                    }
                    lost_match = true;
                }
                Ok(false) => {}
                Err(error) => {
                    lookup_error.get_or_insert(error);
                }
            }
        }
        // An endpoint that moved during shutdown can be at the already checked name.
        if !lost_match || paths[1].is_none() {
            return Ok(false);
        }
    }
    bail!("owned SSH socket changed during shutdown; retain the run for --cleanup");
}

// Shutdown is confirmed by a mux acknowledgement or by removing a verified
// disconnected socket. A socket that changes names still needs recovery.
fn stop_matched_connection(socket: &Path, owner: &SocketOwner) -> Result<bool> {
    match remove_disconnected_socket(socket, owner)? {
        SocketState::Live => (),
        SocketState::Removed => return Ok(true),
        SocketState::Unmatched => return Ok(false),
    }
    if let Some(client) = &owner.client {
        client.validate()?;
    }
    if !owned_socket(socket, owner)? {
        return Ok(false);
    }
    // A digest followed by exec(path), or even an open executable fd, still
    // permits replacement/in-place mutation between validation and execution.
    // Send OpenSSH's mux terminate request ourselves: shutdown executes no
    // selected-client bytes, including script wrappers or legacy PATH clients.
    let deadline = Instant::now() + Duration::from_secs(1);
    let reply = match terminate_owned_master(socket, owner, deadline) {
        Ok(reply) => reply,
        Err(error) => {
            return match remove_disconnected_socket(socket, owner)? {
                SocketState::Live => Err(error)
                    .context("owned SSH mux shutdown failed; retain the run for --cleanup"),
                SocketState::Removed => Ok(true),
                SocketState::Unmatched => Ok(false),
            }
        }
    };
    while owned_socket(socket, owner)? && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if owned_socket(socket, owner)?
        && matches!(
            remove_disconnected_socket(socket, owner)?,
            SocketState::Live
        )
    {
        bail!("owned SSH shutdown did not close its control socket; retain the run for --cleanup");
    }
    if matches!(reply, MuxShutdown::Closed) && alternate_socket_matches(socket, owner, deadline)? {
        // A moved endpoint still needs to be checked at its new name.
        return Ok(false);
    }
    Ok(true)
}

fn alternate_socket_matches(
    socket: &Path,
    owner: &SocketOwner,
    deadline: Instant,
) -> std::io::Result<bool> {
    let alternate = alternate_ssh_control_path(socket);
    let error = match owned_socket(&alternate, owner) {
        Ok(matches) => return Ok(matches),
        Err(error) => error,
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if owner
        .master
        .is_some_and(|master| master.has_exited(remaining))
    {
        return Ok(false);
    }
    // The verified peer already closed after TERMINATE. For older records,
    // directory entries can rule out a match at the unused pathname.
    let Some((directory, name)) = alternate.parent().zip(alternate.file_name()) else {
        return Err(error);
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return Err(error);
    };
    for entry in entries {
        let Ok(entry) = entry else { return Err(error) };
        if entry.file_name() == name {
            if entry.ino() == 0 || entry.ino() == owner.inode {
                return Err(error);
            }
            break;
        }
    }
    Ok(false)
}

fn terminate_owned_master(
    socket: &Path,
    owner: &SocketOwner,
    deadline: Instant,
) -> Result<MuxShutdown> {
    let mut stream = connect_owned_ssh_master(socket, owner, deadline)?;
    exchange_mux_shutdown(&mut stream, deadline)
}

fn owned_ssh_master_pid(socket: &Path, owner: &SocketOwner) -> Result<libc::pid_t> {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut stream = connect_owned_ssh_master(socket, owner, deadline)?;
    exchange_mux_greeting(&mut stream, deadline)?;
    #[cfg(target_os = "linux")]
    enable_mux_credentials(&stream)?;
    mux_write(
        &mut stream,
        &[0, 0, 0, 8, 0x10, 0, 0, 4, 0, 0, 0, 0],
        deadline,
    )?;
    let mut reply = [0; 16];
    #[cfg(target_os = "linux")]
    let (consumed, pid) = receive_mux_sender(&stream, &mut reply, deadline)?;
    #[cfg(not(target_os = "linux"))]
    let consumed = 0;
    anyhow::ensure!(
        mux_read(&mut stream, &mut reply[consumed..], deadline)?,
        "SSH master closed its status connection"
    );
    anyhow::ensure!(
        reply[..12] == [0, 0, 0, 12, 0x80, 0, 0, 5, 0, 0, 0, 0],
        "invalid SSH master status response"
    );
    #[cfg(not(target_os = "linux"))]
    let pid = libc::pid_t::try_from(u32::from_be_bytes(reply[12..].try_into()?))?;
    anyhow::ensure!(pid > 0, "invalid SSH master PID");
    Ok(pid)
}

#[cfg(target_os = "linux")]
fn enable_mux_credentials(stream: &UnixStream) -> std::io::Result<()> {
    let enabled: libc::c_int = 1;
    let status = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&raw const enabled).cast(),
            std::mem::size_of_val(&enabled) as libc::socklen_t,
        )
    };
    if status != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn receive_mux_sender(
    stream: &UnixStream,
    reply: &mut [u8],
    deadline: Instant,
) -> Result<(usize, libc::pid_t)> {
    // SO_PEERCRED would identify the process that called listen before
    // OpenSSH forked. SO_PASSCRED identifies the reply's actual sender and
    // gives its PID in the receiver's namespace.
    #[repr(C)]
    struct Credentials {
        header: libc::cmsghdr,
        sender: libc::ucred,
    }
    let mut bytes = libc::iovec {
        iov_base: reply.as_mut_ptr().cast(),
        iov_len: reply.len(),
    };
    loop {
        // Linux delivers SCM_CREDENTIALS first. Reserve exactly that message
        // so that ancillary file descriptors are discarded by the kernel.
        let mut credentials: Credentials = unsafe { std::mem::zeroed() };
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        message.msg_iov = &raw mut bytes;
        message.msg_iovlen = 1;
        message.msg_control = (&raw mut credentials).cast();
        message.msg_controllen =
            unsafe { libc::CMSG_LEN(std::mem::size_of::<libc::ucred>() as _) } as _;
        let control_len = message.msg_controllen;
        stream.set_read_timeout(Some(mux_remaining(deadline)?))?;
        let count =
            unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) };
        if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("read SSH master status with sender credentials");
        }
        anyhow::ensure!(
            count > 0
                && message.msg_flags & libc::MSG_CTRUNC == 0
                && message.msg_controllen == control_len
                && credentials.header.cmsg_len == control_len
                && credentials.header.cmsg_level == libc::SOL_SOCKET
                && credentials.header.cmsg_type == libc::SCM_CREDENTIALS,
            "SSH master status lacks sender credentials"
        );
        return Ok((count as usize, credentials.sender.pid));
    }
}

fn ssh_master_has_exited(pid: libc::pid_t) -> bool {
    // Signal zero checks existence. A reused PID keeps recovery conservative.
    let result = unsafe { libc::kill(pid, 0) };
    result != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

impl SshMasterIdentity {
    fn observe(pid: libc::pid_t) -> Option<Self> {
        let scope = SshMasterScope::current()?;
        Some(Self { pid, scope })
    }

    fn has_exited(self, timeout: Duration) -> bool {
        // A saved PID can only be interpreted in the scope that recorded it.
        self.pid > 0
            && SshMasterScope::current() == Some(self.scope)
            && (ssh_master_has_exited(self.pid)
                || ProcessExitWakeup::new(self.pid as u32).wait_for_exit(timeout))
    }
}

impl SshMasterScope {
    #[cfg(target_os = "linux")]
    fn current() -> Option<Self> {
        let namespace = fs::metadata("/proc/self/ns/pid").ok()?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(Self {
            boot: *uuid::Uuid::parse_str(boot.trim()).ok()?.as_bytes(),
            pid_namespace: Some([namespace.dev(), namespace.ino()]),
        })
    }

    #[cfg(target_os = "macos")]
    fn current() -> Option<Self> {
        let mut value = [0u8; 37];
        let mut length = value.len();
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                value.as_mut_ptr().cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return None;
        }
        let boot = std::ffi::CStr::from_bytes_until_nul(&value)
            .ok()?
            .to_str()
            .ok()?;
        Some(Self {
            boot: *uuid::Uuid::parse_str(boot).ok()?.as_bytes(),
            pid_namespace: None,
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn current() -> Option<Self> {
        None
    }
}

fn connect_owned_ssh_master(
    socket: &Path,
    owner: &SocketOwner,
    deadline: Instant,
) -> Result<UnixStream> {
    loop {
        if !owned_socket(socket, owner)? {
            bail!("owned SSH socket changed before shutdown");
        }
        mux_remaining(deadline)?;
        let (stream, error) = connect_control_endpoint(socket)?;
        match error {
            None => {
                if !owned_socket(socket, owner)? {
                    bail!("owned SSH socket changed during shutdown connection");
                }
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Some(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EINPROGRESS | libc::EAGAIN | libc::EINTR)
                ) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Some(error) => return Err(error).context("connect to owned SSH control endpoint"),
        }
    }
}
fn mux_remaining(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        bail!("owned SSH mux shutdown timed out");
    }
    Ok(remaining)
}
fn mux_write(stream: &mut UnixStream, mut bytes: &[u8], deadline: Instant) -> Result<()> {
    while !bytes.is_empty() {
        stream.set_write_timeout(Some(mux_remaining(deadline)?))?;
        match stream.write(bytes) {
            Ok(0) => bail!("owned SSH control endpoint closed during shutdown"),
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("write owned SSH mux shutdown"),
        }
    }
    Ok(())
}
fn mux_read(stream: &mut UnixStream, mut bytes: &mut [u8], deadline: Instant) -> Result<bool> {
    let length = bytes.len();
    while !bytes.is_empty() {
        stream.set_read_timeout(Some(mux_remaining(deadline)?))?;
        match stream.read(bytes) {
            Ok(0) if bytes.len() == length => return Ok(false),
            Ok(0) => bail!("truncated owned SSH mux packet"),
            Ok(count) => bytes = &mut bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("read owned SSH mux shutdown"),
        }
    }
    Ok(true)
}
fn mux_packet(stream: &mut UnixStream, deadline: Instant) -> Result<Option<Vec<u8>>> {
    let mut length = [0; 4];
    if !mux_read(stream, &mut length, deadline)? {
        return Ok(None);
    }
    let length = u32::from_be_bytes(length) as usize;
    // Bound an unsupported/malformed local peer before allocating its packet.
    if !(8..=65536).contains(&length) {
        bail!("invalid owned SSH mux packet length {length}");
    }
    let mut packet = vec![0; length];
    anyhow::ensure!(
        mux_read(stream, &mut packet, deadline)?,
        "truncated owned SSH mux packet"
    );
    Ok(Some(packet))
}
enum MuxShutdown {
    Acknowledged,
    Closed,
}

fn exchange_mux_greeting(stream: &mut UnixStream, deadline: Instant) -> Result<()> {
    // OpenSSH multiplex protocol version 4.
    mux_write(stream, &[0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 4], deadline)?;
    let hello = mux_packet(stream, deadline)?
        .context("owned SSH control endpoint closed before greeting")?;
    if hello[..8] != [0, 0, 0, 1, 0, 0, 0, 4] {
        bail!("unsupported owned SSH mux greeting");
    }
    let mut extensions = &hello[8..];
    while !extensions.is_empty() {
        for _ in 0..2 {
            let length = extensions
                .get(..4)
                .context("invalid owned SSH mux greeting extension")?;
            let length = u32::from_be_bytes(length.try_into()?) as usize;
            extensions = extensions
                .get(4..)
                .and_then(|bytes| bytes.get(length..))
                .context("invalid owned SSH mux greeting extension")?;
        }
    }
    Ok(())
}

fn exchange_mux_shutdown(stream: &mut UnixStream, deadline: Instant) -> Result<MuxShutdown> {
    exchange_mux_greeting(stream, deadline)?;
    mux_write(stream, &[0, 0, 0, 8, 0x10, 0, 0, 5, 0, 0, 0, 0], deadline)?;
    // OpenSSH accepts EOF after the complete termination request because the
    // master can exit before replying. The caller still checks the endpoint.
    match mux_packet(stream, deadline)? {
        Some(reply) if reply == [0x80, 0, 0, 1, 0, 0, 0, 0] => Ok(MuxShutdown::Acknowledged),
        Some(_) => {
            bail!("owned SSH master refused or returned an invalid shutdown acknowledgement")
        }
        None => Ok(MuxShutdown::Closed),
    }
}
enum SocketState {
    Live,
    Removed,
    Unmatched,
}

fn remove_disconnected_socket(socket: &Path, owner: &SocketOwner) -> Result<SocketState> {
    if !endpoint_absent(socket)? {
        return Ok(SocketState::Live);
    }
    // SIGKILL of a master can leave a pathname after the listener closes.
    // Recheck ownership immediately before removing only that stale node.
    if !owned_socket(socket, owner)? {
        return Ok(SocketState::Unmatched);
    }
    match fs::remove_file(socket) {
        Ok(()) => Ok(SocketState::Removed),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SocketState::Unmatched),
        Err(error) => Err(error).context("remove disconnected owned SSH control socket"),
    }
}
fn endpoint_absent(socket: &Path) -> Result<bool> {
    let (_stream, error) = connect_control_endpoint(socket)?;
    let Some(error) = error else {
        return Ok(false);
    };
    match error.raw_os_error() {
        Some(libc::ECONNREFUSED | libc::ENOENT) => Ok(true),
        // A busy live listener is not evidence that its endpoint disappeared.
        Some(libc::EINPROGRESS | libc::EAGAIN) => Ok(false),
        _ => Err(error).context("inspect owned SSH control endpoint"),
    }
}
fn connect_control_endpoint(socket: &Path) -> Result<(UnixStream, Option<std::io::Error>)> {
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path = socket.as_os_str().as_bytes();
    if path.len() >= address.sun_path.len() || path.contains(&0) {
        bail!("invalid owned SSH socket pathname");
    }
    for (destination, byte) in address.sun_path.iter_mut().zip(path) {
        *destination = *byte as libc::c_char;
    }
    #[cfg(target_os = "linux")]
    let socket_flags = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    #[cfg(target_os = "macos")]
    let socket_flags = libc::SOCK_STREAM;
    let descriptor = unsafe { libc::socket(libc::AF_UNIX, socket_flags, 0) };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error()).context("inspect owned SSH control endpoint");
    }
    let stream = unsafe { UnixStream::from_raw_fd(descriptor) };
    #[cfg(target_os = "macos")]
    {
        stream.set_nonblocking(true)?;
        if unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error()).context("protect SSH endpoint descriptor");
        }
    }
    let result = unsafe {
        libc::connect(
            stream.as_raw_fd(),
            (&address as *const libc::sockaddr_un).cast(),
            std::mem::size_of_val(&address) as libc::socklen_t,
        )
    };
    Ok((stream, (result != 0).then(std::io::Error::last_os_error)))
}
impl ControlClient {
    fn resolve(cwd: &Path, ssh: &OsStr) -> Result<Self> {
        // Use the same shell expansion/quoting as the supported direct command,
        // but emit only its executable. No command arguments are persisted.
        let mut script = OsString::from(
            r#"git_on_client() {
            case "$1" in env|exec|command|sh|bash|dash|zsh|ksh|*=*)
                echo 'git-on: SSH shell prefixes are unsupported' >&2; exit 125;; esac
            command -v "$1"
        }; git_on_client "#,
        );
        script.push(ssh);
        let mut command = Command::new("/bin/sh");
        command
            .current_dir(cwd)
            .args([OsStr::new("-c"), &script])
            .stdin(Stdio::null());
        let output =
            crate::git::run(command, true).context("resolve selected SSH shutdown client")?;
        if !output.status.success() {
            bail!(
                "selected SSH executable cannot be resolved: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let selected = PathBuf::from(OsString::from_vec(
            output
                .stdout
                .strip_suffix(b"\n")
                .unwrap_or(&output.stdout)
                .to_vec(),
        ));
        let path = fs::canonicalize(if selected.is_absolute() {
            selected
        } else {
            cwd.join(selected)
        })
        .context("resolve selected SSH executable path")?;
        let mut file = client_file(&path)?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file() || metadata.permissions().mode() & 0o111 == 0 {
            bail!("selected SSH shutdown client must be a regular executable file");
        }
        Ok(Self {
            path: path.as_os_str().as_bytes().to_vec(),
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
            content_sha256: Some(client_digest(&mut file)?),
        })
    }
    fn validate(&self) -> Result<()> {
        let path = PathBuf::from(OsString::from_vec(self.path.clone()));
        if !path.is_absolute() || self.path.contains(&0) {
            bail!("invalid recorded SSH shutdown executable path; retain the run for --cleanup");
        }
        let mut file = client_file(&path).context("inspect recorded SSH shutdown executable")?;
        let metadata = file.metadata()?;
        if !metadata.file_type().is_file()
            || metadata.permissions().mode() & 0o111 == 0
            || metadata.dev() != self.device
            || metadata.ino() != self.inode
            || metadata.len() != self.size
            || metadata.mtime() != self.modified_seconds
            || metadata.mtime_nsec() != self.modified_nanoseconds
        {
            bail!("recorded SSH shutdown executable changed; retain the run for --cleanup");
        }
        let digest = self.content_sha256.context(
            "recorded SSH shutdown executable lacks a content fingerprint; close the owned master with a trusted client, then retry --cleanup",
        )?;
        if client_digest(&mut file)? != digest {
            bail!("recorded SSH shutdown executable changed; retain the run for --cleanup");
        }
        Ok(())
    }
}
fn client_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?)
}
fn client_digest(file: &mut File) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut bytes = [0; 8192];
    loop {
        let count = file.read(&mut bytes)?;
        if count == 0 {
            break;
        }
        digest.update(&bytes[..count]);
    }
    Ok(digest.finalize().into())
}
fn validate_ssh_command(command: &OsStr) -> Result<()> {
    let mut quote = 0;
    let mut escaped = false;
    let bytes = command.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if quote != b'\'' && byte == b'\\' {
            escaped = true;
            continue;
        }
        if quote == b'\'' {
            if byte == b'\'' {
                quote = 0;
            }
            continue;
        }
        if byte == b'"' {
            quote = if quote == b'"' { 0 } else { b'"' };
            continue;
        }
        if quote == 0 && byte == b'\'' {
            quote = b'\'';
            continue;
        }
        if byte == b'`'
            || (byte == b'$' && bytes.get(index + 1) == Some(&b'('))
            || (quote == 0 && matches!(byte, b';' | b'|' | b'&' | b'<' | b'>' | b'\n'))
        {
            bail!("SSH command must be one direct OpenSSH command or argv-forwarding wrapper; shell compounds and command substitutions are unsupported");
        }
    }
    if quote != 0 || escaped || bytes.is_empty() {
        bail!("SSH command must contain a nonempty, correctly quoted direct executable");
    }
    Ok(())
}
// This is a direct command wrapper, as used by Git for GIT_SSH_COMMAND. Shell
// prefixes and compounds cannot safely identify the OpenSSH executable.
// Transparent GIT_SSH executables that forward OpenSSH argv remain supported.
const SSH_WRAPPER: &str = r#"git_on_ssh_command() {
    require_no_jump() {
        case "$1" in
            [Nn][Oo][Nn][Ee]) ;;
            *)
                echo 'git-on: OpenSSH jump hosts are unsupported. Use a direct connection.' >&2
                exit 125 ;;
        esac
    }
    executable=$1; shift
    case "$executable" in
        env|exec|command|sh|bash|dash|zsh|ksh|*=*)
            echo 'git-on: SSH command must name an OpenSSH executable or an argv-forwarding wrapper directly; shell prefixes are unsupported' >&2
            exit 125 ;;
    esac
    remaining=$(($# - git_on_git_argc)); next_option_arg=
    while [ "$remaining" -gt 0 ]; do
        argument=$1; shift; remaining=$((remaining - 1)); drop=0
        if [ -n "$next_option_arg" ]; then
            if [ "$next_option_arg" = jump ]; then
                require_no_jump "$argument"
                drop=1
            fi
            next_option_arg=
        else
            case "$argument" in
                --)
                    echo 'git-on: SSH command may not end option parsing before Git supplies its host' >&2
                    exit 125 ;;
                -*)
                    flags=${argument#-}; kept=-
                    while [ -n "$flags" ]; do
                        flag=${flags%"${flags#?}"}; flags=${flags#?}
                        case "$flag" in
                            M) ;;
                            E|O)
                                echo 'git-on: SSH control commands (-O) and log files (-E) are unsupported' >&2
                                exit 125 ;;
                            J)
                                if [ -z "$flags" ]; then
                                    next_option_arg=jump
                                else
                                    require_no_jump "$flags"
                                fi
                                flags= ;;
                            B|b|c|D|e|F|I|i|L|l|m|o|p|P|Q|R|S|W|w)
                                kept=$kept$flag$flags
                                if [ -z "$flags" ]; then next_option_arg=keep; fi
                                flags= ;;
                            *) kept=$kept$flag ;;
                        esac
                    done
                    argument=$kept
                    if [ "$argument" = '--' ]; then
                        echo 'git-on: SSH command may not end option parsing before Git supplies its host' >&2
                        exit 125
                    fi
                    if [ "$argument" = '-' ]; then drop=1; fi ;;
                *)
                    echo 'git-on: SSH command may contain only an executable and options; Git supplies the host and remote command' >&2
                    exit 125 ;;
            esac
        fi
        if [ "$drop" = 0 ]; then set -- "$@" "$argument"; fi
    done
    if [ -n "$next_option_arg" ]; then
        echo 'git-on: SSH option is missing its argument' >&2
        exit 125
    fi
    control_path=$GIT_ON_SSH_CONTROL_PATH
    master=no
    persist=no
    case "$GIT_ON_SSH_MODE" in
        copy) control_path=none ;;
        master) master=auto; persist=yes ;;
    esac
    set -- "$@" -S "$control_path"
    remaining=$git_on_git_argc
    while [ "$remaining" -gt 0 ]; do
        argument=$1; shift; remaining=$((remaining - 1))
        set -- "$@" "$argument"
    done
    if [ "$GIT_ON_SSH_MODE" = channel ]; then
        # Ask the master to open the session. A rejected channel in raw mux
        # proxy mode can disconnect the master. The false proxy forbids
        # a replacement connection if ordinary session multiplexing fails.
        exec "$executable" -o "ControlPath=$control_path" -o ControlMaster=no -o BatchMode=yes -o ProxyCommand=/usr/bin/false "$@"
    fi
    # The first ProxyCommand also takes precedence over any ProxyJump setting.
    # Query the option without evaluating user or system SSH configuration.
    if [ "$GIT_ON_SSH_PLATFORM" = macos ] &&
        "$executable" -G -F /dev/null -o UseKeychain=no localhost >/dev/null 2>&1; then
        set -- -o UseKeychain=no "$@"
    fi
    exec "$executable" -o ProxyCommand=none -o "ControlPath=$control_path" \
        -o "ControlMaster=$master" -o "ControlPersist=$persist" \
        -o StrictHostKeyChecking=yes -o CheckHostIP=no -o UpdateHostKeys=no \
        -o AddKeysToAgent=no -o PermitLocalCommand=no -o ClearAllForwardings=yes "$@"
}"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_ssh_disables_address_recording_and_apple_keychain() {
        let directory = tempfile::tempdir().unwrap();
        let ssh = directory.path().join("ssh");
        fs::write(
            &ssh,
            b"#!/bin/sh\nif [ \"$1\" = -G ]; then\n  [ \"$2 $3\" = '-F /dev/null' ] && [ -z \"$TEST_PORTABLE_SSH\" ]\n  exit $?\nfi\nprintf '%s\\n' \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        let script = format!(
            r#"{SSH_WRAPPER}; git_on_git_argc=1; git_on_ssh_command "$0" -o CheckHostIP=yes -o UseKeychain=yes "$@""#
        );
        for (mode, portable, keychain_option) in [
            (SshMode::Copy, "", b"UseKeychain=no".as_slice()),
            (SshMode::Master, "", b"UseKeychain=no".as_slice()),
            (SshMode::Copy, "1", b"UseKeychain=yes".as_slice()),
        ] {
            let output = Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .arg(&ssh)
                .arg("localhost")
                .env("GIT_ON_SSH_MODE", mode.name())
                .env("GIT_ON_SSH_CONTROL_PATH", "/tmp/git-on-ssh-config")
                .env("GIT_ON_SSH_PLATFORM", "macos")
                .env("TEST_PORTABLE_SSH", portable)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
            let mut options = output.stdout.split(|byte| *byte == b'\n');
            assert_eq!(
                options
                    .clone()
                    .find(|line| line.starts_with(b"CheckHostIP=")),
                Some(b"CheckHostIP=no".as_slice()),
                "unexpected first CheckHostIP option in {} mode",
                mode.name()
            );
            assert_eq!(
                options.find(|line| line.starts_with(b"UseKeychain=")),
                Some(keychain_option),
                "unexpected first UseKeychain option in {} mode",
                mode.name()
            );
        }
    }

    #[test]
    fn recovery_matches_the_short_control_socket_by_identity() {
        for (unavailable_scratch, renamed) in [(false, false), (true, false), (false, true)] {
            let run = tempfile::tempdir_in("/tmp").unwrap();
            let standard = run.path().join(SSH_CONTROL_SOCKET);
            if unavailable_scratch {
                let id = uuid::Uuid::new_v4().to_string();
                File::create(crate::recovery::run_lock(run.path(), &id)).unwrap();
                let parent = run.path().join("former-scratch-parent");
                File::create(&parent).unwrap();
                std::os::unix::fs::symlink(
                    parent.join(format!("git-on-ssh-{id}")),
                    run.path().join(".ssh-recovery"),
                )
                .unwrap();
                let error = stop_connection(&standard).unwrap_err();
                assert_eq!(
                    error.downcast_ref::<std::io::Error>().unwrap().kind(),
                    std::io::ErrorKind::NotADirectory
                );
            }
            let socket = run.path().join(SHORT_SSH_CONTROL_SOCKET);
            let listener = if renamed {
                register_ssh_master_start(run.path(), &standard).unwrap();
                let listener = std::os::unix::net::UnixListener::bind(&standard).unwrap();
                fs::rename(&standard, &socket).unwrap();
                listener
            } else {
                std::os::unix::net::UnixListener::bind(&socket).unwrap()
            };
            let metadata = fs::symlink_metadata(&socket).unwrap();
            let boot = [0u8; 16];
            let legacy_record = serde_json::json!({
                "format": "git-on-ssh-control-v1",
                "device": metadata.dev(),
                "inode": metadata.ino(),
                "master": { "pid": std::process::id(), "scope": { "boot": boot } },
            });
            fs::write(
                run.path().join(SSH_CONTROL_OWNER_FILE),
                serde_json::to_vec(&legacy_record).unwrap(),
            )
            .unwrap();
            drop(listener);
            stop_connection(&standard).unwrap();
            assert!(!socket.exists());
        }
    }

    #[test]
    fn direct_owner_publication_can_retry_after_a_write_error() {
        let run = tempfile::tempdir().unwrap();
        let error = write_recovery_record_directly(run.path(), SSH_CONTROL_OWNER_FILE, |record| {
            record.write_all(b"{")?;
            Err(std::io::Error::from_raw_os_error(libc::ENOSPC).into())
        })
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .unwrap()
                .raw_os_error(),
            Some(libc::ENOSPC)
        );
        write_recovery_record_directly(run.path(), SSH_CONTROL_OWNER_FILE, |record| {
            Ok(record.write_all(b"{}")?)
        })
        .unwrap();
        assert_eq!(
            fs::read(run.path().join(SSH_CONTROL_OWNER_FILE)).unwrap(),
            b"{}"
        );
    }

    #[test]
    fn library_ssh_start_is_exclusive_until_the_lock_is_released() {
        let run = tempfile::tempdir().unwrap();
        let socket = run.path().join(SSH_CONTROL_SOCKET);
        let lock = lock_library_ssh_start(run.path(), &socket).unwrap();
        assert!(lock_library_ssh_start(run.path(), &socket).is_err());
        assert_eq!(
            unsafe { libc::flock(lock.file.as_raw_fd(), libc::LOCK_UN) },
            0
        );
        drop(lock);
        assert!(run.path().join(SSH_MASTER_MARKER).is_file());
        let existing = lock_library_ssh_start(run.path(), &socket).unwrap();
        assert!(!existing.created);
    }

    #[test]
    fn library_ssh_start_preserves_an_existing_file() {
        let run = tempfile::tempdir().unwrap();
        let marker = run.path().join(SSH_MASTER_MARKER);
        fs::write(&marker, b"existing file").unwrap();
        let socket = run.path().join(SSH_CONTROL_SOCKET);
        assert!(lock_library_ssh_start(run.path(), &socket).is_err());
        assert_eq!(fs::read(marker).unwrap(), b"existing file");
    }

    #[test]
    fn recovery_checks_the_startup_identity_at_the_alternate_name() {
        let run = tempfile::tempdir_in("/tmp").unwrap();
        let selected = run.path().join(SSH_CONTROL_SOCKET);
        let alternate = run.path().join(SHORT_SSH_CONTROL_SOCKET);
        let _listener = std::os::unix::net::UnixListener::bind(&alternate).unwrap();
        let metadata = fs::symlink_metadata(&alternate).unwrap();
        let mut marker = register_ssh_master_start(run.path(), &selected).unwrap();
        serde_json::to_writer(&mut marker, &[metadata.dev(), metadata.ino()]).unwrap();

        let error = stop_connection(&selected).unwrap_err();
        assert!(error
            .to_string()
            .contains("unavailable for a live control socket"));
    }

    #[test]
    fn recovery_ignores_replacement_with_a_different_identity() {
        let run = tempfile::tempdir_in("/tmp").unwrap();
        let selected = run.path().join(SSH_CONTROL_SOCKET);
        let original = File::create(run.path().join("former-owner"))
            .unwrap()
            .metadata()
            .unwrap();
        let mut marker = register_ssh_master_start(run.path(), &selected).unwrap();
        serde_json::to_writer(&mut marker, &[original.dev(), original.ino()]).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&selected).unwrap();

        stop_connection(&selected).unwrap();
        assert!(selected.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mux_sender_credentials_identify_the_writing_child() {
        let (reader, writer) = UnixStream::pair().unwrap();
        enable_mux_credentials(&reader).unwrap();
        let mut child = Command::new("printf")
            .arg("x")
            .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        let mut reply = [0];
        let sender =
            receive_mux_sender(&reader, &mut reply, Instant::now() + Duration::from_secs(5));
        assert!(child.wait().unwrap().success());
        assert_eq!(sender.unwrap(), (1, pid));
        assert_eq!(&reply, b"x");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn saved_master_exit_requires_the_original_scope() {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let master = SshMasterIdentity::observe(child.id() as libc::pid_t);
        let exited_while_running = master.is_some_and(|master| master.has_exited(Duration::ZERO));
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        let mut master = master.unwrap();

        assert!(!exited_while_running);
        assert!(master.has_exited(Duration::ZERO));
        master.scope.boot[0] ^= 1;
        assert!(!master.has_exited(Duration::ZERO));
    }

    #[test]
    fn recovery_keeps_a_live_endpoint_when_the_registered_owner_is_stale() {
        let run = tempfile::tempdir_in("/tmp").unwrap();
        let socket = run.path().join(SSH_CONTROL_SOCKET);
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let metadata = fs::symlink_metadata(&socket).unwrap();
        File::create(run.path().join(SSH_MASTER_MARKER))
            .unwrap()
            .set_permissions(fs::Permissions::from_mode(0o000))
            .unwrap();
        fs::write(
            run.path().join(SSH_CONTROL_OWNER_FILE),
            serde_json::to_vec(&SocketOwner {
                format: "git-on-ssh-control-v1".into(),
                device: metadata.dev(),
                inode: metadata.ino() ^ 1,
                client: None,
                master: None,
            })
            .unwrap(),
        )
        .unwrap();
        let error = stop_connection(&socket).unwrap_err();
        assert!(error
            .to_string()
            .contains("unavailable for a live control socket"));
        assert!(socket.exists());
    }

    #[test]
    fn recovery_checks_only_the_socket_selected_at_startup() {
        for (selected, unused) in [
            (SSH_CONTROL_SOCKET, SHORT_SSH_CONTROL_SOCKET),
            (SHORT_SSH_CONTROL_SOCKET, SSH_CONTROL_SOCKET),
        ] {
            let run = tempfile::tempdir_in("/tmp").unwrap();
            let standard = run.path().join(SSH_CONTROL_SOCKET);
            let selected = run.path().join(selected);
            let unused = run.path().join(unused);
            register_ssh_master_start(run.path(), &selected).unwrap();

            let _unused_listener = std::os::unix::net::UnixListener::bind(&unused).unwrap();
            stop_connection(&standard).unwrap();
            assert!(unused.exists());

            let _selected_listener = std::os::unix::net::UnixListener::bind(&selected).unwrap();
            let error = stop_connection(&standard).unwrap_err();
            assert!(error
                .to_string()
                .contains("unavailable for a live control socket"));
            assert!(selected.exists());
        }
    }

    #[test]
    fn scp_transport_locates_the_separator_after_a_bracketed_host() {
        let url = OsStr::new("git@[2001:db8::1]:owner/repo.git");
        assert_eq!(scp_separator(url.as_bytes()), Some(17));
        let (host, port, path) = ssh_target(url).unwrap();
        assert_eq!(host, "git@2001:db8::1");
        assert_eq!(port, None);
        assert_eq!(path, b"owner/repo.git");
        assert_eq!(scp_separator(b"ext::example"), None);
        assert_eq!(scp_separator(b"https://example.invalid/a.git"), None);
    }
    #[test]
    fn mux_shutdown_rejects_invalid_greetings_before_termination() {
        for greeting in [
            vec![0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 5],
            vec![0, 1, 0, 1],
            vec![0, 0, 0, 9, 0, 0, 0, 1, 0, 0, 0, 4, 0],
        ] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let peer = std::thread::spawn(move || {
                let mut hello = [0; 12];
                server.read_exact(&mut hello).unwrap();
                server.write_all(&greeting).unwrap();
                server
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut termination = [0; 12];
                assert_eq!(server.read(&mut termination).unwrap(), 0);
            });
            assert!(
                exchange_mux_shutdown(&mut client, Instant::now() + Duration::from_secs(1))
                    .is_err()
            );
            drop(client);
            peer.join().unwrap();
        }
    }
    #[test]
    fn mux_shutdown_accepts_eof_after_termination_request() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || {
            let mut request = [0; 12];
            server.read_exact(&mut request).unwrap();
            server
                .write_all(&[0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 4])
                .unwrap();
            server.read_exact(&mut request).unwrap();
            assert_eq!(request, [0, 0, 0, 8, 0x10, 0, 0, 5, 0, 0, 0, 0]);
            server.shutdown(std::net::Shutdown::Both).unwrap();
        });
        let shutdown = exchange_mux_shutdown(&mut client, Instant::now() + Duration::from_secs(1));
        drop(client);
        peer.join().unwrap();
        assert!(matches!(shutdown.unwrap(), MuxShutdown::Closed));
    }
    #[test]
    fn mux_shutdown_rejects_nonmatching_acknowledgements() {
        for reply in [[0x80, 0, 0, 1, 0, 0, 0, 1], [0x80, 0, 0, 2, 0, 0, 0, 0]] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            let peer = std::thread::spawn(move || {
                let mut request = [0; 12];
                server.read_exact(&mut request).unwrap();
                server
                    .write_all(&[0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 4])
                    .unwrap();
                server.read_exact(&mut request).unwrap();
                server.write_all(&8u32.to_be_bytes()).unwrap();
                server.write_all(&reply).unwrap();
            });
            assert!(
                exchange_mux_shutdown(&mut client, Instant::now() + Duration::from_secs(1))
                    .is_err()
            );
            peer.join().unwrap();
        }
    }
    #[test]
    fn mux_shutdown_deadline_cannot_be_extended_by_partial_packets() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || {
            let mut hello = [0; 12];
            server.read_exact(&mut hello).unwrap();
            for byte in [0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 4] {
                if server.write_all(&[byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let start = Instant::now();
        assert!(exchange_mux_shutdown(&mut client, start + Duration::from_millis(60)).is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(client);
        peer.join().unwrap();
    }
}
