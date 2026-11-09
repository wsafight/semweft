use crate::{
    config::{self, Resolved},
    engine::Engine,
    query::{self, QueryService},
};
use anyhow::{Context, Result, bail};
#[cfg(not(windows))]
use interprocess::local_socket::GenericFilePath;
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use interprocess::{
    ConnectWaitMode,
    local_socket::{
        ConnectOptions, ListenerNonblockingMode, ListenerOptions, Name, Stream, prelude::*,
    },
};
use notify::{RecursiveMode, Watcher};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_REQUEST_LINE: usize = 32 * 1024 * 1024;
const MAX_RESPONSE_LINE: usize = 128 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_GRACE: Duration = Duration::from_secs(2);
const IO_POLL_INTERVAL: Duration = Duration::from_millis(5);

fn is_cancelled(cancelled: Option<&AtomicBool>) -> bool {
    cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

fn check_cancelled(cancelled: Option<&AtomicBool>) -> Result<()> {
    if is_cancelled(cancelled) {
        bail!("cancelled: client cancelled this request");
    }
    Ok(())
}

fn cancellation_io_error() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "operation cancelled")
}

fn finish_io<T>(result: io::Result<T>, restore: io::Result<()>) -> io::Result<T> {
    match (result, restore) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(value), Ok(())) => Ok(value),
    }
}

// interprocess supports socket timeouts on Unix, but its synchronous Windows
// named-pipe implementation returns Unsupported. Polling nonblocking I/O keeps
// the same bounded behavior on both without introducing an async runtime here.
fn read_line_bounded(
    stream: &mut Stream,
    maximum: usize,
    deadline: Instant,
    cancelled: Option<&AtomicBool>,
) -> io::Result<Option<Vec<u8>>> {
    stream.set_nonblocking(true)?;
    let result = (|| {
        let mut line = Vec::with_capacity(maximum.min(8192));
        let mut chunk = [0; 8192];
        loop {
            if is_cancelled(cancelled) {
                return Err(cancellation_io_error());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "line read timed out",
                ));
            }
            match stream.read(&mut chunk) {
                Ok(0) if line.is_empty() => return Ok(None),
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "connection closed in the middle of a line",
                    ));
                }
                Ok(count) => {
                    if let Some(end) = chunk[..count].iter().position(|byte| *byte == b'\n') {
                        if line.len().saturating_add(end) > maximum {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "line exceeds configured limit",
                            ));
                        }
                        if end + 1 != count {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "multiple messages on a single-use connection",
                            ));
                        }
                        line.extend_from_slice(&chunk[..end]);
                        return Ok(Some(line));
                    }
                    if line.len().saturating_add(count) > maximum {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "line exceeds configured limit",
                        ));
                    }
                    line.extend_from_slice(&chunk[..count]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(
                        IO_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    })();
    finish_io(result, stream.set_nonblocking(false))
}

fn write_all_bounded(
    stream: &mut Stream,
    mut bytes: &[u8],
    deadline: Instant,
    cancelled: Option<&AtomicBool>,
) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let result = (|| {
        while !bytes.is_empty() {
            if is_cancelled(cancelled) {
                return Err(cancellation_io_error());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "line write timed out",
                ));
            }
            match stream.write(bytes) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => bytes = &bytes[count..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(
                        IO_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })();
    finish_io(result, stream.set_nonblocking(false))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StreamHealth {
    Healthy,
    Closed,
}

fn stream_health(stream: &mut Stream) -> Result<StreamHealth> {
    stream
        .set_nonblocking(true)
        .context("daemon_unavailable: cannot configure daemon health check")?;
    let mut byte = [0];
    let status = stream.read(&mut byte);
    let restore = stream.set_nonblocking(false);
    if let Err(error) = restore {
        bail!("daemon_unavailable: cannot restore daemon connection: {error}");
    }
    match status {
        Ok(0) => Ok(StreamHealth::Closed),
        Ok(1) => bail!("daemon_incompatible: unexpected data on daemon lease connection"),
        Ok(_) => unreachable!("one-byte health probe returned more than one byte"),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(StreamHealth::Healthy),
        Err(error) => bail!("daemon_unavailable: daemon health check failed: {error}"),
    }
}

fn file_signature(
    resolved: &Resolved,
    external: &[PathBuf],
) -> Result<BTreeMap<PathBuf, (u64, std::time::SystemTime)>> {
    let exclude = config::exclusions(&resolved.config.workspace.exclude)?;
    let root = resolved.root.clone();
    let cache = resolved.cache.clone();
    let index = resolved.index_dir.clone();
    let signature_roots = std::iter::once(root.clone())
        .chain(external.iter().cloned())
        .collect::<Vec<_>>();
    let mut builder = ignore::WalkBuilder::new(&root);
    for path in external {
        builder.add(path);
    }
    let walker = builder
        .hidden(false)
        .follow_links(false)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .git_ignore(resolved.config.workspace.respect_gitignore)
        .filter_entry(move |entry| {
            let path = entry.path();
            let relative = signature_roots
                .iter()
                .filter_map(|root| path.strip_prefix(root).ok())
                .min_by_key(|p| p.components().count())
                .unwrap_or(path);
            !matches!(
                entry.file_name().to_str(),
                Some(
                    ".git"
                        | ".semweft"
                        | "node_modules"
                        | ".next"
                        | ".nuxt"
                        | ".yarn"
                        | "dist"
                        | "coverage"
                )
            ) && !path.starts_with(&cache)
                && !path.starts_with(&index)
                && !exclude.is_match(relative)
                && !exclude.is_match(relative.join("__contents__"))
        })
        .build();
    let mut files = BTreeMap::new();
    for entry in walker {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy();
        if !entry.file_type().is_some_and(|t| t.is_file())
            || !(name.ends_with(".rs")
                || semweft_query::is_go_build_input(&name)
                || crate::web::is_source(&name)
                || matches!(
                    name.as_ref(),
                    "Cargo.toml"
                        | "package.json"
                        | "package-lock.json"
                        | "pnpm-lock.yaml"
                        | "yarn.lock"
                        | "tsconfig.json"
                        | "jsconfig.json"
                        | "go.mod"
                        | "go.sum"
                        | "go.work"
                        | "go.work.sum"
                        | "Cargo.lock"
                        | "semweft.toml"
                        | "rust-toolchain"
                        | "rust-toolchain.toml"
                        | ".gitignore"
                        | ".ignore"
                        | "config.toml"
                ))
        {
            continue;
        }
        let meta = entry.metadata()?;
        files.insert(entry.path().to_owned(), (meta.len(), meta.modified()?));
    }
    Ok(files)
}

fn external_roots(engine: &Engine) -> Vec<PathBuf> {
    let state = engine.state.lock().unwrap();
    state
        .coordinator
        .latest()
        .and_then(|v| {
            v.snapshot
                .manifest
                .files
                .get(crate::dependencies::MAP)
                .cloned()
        })
        .and_then(|f| serde_json::from_str::<BTreeMap<String, String>>(&f.content).ok())
        .into_iter()
        .flat_map(|map| map.into_values().map(PathBuf::from))
        .filter(|p| !p.starts_with(&state.resolved.root))
        .collect()
}

pub use semweft_protocol::DaemonRequest as Request;

fn cache_identity(resolved: &Resolved) -> String {
    semweft_core::digest(resolved.cache.to_string_lossy().into_owned())[..16].into()
}

#[cfg(windows)]
pub(crate) fn endpoint_name(resolved: &Resolved) -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    format!(
        "semweft-{}-{}-{}",
        semweft_core::digest(user),
        resolved.workspace_id,
        cache_identity(resolved)
    )
}

fn name(resolved: &Resolved) -> Result<Name<'static>> {
    #[cfg(windows)]
    {
        Ok(endpoint_name(resolved)
            .to_ns_name::<GenericNamespaced>()?
            .into_owned())
    }
    #[cfg(not(windows))]
    {
        let endpoint = endpoint(resolved);
        Ok(endpoint.to_fs_name::<GenericFilePath>()?.into_owned())
    }
}
#[cfg(not(windows))]
pub(crate) fn endpoint(resolved: &Resolved) -> PathBuf {
    let path = resolved.cache.join("daemon.sock");
    if path.as_os_str().len() < 100 {
        return path;
    }
    let user = std::env::var("USER").unwrap_or_default();
    let workspace = resolved
        .workspace_id
        .get(..35)
        .unwrap_or(&resolved.workspace_id);
    // An explicit cache override is a separate daemon instance. Without this
    // discriminator, isolated caches for one workspace all connect to whichever
    // fallback socket happened to be created first.
    PathBuf::from("/tmp")
        .join(format!("semweft-{}", &semweft_core::digest(user)[..16]))
        .join(format!("{workspace}-{}.sock", cache_identity(resolved)))
}
fn connect(resolved: &Resolved) -> Result<Stream> {
    ConnectOptions::new()
        .name(name(resolved)?)
        .wait_mode(ConnectWaitMode::Timeout(CONNECT_TIMEOUT))
        .connect_sync()
        .context("daemon_unavailable: cannot connect to shared daemon")
}

fn request_budget(args: &Value) -> Duration {
    Duration::from_millis(args["timeout_ms"].as_u64().unwrap_or(5000).clamp(1, 60000))
}

fn write_request(
    stream: &mut Stream,
    resolved: &Resolved,
    method: &str,
    args: Value,
    request_id: Option<String>,
    cancelled: Option<&AtomicBool>,
) -> Result<Duration> {
    check_cancelled(cancelled)?;
    let response_timeout = request_budget(&args) + RESPONSE_GRACE;
    let request = Request {
        protocol: semweft_protocol::DAEMON_PROTOCOL.into(),
        workspace_id: resolved.workspace_id.clone(),
        config_hash: resolved.analysis_hash(),
        method: method.into(),
        args,
        request_id,
    };
    let mut line = serde_json::to_vec(&request)?;
    if line.len() > MAX_REQUEST_LINE {
        bail!("invalid_argument: daemon request exceeds {MAX_REQUEST_LINE} bytes");
    }
    line.push(b'\n');
    write_all_bounded(stream, &line, Instant::now() + WRITE_TIMEOUT, cancelled).map_err(
        |error| match error.kind() {
            io::ErrorKind::Interrupted => {
                anyhow::anyhow!("cancelled: client cancelled this request")
            }
            _ => anyhow::anyhow!("daemon_unavailable: cannot send daemon request: {error}"),
        },
    )?;
    stream.flush()?;
    Ok(response_timeout)
}

fn response_io_error(error: io::Error) -> anyhow::Error {
    match error.kind() {
        io::ErrorKind::Interrupted => anyhow::anyhow!("cancelled: client cancelled this request"),
        io::ErrorKind::InvalidData => {
            anyhow::anyhow!("daemon_incompatible: invalid or oversized daemon response: {error}")
        }
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            anyhow::anyhow!("daemon_unavailable: daemon response timed out")
        }
        _ => anyhow::anyhow!("daemon_unavailable: daemon disconnected: {error}"),
    }
}

fn read_response(
    mut stream: Stream,
    timeout: Duration,
    cancelled: Option<&AtomicBool>,
) -> Result<(Stream, Value)> {
    let line = read_line_bounded(
        &mut stream,
        MAX_RESPONSE_LINE,
        Instant::now() + timeout,
        cancelled,
    )
    .map_err(response_io_error)?
    .context("daemon_unavailable: daemon closed connection")?;
    let value =
        serde_json::from_slice(&line).context("daemon_incompatible: invalid daemon response")?;
    Ok((stream, value))
}

pub fn ensure(resolved: &Resolved) -> Result<()> {
    if connect(resolved).is_ok() {
        return Ok(());
    }
    config::private_dir(&resolved.cache)?;
    let startup = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(resolved.cache.join("startup.lock"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match startup.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                if connect(resolved).is_ok() {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    bail!("daemon_unavailable: concurrent daemon startup timed out");
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => bail!("daemon_unavailable: startup lock failed: {e}"),
        }
    }
    if connect(resolved).is_ok() {
        return Ok(());
    }
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("__daemon").arg("--workspace").arg(&resolved.root);
    if let Some(path) = &resolved.config_path {
        cmd.arg("--config").arg(path);
    }
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(resolved.cache.join("daemon.log"))?;
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000008 | 0x00000200);
    }
    let mut child = cmd
        .spawn()
        .context("daemon_unavailable: failed to spawn shared daemon")?;
    loop {
        if connect(resolved).is_ok() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            bail!(
                "daemon_unavailable: daemon startup failed ({status}); inspect {}",
                resolved.cache.join("daemon.log").display()
            );
        }
        if Instant::now() >= deadline {
            bail!("daemon_unavailable: daemon startup timed out");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn call(resolved: &Resolved, method: &str, args: Value) -> Result<Value> {
    ensure(resolved)?;
    let mut stream = connect(resolved)?;
    let timeout = write_request(&mut stream, resolved, method, args, None, None)?;
    Ok(read_response(stream, timeout, None)?.1)
}
pub fn call_with_id_cancellable(
    resolved: &Resolved,
    lease: &Mutex<Lease>,
    method: &str,
    args: Value,
    id: &str,
    cancelled: Option<&AtomicBool>,
) -> Result<Value> {
    check_cancelled(cancelled)?;
    let mut stream = {
        let mut lease = lease.lock().unwrap();
        lease.reconnect_cancellable(resolved, cancelled)?;
        // Do not start another daemon here: this request must use the instance
        // on which this MCP session has just registered its watch lease.
        connect(resolved)?
    };
    let timeout = write_request(
        &mut stream,
        resolved,
        method,
        args,
        Some(id.into()),
        cancelled,
    )?;
    // Dropping this stream on cancellation closes the request connection. The
    // daemon's separate __cancel request stops the registered computation.
    Ok(read_response(stream, timeout, cancelled)?.1)
}
pub struct Lease {
    stream: Option<Stream>,
}
impl Lease {
    pub fn reconnect_cancellable(
        &mut self,
        resolved: &Resolved,
        cancelled: Option<&AtomicBool>,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        if let Some(stream) = self.stream.as_mut() {
            match stream_health(stream) {
                Ok(StreamHealth::Healthy) => return Ok(()),
                Ok(StreamHealth::Closed) => {
                    self.stream = None;
                }
                Err(error) => {
                    self.stream = None;
                    return Err(error);
                }
            }
        }
        // EOF is the only health result which transparently establishes a new
        // lease. Protocol errors are reported instead of being hidden by retry.
        *self = lease_cancellable(resolved, cancelled)?;
        Ok(())
    }
}
pub fn lease(resolved: &Resolved) -> Result<Lease> {
    lease_cancellable(resolved, None)
}
fn lease_cancellable(resolved: &Resolved, cancelled: Option<&AtomicBool>) -> Result<Lease> {
    ensure(resolved)?;
    check_cancelled(cancelled)?;
    let mut stream = connect(resolved)?;
    let timeout = write_request(&mut stream, resolved, "__lease", json!({}), None, cancelled)?;
    let (stream, value) = read_response(stream, timeout, cancelled)?;
    if value.get("error").is_some() {
        bail!("daemon_unavailable: lease rejected: {value}");
    }
    Ok(Lease {
        stream: Some(stream),
    })
}
pub fn stop(resolved: &Resolved) -> Result<Value> {
    if connect(resolved).is_err() {
        return Ok(json!({"schema_version":"0.1","stopped":true}));
    }
    call(resolved, "__stop", json!({}))
}

struct Scanning(Arc<AtomicBool>);
impl Drop for Scanning {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}
struct Active(Arc<AtomicUsize>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn try_acquire(active: &Arc<AtomicUsize>, maximum: usize) -> Option<Active> {
    active
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
            (count < maximum).then_some(count + 1)
        })
        .ok()
        .map(|_| Active(active.clone()))
}

fn response_line(value: &Value, maximum: usize) -> Result<Vec<u8>> {
    let mut line = serde_json::to_vec(value)?;
    if line.len() > maximum {
        line = serde_json::to_vec(&query::error_value(&anyhow::anyhow!(
            "invalid_argument: daemon response exceeds {maximum} bytes; request a smaller page"
        )))?;
    }
    if line.len() > maximum {
        bail!("internal_error: daemon error response exceeds {maximum} bytes");
    }
    line.push(b'\n');
    Ok(line)
}

fn write_response(stream: &mut Stream, value: &Value) -> Result<()> {
    let line = response_line(value, MAX_RESPONSE_LINE)?;
    write_all_bounded(stream, &line, Instant::now() + WRITE_TIMEOUT, None)
        .context("daemon_unavailable: cannot write daemon response")?;
    stream.flush()?;
    Ok(())
}
fn start_watcher(
    resolved: &Resolved,
    dirty: Arc<AtomicBool>,
    engine: Arc<Engine>,
) -> Result<Box<dyn Watcher>> {
    let handler = |dirty: Arc<AtomicBool>| {
        let cache = resolved.cache.clone();
        let index = resolved.index_dir.clone();
        let engine = engine.clone();
        move |event: notify::Result<notify::Event>| {
            if event.is_err() {
                engine.invalidate_inputs(&[], true);
                dirty.store(true, Ordering::SeqCst);
            }
            if let Ok(event) = event
                && (event.need_rescan() || !event.kind.is_access())
                && (event.need_rescan()
                    || event
                        .paths
                        .iter()
                        .any(|p| !p.starts_with(&cache) && !p.starts_with(&index)))
            {
                engine.invalidate_inputs(&event.paths, event.need_rescan());
                dirty.store(true, Ordering::SeqCst);
            }
        }
    };
    let native = notify::recommended_watcher(handler(dirty.clone())).and_then(|mut native| {
        native.watch(&resolved.root, RecursiveMode::Recursive)?;
        Ok(native)
    });
    let watcher: Box<dyn Watcher> = match native {
        Ok(native) => Box::new(native),
        _ => {
            eprintln!("Native file events unavailable; using notify content polling (500ms)");
            let mut polling = notify::PollWatcher::new(
                handler(dirty.clone()),
                notify::Config::default()
                    .with_poll_interval(Duration::from_millis(500))
                    .with_compare_contents(false),
            )?;
            polling.watch(&resolved.root, RecursiveMode::Recursive)?;
            Box::new(polling)
        }
    };
    Ok(watcher)
}

pub fn serve(resolved: Resolved) -> Result<()> {
    config::private_dir(&resolved.cache)?;
    config::private_dir(&resolved.index_dir)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(resolved.cache.join("daemon.lock"))?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(resolved.index_dir.join("writer.lock"))?;
    writer
        .try_lock()
        .map_err(|e| anyhow::anyhow!("config_conflict: index directory has another writer: {e}"))?;
    #[cfg(not(windows))]
    {
        let endpoint = endpoint(&resolved);
        config::private_dir(endpoint.parent().unwrap())?;
        if endpoint.exists() {
            fs::remove_file(&endpoint)?;
        }
        config::atomic_write(
            &resolved.cache.join("endpoint.json"),
            &serde_json::to_vec(
                &json!({"endpoint":endpoint,"protocol":"0.1","workspace_id":resolved.workspace_id}),
            )?,
        )?;
    }
    let listener = ListenerOptions::new()
        .name(name(&resolved)?)
        .nonblocking(ListenerNonblockingMode::Accept)
        .create_sync()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(endpoint(&resolved), fs::Permissions::from_mode(0o600))?;
    }
    let engine = Engine::new(resolved.clone())?;
    let service = Arc::new(QueryService::new(engine.clone()));
    let active = Arc::new(AtomicUsize::new(0));
    let leases = Arc::new(AtomicUsize::new(0));
    let stopping = Arc::new(AtomicBool::new(false));
    let dirty = Arc::new(AtomicBool::new(false));
    let scanning = Arc::new(AtomicBool::new(false));
    let mut watcher: Option<Box<dyn Watcher>> = None;
    let mut idle_since = Instant::now();
    let mut last_scan = Instant::now();
    let mut last_file_check = Instant::now();
    let mut last_reconcile = Instant::now();
    let mut signature = BTreeMap::new();
    loop {
        match listener.accept() {
            Ok(stream) => {
                idle_since = Instant::now();
                let Some(guard) = try_acquire(&active, MAX_CONNECTIONS) else {
                    // Do not create an unbounded thread (or let an idle client
                    // occupy a slot) beyond the fixed connection budget.
                    drop(stream);
                    continue;
                };
                let service = service.clone();
                let leases = leases.clone();
                let stopping = stopping.clone();
                let resolved = resolved.clone();
                thread::spawn(move || {
                    let _guard = guard;
                    if let Err(error) = handle(stream, &resolved, service, leases, stopping) {
                        eprintln!("IPC: {error:#}");
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
        let indexed = engine.state.lock().unwrap().coordinator.latest().is_some();
        if leases.load(Ordering::SeqCst) > 0 && indexed && watcher.is_none() {
            let current = engine.state.lock().unwrap().resolved.clone();
            watcher = Some(start_watcher(&current, dirty.clone(), engine.clone())?);
            signature = file_signature(&current, &external_roots(&engine))?;
            dirty.store(true, Ordering::SeqCst);
        } else if leases.load(Ordering::SeqCst) == 0 && watcher.is_some() {
            watcher = None;
            signature.clear();
        }
        if watcher.is_some() && last_file_check.elapsed() > Duration::from_millis(500) {
            // Recover from dropped/coalesced native notifications without hashing build outputs.
            let current = engine.state.lock().unwrap().resolved.clone();
            match file_signature(&current, &external_roots(&engine)) {
                Ok(next) => {
                    if next != signature {
                        dirty.store(true, Ordering::SeqCst);
                        signature = next;
                    }
                }
                Err(error) => eprintln!("file metadata check: {error:#}"),
            }
            last_file_check = Instant::now();
        }
        if watcher.is_some() && last_reconcile.elapsed() >= Duration::from_secs(5) {
            engine.invalidate_inputs(&[], true);
            dirty.store(true, Ordering::SeqCst);
            last_reconcile = Instant::now();
        }
        if leases.load(Ordering::SeqCst) > 0
            && last_scan.elapsed() > Duration::from_millis(100)
            && !scanning.load(Ordering::SeqCst)
            && dirty.swap(false, Ordering::SeqCst)
        {
            let indexed = engine.state.lock().unwrap().coordinator.latest().is_some();
            if indexed {
                scanning.store(true, Ordering::SeqCst);
                let engine = engine.clone();
                let guard = Scanning(scanning.clone());
                let dirty = dirty.clone();
                thread::spawn(move || {
                    let _guard = guard;
                    if let Err(error) = engine.scan_incremental() {
                        eprintln!("index refresh: {error:#}");
                        dirty.store(true, Ordering::SeqCst);
                    }
                });
            }
            last_scan = Instant::now();
        }
        let (busy, idle_timeout) = {
            let state = engine.state.lock().unwrap();
            (
                state.refreshing,
                state.resolved.config.daemon.idle_timeout_ms,
            )
        };
        let busy = busy || scanning.load(Ordering::SeqCst);
        if active.load(Ordering::SeqCst) > 0 || busy {
            idle_since = Instant::now();
        }
        if (stopping.load(Ordering::SeqCst) && active.load(Ordering::SeqCst) == 0 && !busy)
            || (active.load(Ordering::SeqCst) == 0
                && !busy
                && idle_since.elapsed() > Duration::from_millis(idle_timeout))
        {
            engine.shutdown();
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
fn handle(
    mut stream: Stream,
    resolved: &Resolved,
    service: Arc<QueryService>,
    leases: Arc<AtomicUsize>,
    stopping: Arc<AtomicBool>,
) -> Result<()> {
    // macOS accepted descriptors may inherit the listener's O_NONBLOCK flag.
    stream.set_nonblocking(false)?;
    let line = match read_line_bounded(
        &mut stream,
        MAX_REQUEST_LINE,
        Instant::now() + HANDSHAKE_TIMEOUT,
        None,
    ) {
        Ok(None) => return Ok(()),
        Ok(Some(line)) => line,
        Err(error) => {
            let error = match error.kind() {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    anyhow::anyhow!("timeout: daemon request handshake timed out")
                }
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => anyhow::anyhow!(
                    "daemon_incompatible: invalid or oversized daemon request: {error}"
                ),
                _ => anyhow::anyhow!("daemon_unavailable: cannot read daemon request: {error}"),
            };
            write_response(&mut stream, &query::error_value(&error))?;
            return Ok(());
        }
    };
    let request: Request = match serde_json::from_slice(&line) {
        Ok(request) => request,
        Err(error) => {
            let error = anyhow::Error::new(error).context("daemon_incompatible: invalid request");
            write_response(&mut stream, &query::error_value(&error))?;
            return Ok(());
        }
    };
    let deadline = Instant::now() + request_budget(&request.args);
    let result = (|| -> Result<Value> {
        if request.protocol != semweft_protocol::DAEMON_PROTOCOL
            || request.workspace_id != resolved.workspace_id
        {
            bail!("daemon_incompatible: protocol or workspace mismatch");
        }
        let updated =
            crate::config::resolve(Some(&resolved.root), resolved.config_path.as_deref())?;
        if request.config_hash != updated.analysis_hash() {
            bail!(
                "config_conflict: client analysis configuration differs from current workspace configuration"
            );
        }
        match request.method.as_str() {
            "__cancel" => {
                let id = request.args["id"]
                    .as_str()
                    .context("invalid_argument: cancellation requires id")?;
                service.cancel(id);
                Ok(json!({"schema_version":"0.1","cancelled":true}))
            }
            "__trust_changed" => {
                service.engine.trust_changed()?;
                Ok(json!({"schema_version":"0.1","updated":true}))
            }
            "__snapshots" => service.engine.snapshots(&request.args),
            "__desktop_sources" => crate::desktop::sources(&service, &request.args),
            "__desktop_context" => crate::desktop::context(resolved, deadline),
            "__desktop_review" => crate::desktop::review(resolved, &request.args),
            "__review_status" => crate::desktop::review_status(&service, resolved, &request.args),
            "__review_request" => {
                crate::desktop::review_request(&service, resolved, &request.args, deadline)
            }
            "__lease" => Ok(json!({"schema_version":"0.1","connected":true})),
            "__stop" => {
                if leases.load(Ordering::SeqCst) > 0 {
                    bail!("config_conflict: active MCP or watch clients prevent shutdown");
                }
                stopping.store(true, Ordering::SeqCst);
                Ok(json!({"schema_version":"0.1","stopped":true}))
            }
            method => service.execute_registered(
                request.request_id.as_deref(),
                method,
                request.args,
                deadline,
            ),
        }
    })();
    let mut value = match result {
        Ok(value) => value,
        Err(error) => query::error_value(&error),
    };
    if request.method == "index_status" {
        value["clients"] =
            json!({"watch_leases":leases.load(Ordering::SeqCst),"daemon_pid":std::process::id()});
    }
    // Register before acknowledging, so a recovered bridge cannot query a
    // daemon which still reports zero clients.
    let _lease = if request.method == "__lease" && value.get("error").is_none() {
        leases.fetch_add(1, Ordering::SeqCst);
        Some(Active(leases))
    } else {
        None
    };
    write_response(&mut stream, &value)?;
    if request.method == "__lease" && value.get("error").is_none() {
        // A successful lease stays open only to observe its owner's lifetime;
        // no second protocol message is valid on this connection.
        let mut byte = [0];
        loop {
            match stream.read(&mut byte) {
                Ok(0) | Ok(1) => break,
                Ok(_) => unreachable!("one-byte lease read returned more than one byte"),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn stream_pair() -> (Stream, std::os::unix::net::UnixStream) {
        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        (
            interprocess::os::unix::uds_local_socket::Stream::from(stream).into(),
            peer,
        )
    }

    #[cfg(unix)]
    #[test]
    fn one_byte_health_probe_reuses_idle_streams_and_rejects_protocol_data() {
        let (mut stream, mut peer) = stream_pair();
        assert_eq!(stream_health(&mut stream).unwrap(), StreamHealth::Healthy);
        assert_eq!(stream_health(&mut stream).unwrap(), StreamHealth::Healthy);
        peer.write_all(b"!").unwrap();
        let error = stream_health(&mut stream).unwrap_err();
        assert!(error.to_string().starts_with("daemon_incompatible:"));
        drop(peer);
        assert_eq!(stream_health(&mut stream).unwrap(), StreamHealth::Closed);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_line_reader_handles_empty_oversized_and_complete_lines() {
        let (mut stream, peer) = stream_pair();
        drop(peer);
        assert!(
            read_line_bounded(
                &mut stream,
                8,
                Instant::now() + Duration::from_secs(1),
                None,
            )
            .unwrap()
            .is_none()
        );

        let (mut stream, mut peer) = stream_pair();
        peer.write_all(b"123456789").unwrap();
        let error = read_line_bounded(
            &mut stream,
            8,
            Instant::now() + Duration::from_secs(1),
            None,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let (mut stream, mut peer) = stream_pair();
        peer.write_all(b"{}\n").unwrap();
        assert_eq!(
            read_line_bounded(
                &mut stream,
                8,
                Instant::now() + Duration::from_secs(1),
                None,
            )
            .unwrap(),
            Some(b"{}".to_vec())
        );
    }

    #[cfg(unix)]
    #[test]
    fn unresponsive_daemon_response_has_a_bounded_deadline() {
        let (stream, _peer) = stream_pair();
        let started = Instant::now();
        let error = read_response(stream, Duration::from_millis(30), None).unwrap_err();
        assert!(error.to_string().starts_with("daemon_unavailable:"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_response_returns_and_closes_its_connection_promptly() {
        let (stream, mut peer) = stream_pair();
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(30));
                cancelled.store(true, Ordering::SeqCst);
            });
            let error =
                read_response(stream, Duration::from_secs(60), Some(&cancelled)).unwrap_err();
            assert!(error.to_string().starts_with("cancelled:"));
        });
        assert!(started.elapsed() < Duration::from_secs(1));
        let mut byte = [0];
        assert_eq!(
            peer.read(&mut byte).unwrap(),
            0,
            "request socket was closed"
        );
    }

    #[test]
    fn response_limit_replaces_oversized_payload_with_classified_error() {
        let value = json!({"payload":"x".repeat(1024)});
        let line = response_line(&value, 256).unwrap();
        assert!(line.len() <= 257);
        let value: Value = serde_json::from_slice(&line[..line.len() - 1]).unwrap();
        assert_eq!(value["error"]["code"], "invalid_argument");
    }

    #[test]
    fn connection_budget_is_enforced_and_released_by_guards() {
        let active = Arc::new(AtomicUsize::new(0));
        let first = try_acquire(&active, 2).unwrap();
        let second = try_acquire(&active, 2).unwrap();
        assert!(try_acquire(&active, 2).is_none());
        assert_eq!(active.load(Ordering::SeqCst), 2);
        drop(first);
        let third = try_acquire(&active, 2).unwrap();
        assert!(try_acquire(&active, 2).is_none());
        drop((second, third));
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn long_socket_fallback_distinguishes_isolated_cache_instances() {
        let resolved = |cache: &str| Resolved {
            root: PathBuf::from("/workspace"),
            config_path: None,
            config: crate::config::Config::default(),
            workspace_id: format!("ws_{}", "a".repeat(64)),
            cache: PathBuf::from(format!("/tmp/{}/{cache}", "long-cache-root".repeat(8))),
            index_dir: PathBuf::from("/index"),
            config_dir: PathBuf::from("/config"),
        };
        let first = resolved("first");
        let second = resolved("second");
        assert!(first.cache.join("daemon.sock").as_os_str().len() >= 100);
        let first_endpoint = endpoint(&first);
        let second_endpoint = endpoint(&second);
        assert_ne!(first_endpoint, second_endpoint);
        assert_eq!(first_endpoint, endpoint(&first));
        assert!(first_endpoint.as_os_str().len() < 100);
        assert!(second_endpoint.as_os_str().len() < 100);
    }

    #[cfg(unix)]
    #[test]
    fn healthy_lease_reconnect_calls_do_not_bootstrap_or_lease_again() {
        use std::io::{BufRead, BufReader};

        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("workspace");
        let cache = temporary.path().join("cache");
        let index_dir = temporary.path().join("index");
        let config_dir = temporary.path().join("config");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let resolved = Resolved {
            root,
            config_path: None,
            config: crate::config::Config::default(),
            workspace_id: "lease-reuse-test".into(),
            cache,
            index_dir,
            config_dir,
        };
        let listener = ListenerOptions::new()
            .name(name(&resolved).unwrap())
            .nonblocking(ListenerNonblockingMode::Accept)
            .create_sync()
            .unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let server_accepts = accepts.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let server_stopping = stopping.clone();
        let server = thread::spawn(move || {
            let mut workers = Vec::new();
            while !server_stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok(stream) => {
                        server_accepts.fetch_add(1, Ordering::SeqCst);
                        workers.push(thread::spawn(move || {
                            stream.set_nonblocking(false).unwrap();
                            let mut stream = BufReader::new(stream);
                            let mut request = String::new();
                            if stream.read_line(&mut request).unwrap() == 0 {
                                return;
                            }
                            stream
                                .get_mut()
                                .write_all(b"{\"schema_version\":\"0.1\",\"connected\":true}\n")
                                .unwrap();
                            let mut byte = [0];
                            while matches!(stream.get_mut().read(&mut byte), Ok(1)) {}
                        }));
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("test listener failed: {error}"),
                }
            }
            for worker in workers {
                worker.join().unwrap();
            }
        });
        let mut lease = lease(&resolved).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while accepts.load(Ordering::SeqCst) != 2 {
            assert!(
                Instant::now() < deadline,
                "initial ensure/lease not observed"
            );
            thread::sleep(Duration::from_millis(2));
        }
        for _ in 0..4 {
            lease.reconnect_cancellable(&resolved, None).unwrap();
        }
        thread::sleep(Duration::from_millis(30));
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "healthy reconnect must reuse the original bootstrap and lease"
        );
        drop(lease);
        stopping.store(true, Ordering::SeqCst);
        server.join().unwrap();
    }
}
