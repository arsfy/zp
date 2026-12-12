//! Unified interactive PTY execution pool (`exec_command` and `write_stdin`).
//!
//! Commands run inside a real pseudoterminal (via `alacritty_terminal::tty`) managed by a
//! shared [`PtySessionPool`]. Fast commands complete within `yield_time_ms` and return their
//! output and exit code immediately; interactive or long-running commands remain alive in the
//! pool and return a `session_id` that `write_stdin` can send input to, poll, or terminate.

use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant as StdInstant};

use alacritty_terminal::event::WindowSize;
use alacritty_terminal::tty::{self, ChildEvent, EventedPty as _, EventedReadWrite as _};
use anyhow::{Context as _, anyhow, bail};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::Instant;
use zp_agent::{AgentTool, AgentToolResult, ToolContext};

use crate::output::sanitize;
use crate::path::resolve as resolve_path;
use crate::shell::{Shell, kill_tree};
use crate::truncate::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, Truncated, truncate_head_tail};

/// Default maximum number of live PTY sessions held by a pool.
const DEFAULT_MAX_SESSIONS: usize = 16;
/// Default wait duration for `exec_command` before returning a running session.
const DEFAULT_EXEC_YIELD_MS: u64 = 10_000;
/// Default wait duration for `write_stdin` before returning a running session.
const DEFAULT_WRITE_YIELD_MS: u64 = 5_000;
/// Bounds for `yield_time_ms`.
const MIN_YIELD_MS: u64 = 50;
const MAX_YIELD_MS: u64 = 120_000;
/// Minimum spacing between streaming `ctx.update(...)` calls.
const UPDATE_INTERVAL: Duration = Duration::from_millis(100);
/// How long to keep draining the PTY after the shell exits so buffered output is not lost.
const DRAIN_GRACE: Duration = Duration::from_millis(100);
/// Cap on unread bytes buffered per session so a runaway background process cannot OOM.
const MAX_SESSION_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Maximum time to wait for a killed worker thread to reap its child and exit.
const KILL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

enum SessionCommand {
    Write(Vec<u8>),
    Kill,
}

struct SessionBuffer {
    /// Raw bytes received since the last drain.
    unread: Vec<u8>,
    /// Bytes evicted from the front of `unread` when exceeding `MAX_SESSION_BUFFER_BYTES`.
    dropped_bytes: usize,
    /// `Some(code)` once the process has exited and remaining output has been drained.
    exited: Option<i32>,
    /// Set once a kill has been executed.
    killed: bool,
    /// Set right before the worker thread exits (after dropping `Pty`).
    worker_done: bool,
    /// Last activity timestamp (for LRU eviction when the pool is full).
    last_active: StdInstant,
}

impl SessionBuffer {
    fn new() -> Self {
        Self {
            unread: Vec::new(),
            dropped_bytes: 0,
            exited: None,
            killed: false,
            worker_done: false,
            last_active: StdInstant::now(),
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.unread.extend_from_slice(bytes);
        if self.unread.len() > MAX_SESSION_BUFFER_BYTES {
            let overflow = self.unread.len() - MAX_SESSION_BUFFER_BYTES;
            self.unread.drain(..overflow);
            self.dropped_bytes = self.dropped_bytes.saturating_add(overflow);
        }
        self.last_active = StdInstant::now();
    }

    fn drain_unread(&mut self) -> (Vec<u8>, usize) {
        self.last_active = StdInstant::now();
        let bytes = std::mem::take(&mut self.unread);
        let dropped = std::mem::take(&mut self.dropped_bytes);
        (bytes, dropped)
    }
}

struct PtySession {
    cmd_tx: mpsc::Sender<SessionCommand>,
    state: Arc<Mutex<SessionBuffer>>,
    notify: Arc<Notify>,
}

impl PtySession {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, SessionBuffer> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_exited(&self) -> bool {
        self.lock_state().exited.is_some()
    }

    fn last_active(&self) -> StdInstant {
        self.lock_state().last_active
    }

    fn write(&self, data: Vec<u8>) -> anyhow::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.lock_state().last_active = StdInstant::now();
        self.cmd_tx
            .send(SessionCommand::Write(data))
            .map_err(|_| anyhow!("PTY session is no longer accepting input"))
    }

    fn request_kill(&self) {
        let _ = self.cmd_tx.send(SessionCommand::Kill);
    }

    async fn kill_and_wait(&self) {
        self.request_kill();
        let deadline = Instant::now() + KILL_WAIT_TIMEOUT;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock_state().worker_done {
                break;
            }
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
    }
}

struct PoolInner {
    next_id: AtomicU64,
    sessions: Mutex<HashMap<u64, Arc<PtySession>>>,
    max_sessions: usize,
}

impl Drop for PoolInner {
    fn drop(&mut self) {
        let sessions: Vec<Arc<PtySession>> = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, session)| session)
            .collect();
        for session in sessions {
            session.request_kill();
        }
    }
}

/// Shared pool of live interactive PTY sessions used by [`ExecCommandTool`] and
/// [`WriteStdinTool`].
#[derive(Clone)]
pub struct PtySessionPool {
    inner: Arc<PoolInner>,
}

impl std::fmt::Debug for PtySessionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtySessionPool")
            .field("active_sessions", &self.active_sessions())
            .field("max_sessions", &self.inner.max_sessions)
            .finish()
    }
}

impl Default for PtySessionPool {
    fn default() -> Self {
        Self::new()
    }
}

impl PtySessionPool {
    /// Creates a new pool with the default capacity (16 sessions).
    pub fn new() -> Self {
        Self::with_max_sessions(DEFAULT_MAX_SESSIONS)
    }

    /// Creates a new pool capped at `max_sessions` live sessions (at least 1).
    pub fn with_max_sessions(max_sessions: usize) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                next_id: AtomicU64::new(1),
                sessions: Mutex::new(HashMap::new()),
                max_sessions: max_sessions.max(1),
            }),
        }
    }

    /// Number of sessions currently tracked by the pool.
    pub fn active_sessions(&self) -> usize {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Terminates and removes every live session in the pool.
    pub fn kill_all(&self) {
        let sessions: Vec<Arc<PtySession>> = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .map(|(_, session)| session)
            .collect();
        for session in sessions {
            session.request_kill();
        }
    }

    fn get(&self, id: u64) -> Option<Arc<PtySession>> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    fn remove(&self, id: u64) -> Option<Arc<PtySession>> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id)
    }

    /// Spawns `command` in `workdir` using `shell` inside a new PTY and registers it in the pool.
    fn spawn(
        &self,
        shell: &Shell,
        command: &str,
        workdir: &Path,
    ) -> anyhow::Result<(u64, Arc<PtySession>)> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);

        let mut args = shell.args.clone();
        args.push(command.to_owned());
        let tty_shell = tty::Shell::new(shell.program.to_string_lossy().into_owned(), args);
        let env = HashMap::from([
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("PAGER".to_owned(), "cat".to_owned()),
            ("GIT_PAGER".to_owned(), "cat".to_owned()),
            ("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned()),
        ]);
        let options = tty::Options {
            shell: Some(tty_shell),
            working_directory: Some(workdir.to_path_buf()),
            drain_on_exit: true,
            env,
            #[cfg(target_os = "windows")]
            escape_args: shell.name() != "cmd",
        };
        let window_size = WindowSize {
            num_lines: 24,
            num_cols: 120,
            cell_width: 8,
            cell_height: 16,
        };
        let pty = tty::new(&options, window_size, id)
            .with_context(|| format!("Failed to start PTY for {}", shell.program.display()))?;
        let pid = pty_pid(&pty);

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(SessionBuffer::new()));
        let notify = Arc::new(Notify::new());

        let worker_state = state.clone();
        let worker_notify = notify.clone();
        std::thread::Builder::new()
            .name(format!("zp-pty-{id}"))
            .spawn(move || {
                run_pty_worker(pty, pid, cmd_rx, worker_state, worker_notify);
            })
            .context("Failed to spawn PTY reader thread")?;

        let session = Arc::new(PtySession {
            cmd_tx,
            state,
            notify,
        });

        let evicted = {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Evict exited sessions first.
            sessions.retain(|_, existing| !existing.is_exited());
            let mut evicted = Vec::new();
            while sessions.len() >= self.inner.max_sessions {
                let oldest = sessions
                    .iter()
                    .min_by_key(|(sid, s)| (s.last_active(), **sid))
                    .map(|(sid, _)| *sid);
                let Some(evict_id) = oldest else {
                    break;
                };
                if let Some(old) = sessions.remove(&evict_id) {
                    evicted.push(old);
                }
            }
            sessions.insert(id, session.clone());
            evicted
        };
        for old in evicted {
            old.request_kill();
        }

        Ok((id, session))
    }
}

#[cfg(unix)]
fn pty_pid(pty: &tty::Pty) -> Option<u32> {
    Some(pty.child().id())
}

#[cfg(windows)]
fn pty_pid(pty: &tty::Pty) -> Option<u32> {
    pty.child_watcher().pid().map(std::num::NonZeroU32::get)
}

#[cfg(not(any(unix, windows)))]
fn pty_pid(_pty: &tty::Pty) -> Option<u32> {
    None
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

/// Checks whether the PTY child has exited via `EventedPty::next_child_event` and, on Unix,
/// a fallback non-blocking `waitpid` in case `SIGCHLD` coalesced with another child in the
/// same process.
fn poll_child_exit(pty: &mut tty::Pty, pid: Option<u32>, check_waitpid: bool) -> Option<i32> {
    if let Some(ChildEvent::Exited(status)) = pty.next_child_event() {
        return Some(status.map_or(0, exit_code));
    }

    #[cfg(unix)]
    if check_waitpid && let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
        use nix::unistd::Pid;
        match waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, code)) => return Some(code),
            Ok(WaitStatus::Signaled(_, sig, _)) => return Some(128 + sig as i32),
            Ok(WaitStatus::StillAlive) | Ok(_) => {}
            Err(nix::errno::Errno::ECHILD) => return Some(0),
            Err(_) => {}
        }
    }
    #[cfg(not(unix))]
    let _ = (pid, check_waitpid);

    None
}

/// Result of one non-blocking drain pass on `pty.reader()`.
enum ReadResult {
    /// Bytes were read into `out`.
    Data,
    /// No bytes are currently ready.
    WouldBlock,
    /// End-of-stream (slave closed on Unix).
    Eof,
}

fn drain_pty_read(pty: &mut tty::Pty, out: &mut Vec<u8>) -> ReadResult {
    let mut buf = [0u8; 8192];
    let mut got_any = false;
    loop {
        match pty.reader().read(&mut buf) {
            Ok(0) => {
                // On Windows, `UnblockedReader::read` returns `Ok(0)` when no data is ready.
                // On Unix, `Ok(0)` on the master PTY fd means EOF.
                if got_any {
                    return ReadResult::Data;
                }
                return if cfg!(unix) {
                    ReadResult::Eof
                } else {
                    ReadResult::WouldBlock
                };
            }
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                got_any = true;
                if out.len() >= 64 * 1024 {
                    return ReadResult::Data;
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                return if got_any {
                    ReadResult::Data
                } else {
                    ReadResult::WouldBlock
                };
            }
            Err(_) => {
                // On Linux, reading from a PTY master after the slave closes returns EIO.
                return if got_any {
                    ReadResult::Data
                } else {
                    ReadResult::Eof
                };
            }
        }
    }
}

fn flush_pending_writes(pty: &mut tty::Pty, pending: &mut VecDeque<u8>) -> bool {
    let mut wrote_any = false;
    while !pending.is_empty() {
        let (front, _) = pending.as_slices();
        match pty.writer().write(front) {
            Ok(0) => break,
            Ok(n) => {
                pending.drain(..n);
                wrote_any = true;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(_) => {
                pending.clear();
                break;
            }
        }
    }
    wrote_any
}

fn run_pty_worker(
    mut pty: tty::Pty,
    pid: Option<u32>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    state: Arc<Mutex<SessionBuffer>>,
    notify: Arc<Notify>,
) {
    let mut pending_write: VecDeque<u8> = VecDeque::new();
    let mut read_chunk: Vec<u8> = Vec::new();
    let mut backoff = Duration::from_millis(2);
    let mut last_waitpid = StdInstant::now();
    let mut eof_since: Option<StdInstant> = None;
    let mut killed = false;
    let mut final_exit: Option<i32> = None;

    'main: loop {
        // 1. Drain queued commands.
        loop {
            match cmd_rx.try_recv() {
                Ok(SessionCommand::Write(bytes)) => {
                    pending_write.extend(bytes);
                    backoff = Duration::from_millis(2);
                }
                Ok(SessionCommand::Kill) | Err(mpsc::TryRecvError::Disconnected) => {
                    killed = true;
                    break 'main;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }

        // 2. Write pending stdin bytes to PTY master.
        let wrote = flush_pending_writes(&mut pty, &mut pending_write);

        // 3. Read available output from PTY master.
        read_chunk.clear();
        let read_result = drain_pty_read(&mut pty, &mut read_chunk);
        let read_any = !read_chunk.is_empty();
        if read_any {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.push_bytes(&read_chunk);
            drop(guard);
            notify.notify_waiters();
        }
        if matches!(read_result, ReadResult::Eof) && eof_since.is_none() {
            eof_since = Some(StdInstant::now());
        }

        // 4. Check for child process exit.
        let should_waitpid =
            eof_since.is_some() || last_waitpid.elapsed() >= Duration::from_millis(25);
        if should_waitpid {
            last_waitpid = StdInstant::now();
        }
        if let Some(code) = poll_child_exit(&mut pty, pid, should_waitpid) {
            final_exit = Some(code);
            break 'main;
        }
        if let Some(since) = eof_since
            && since.elapsed() >= Duration::from_millis(500)
        {
            // Master hit EOF and no exit status arrived; treat as exited.
            final_exit = Some(0);
            break 'main;
        }

        // 5. Wait briefly for either a new command or the next poll tick.
        if read_any || wrote {
            backoff = Duration::from_millis(2);
            continue;
        }
        match cmd_rx.recv_timeout(backoff) {
            Ok(SessionCommand::Write(bytes)) => {
                pending_write.extend(bytes);
                backoff = Duration::from_millis(2);
            }
            Ok(SessionCommand::Kill) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                killed = true;
                break 'main;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                backoff = (backoff * 2).min(Duration::from_millis(10));
            }
        }
    }

    if killed {
        if let Some(pid) = pid {
            kill_tree(pid);
        }
        read_chunk.clear();
        let _ = drain_pty_read(&mut pty, &mut read_chunk);
        if !read_chunk.is_empty() {
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.push_bytes(&read_chunk);
        }
        // Drop PTY before signaling `worker_done` so the child is already reaped.
        drop(pty);
        let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.killed = true;
        guard.exited.get_or_insert(137);
        guard.worker_done = true;
        drop(guard);
        notify.notify_waiters();
        return;
    }

    // Child exited normally: drain any remaining buffered output for up to DRAIN_GRACE.
    let grace_deadline = StdInstant::now() + DRAIN_GRACE;
    let mut saw_eof = eof_since.is_some();
    while !saw_eof && StdInstant::now() < grace_deadline {
        read_chunk.clear();
        match drain_pty_read(&mut pty, &mut read_chunk) {
            ReadResult::Data => {
                let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                guard.push_bytes(&read_chunk);
            }
            ReadResult::Eof => {
                if !read_chunk.is_empty() {
                    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.push_bytes(&read_chunk);
                }
                saw_eof = true;
            }
            ReadResult::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    drop(pty);
    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
    guard.exited = Some(final_exit.unwrap_or(0));
    guard.worker_done = true;
    drop(guard);
    notify.notify_waiters();
}

/// Runs shell commands in an interactive PTY backed by a [`PtySessionPool`].
#[derive(Clone, Debug)]
pub struct ExecCommandTool {
    cwd: PathBuf,
    shell: Shell,
    pool: PtySessionPool,
}

impl ExecCommandTool {
    /// Creates an `exec_command` tool for `cwd`, using the detected shell and `pool`.
    pub fn new(cwd: impl Into<PathBuf>, pool: PtySessionPool) -> Self {
        Self::with_shell(cwd, Shell::detect(), pool)
    }

    /// Creates an `exec_command` tool using `shell` and `pool`.
    pub fn with_shell(cwd: impl Into<PathBuf>, shell: Shell, pool: PtySessionPool) -> Self {
        Self {
            cwd: cwd.into(),
            shell,
            pool,
        }
    }

    /// The shared session pool.
    pub fn pool(&self) -> &PtySessionPool {
        &self.pool
    }
}

/// Sends input to, polls output from, or kills a running PTY session in a [`PtySessionPool`].
#[derive(Clone, Debug)]
pub struct WriteStdinTool {
    pool: PtySessionPool,
}

impl WriteStdinTool {
    /// Creates a `write_stdin` tool backed by `pool`.
    pub fn new(pool: PtySessionPool) -> Self {
        Self { pool }
    }

    /// The shared session pool.
    pub fn pool(&self) -> &PtySessionPool {
        &self.pool
    }
}

/// Interactive PTY execution tools (`exec_command` and `write_stdin`) sharing one
/// [`PtySessionPool`].
pub fn pty_tools(cwd: &Path) -> Vec<Arc<dyn AgentTool>> {
    let pool = PtySessionPool::new();
    vec![
        Arc::new(ExecCommandTool::new(cwd, pool.clone())),
        Arc::new(WriteStdinTool::new(pool)),
    ]
}

fn parse_yield_time_ms(args: &Value, default_ms: u64) -> anyhow::Result<Duration> {
    let Some(raw) = args.get("yield_time_ms") else {
        return Ok(Duration::from_millis(default_ms));
    };
    if raw.is_null() {
        return Ok(Duration::from_millis(default_ms));
    }
    let Some(ms) = raw.as_f64() else {
        bail!("Invalid yield_time_ms: must be a number");
    };
    if !ms.is_finite() || ms < 0.0 {
        bail!("Invalid yield_time_ms: must be a non-negative number");
    }
    let clamped = (ms.round() as u64).clamp(MIN_YIELD_MS, MAX_YIELD_MS);
    Ok(Duration::from_millis(clamped))
}

fn parse_positive_usize(args: &Value, key: &str, default: usize) -> anyhow::Result<usize> {
    let Some(raw) = args.get(key) else {
        return Ok(default);
    };
    if raw.is_null() {
        return Ok(default);
    }
    let Some(val) = raw.as_f64() else {
        bail!("Invalid {key}: must be a positive number");
    };
    if !val.is_finite() || val < 1.0 {
        bail!("Invalid {key}: must be a positive number");
    }
    Ok(val.round() as usize)
}

fn append_status(text: &str, status: &str) -> String {
    if text.is_empty() {
        status.to_owned()
    } else {
        format!("{text}\n\n{status}")
    }
}

fn format_output(
    raw: &[u8],
    dropped_bytes: usize,
    max_lines: usize,
    max_bytes: usize,
) -> Truncated {
    let sanitized = sanitize(&String::from_utf8_lossy(raw));
    let mut text = sanitized.trim_end_matches('\n').to_owned();
    if dropped_bytes > 0 {
        let prefix = format!("[dropped {dropped_bytes} earlier bytes due to buffer cap]\n");
        text.insert_str(0, &prefix);
    }
    truncate_head_tail(&text, max_lines, max_bytes)
}

enum WaitOutcome {
    Exited(i32),
    TimedOut,
    Cancelled,
}

async fn wait_for_session(
    session: &PtySession,
    yield_time: Duration,
    max_lines: usize,
    max_bytes: usize,
    ctx: &ToolContext,
) -> WaitOutcome {
    let deadline = Instant::now() + yield_time;
    let mut last_update = Instant::now();
    let mut last_len = 0usize;

    loop {
        let notified = session.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let (exited, current_len) = {
            let guard = session.lock_state();
            (guard.exited, guard.unread.len())
        };
        if let Some(code) = exited {
            return WaitOutcome::Exited(code);
        }

        if current_len != last_len && last_update.elapsed() >= UPDATE_INTERVAL {
            let snapshot = {
                let guard = session.lock_state();
                format_output(&guard.unread, guard.dropped_bytes, max_lines, max_bytes)
            };
            last_len = current_len;
            last_update = Instant::now();
            if !snapshot.content.is_empty() {
                ctx.update(AgentToolResult::text(snapshot.content));
            }
        }

        let now = Instant::now();
        if now >= deadline {
            return WaitOutcome::TimedOut;
        }
        let next_update = if current_len != last_len {
            Some((last_update + UPDATE_INTERVAL).min(deadline))
        } else {
            None
        };

        tokio::select! {
            () = ctx.cancel.cancelled() => return WaitOutcome::Cancelled,
            () = notified => {}
            () = tokio::time::sleep_until(deadline) => return WaitOutcome::TimedOut,
            () = tokio::time::sleep_until(next_update.unwrap_or(deadline)), if next_update.is_some() => {}
        }
    }
}

fn build_exited_result(
    session_id: u64,
    code: i32,
    raw: &[u8],
    dropped_bytes: usize,
    max_lines: usize,
    max_bytes: usize,
) -> AgentToolResult {
    let cut = format_output(raw, dropped_bytes, max_lines, max_bytes);
    let mut details = serde_json::Map::new();
    details.insert("sessionId".into(), json!(session_id));
    details.insert("exited".into(), json!(true));
    details.insert("exitCode".into(), json!(code));
    if cut.info.truncated {
        details.insert("truncation".into(), json!(cut.info));
    }

    let text = if cut.content.is_empty() {
        "(no output)".to_owned()
    } else {
        cut.content
    };
    let result = if code == 0 {
        AgentToolResult::text(text)
    } else {
        AgentToolResult::error(append_status(
            &text,
            &format!("Command exited with code {code}"),
        ))
    };
    result.with_details(Value::Object(details))
}

fn build_running_result(
    session_id: u64,
    raw: &[u8],
    dropped_bytes: usize,
    max_lines: usize,
    max_bytes: usize,
) -> AgentToolResult {
    let cut = format_output(raw, dropped_bytes, max_lines, max_bytes);
    let mut details = serde_json::Map::new();
    details.insert("sessionId".into(), json!(session_id));
    details.insert("running".into(), json!(true));
    if cut.info.truncated {
        details.insert("truncation".into(), json!(cut.info));
    }
    let guidance = format!(
        "Process still running (session_id: {session_id}). Use write_stdin to send input, poll for more output, or kill it."
    );
    let text = append_status(&cut.content, &guidance);
    AgentToolResult::text(text).with_details(Value::Object(details))
}

impl AgentTool for ExecCommandTool {
    fn name(&self) -> &str {
        "exec_command"
    }

    fn description(&self) -> &str {
        "Execute a shell command in an interactive PTY. Waits up to yield_time_ms (default 10000ms) \
         for output or exit. If the command finishes in time, returns its exit code and output \
         (head+tail truncated). If still running, keeps the PTY alive and returns a session_id for \
         follow-up calls with write_stdin."
    }

    fn prompt_snippet(&self) -> Option<&str> {
        Some("Execute shell commands in an interactive PTY (returns session_id if still running)")
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute in a PTY"
                },
                "workdir": {
                    "type": "string",
                    "description": "Working directory (relative to cwd or absolute)"
                },
                "yield_time_ms": {
                    "type": "number",
                    "description": "Milliseconds to wait for output/exit before returning a session_id (default 10000, clamped 50..=120000)"
                },
                "max_output_bytes": {
                    "type": "number",
                    "description": "Maximum output bytes before head+tail truncation (default 51200)"
                },
                "max_output_lines": {
                    "type": "number",
                    "description": "Maximum output lines before head+tail truncation (default 2000)"
                }
            },
            "required": ["command"]
        })
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let command = args["command"].as_str().unwrap_or_default();
            let yield_time = parse_yield_time_ms(&args, DEFAULT_EXEC_YIELD_MS)?;
            let max_bytes = parse_positive_usize(&args, "max_output_bytes", DEFAULT_MAX_BYTES)?;
            let max_lines = parse_positive_usize(&args, "max_output_lines", DEFAULT_MAX_LINES)?;

            let workdir = match args.get("workdir").and_then(Value::as_str) {
                Some(dir) if !dir.trim().is_empty() => resolve_path(&self.cwd, dir),
                _ => self.cwd.clone(),
            };
            if !workdir.is_dir() {
                bail!(
                    "Working directory does not exist: {}\nCannot execute commands.",
                    workdir.display()
                );
            }

            let (session_id, session) = self.pool.spawn(&self.shell, command, &workdir)?;
            match wait_for_session(&session, yield_time, max_lines, max_bytes, &ctx).await {
                WaitOutcome::Cancelled => {
                    self.pool.remove(session_id);
                    session.kill_and_wait().await;
                    let (raw, dropped) = session.lock_state().drain_unread();
                    let cut = format_output(&raw, dropped, max_lines, max_bytes);
                    Err(anyhow!(append_status(&cut.content, "Command aborted")))
                }
                WaitOutcome::Exited(code) => {
                    self.pool.remove(session_id);
                    let (raw, dropped) = session.lock_state().drain_unread();
                    Ok(build_exited_result(
                        session_id, code, &raw, dropped, max_lines, max_bytes,
                    ))
                }
                WaitOutcome::TimedOut => {
                    let (raw, dropped, exited) = {
                        let mut guard = session.lock_state();
                        let (raw, dropped) = guard.drain_unread();
                        (raw, dropped, guard.exited)
                    };
                    if let Some(code) = exited {
                        self.pool.remove(session_id);
                        Ok(build_exited_result(
                            session_id, code, &raw, dropped, max_lines, max_bytes,
                        ))
                    } else {
                        Ok(build_running_result(
                            session_id, &raw, dropped, max_lines, max_bytes,
                        ))
                    }
                }
            }
        })
    }
}

impl AgentTool for WriteStdinTool {
    fn name(&self) -> &str {
        "write_stdin"
    }

    fn description(&self) -> &str {
        "Send input to, poll output from, or terminate a running PTY session started by \
         exec_command. Pass chars to write to stdin (e.g. \"yes\\n\" or \"\\u0003\" for Ctrl-C), \
         omit chars to poll for new output, or set kill=true to terminate the process."
    }

    fn prompt_snippet(&self) -> Option<&str> {
        Some("Send input to, poll output from, or kill a running PTY session")
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "session_id": {
                    "type": "integer",
                    "description": "Session ID returned by exec_command"
                },
                "chars": {
                    "type": "string",
                    "description": "Characters to write to the PTY stdin (e.g. \"hello\\n\", \"\\u0003\" for Ctrl-C)"
                },
                "yield_time_ms": {
                    "type": "number",
                    "description": "Milliseconds to wait for new output or process exit (default 5000, clamped 50..=120000)"
                },
                "kill": {
                    "type": "boolean",
                    "description": "Terminate the PTY session (default false)"
                },
                "max_output_bytes": {
                    "type": "number",
                    "description": "Maximum output bytes before head+tail truncation (default 51200)"
                },
                "max_output_lines": {
                    "type": "number",
                    "description": "Maximum output lines before head+tail truncation (default 2000)"
                }
            },
            "required": ["session_id"]
        })
    }

    fn execute<'a>(
        &'a self,
        args: Value,
        ctx: ToolContext,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let session_id = args
                .get("session_id")
                .and_then(Value::as_u64)
                .filter(|id| *id > 0)
                .ok_or_else(|| anyhow!("Invalid session_id: must be a positive integer"))?;
            let chars = args
                .get("chars")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let kill = args.get("kill").and_then(Value::as_bool).unwrap_or(false);
            let yield_time = parse_yield_time_ms(&args, DEFAULT_WRITE_YIELD_MS)?;
            let max_bytes = parse_positive_usize(&args, "max_output_bytes", DEFAULT_MAX_BYTES)?;
            let max_lines = parse_positive_usize(&args, "max_output_lines", DEFAULT_MAX_LINES)?;

            let session = self
                .pool
                .get(session_id)
                .ok_or_else(|| anyhow!("Unknown or already closed PTY session: {session_id}"))?;

            if kill {
                self.pool.remove(session_id);
                session.kill_and_wait().await;
                let (raw, dropped) = session.lock_state().drain_unread();
                let cut = format_output(&raw, dropped, max_lines, max_bytes);
                let mut details = serde_json::Map::new();
                details.insert("sessionId".into(), json!(session_id));
                details.insert("killed".into(), json!(true));
                details.insert("exited".into(), json!(true));
                if cut.info.truncated {
                    details.insert("truncation".into(), json!(cut.info));
                }
                let text = append_status(
                    &cut.content,
                    &format!("Process terminated (session_id: {session_id})."),
                );
                return Ok(AgentToolResult::text(text).with_details(Value::Object(details)));
            }

            if let Some(code) = session.lock_state().exited {
                self.pool.remove(session_id);
                let (raw, dropped) = session.lock_state().drain_unread();
                return Ok(build_exited_result(
                    session_id, code, &raw, dropped, max_lines, max_bytes,
                ));
            }

            if !chars.is_empty() {
                session.write(chars.as_bytes().to_vec())?;
            }

            match wait_for_session(&session, yield_time, max_lines, max_bytes, &ctx).await {
                WaitOutcome::Cancelled => Err(anyhow!("Operation aborted")),
                WaitOutcome::Exited(code) => {
                    self.pool.remove(session_id);
                    let (raw, dropped) = session.lock_state().drain_unread();
                    Ok(build_exited_result(
                        session_id, code, &raw, dropped, max_lines, max_bytes,
                    ))
                }
                WaitOutcome::TimedOut => {
                    let (raw, dropped, exited) = {
                        let mut guard = session.lock_state();
                        let (raw, dropped) = guard.drain_unread();
                        (raw, dropped, guard.exited)
                    };
                    if let Some(code) = exited {
                        self.pool.remove(session_id);
                        Ok(build_exited_result(
                            session_id, code, &raw, dropped, max_lines, max_bytes,
                        ))
                    } else {
                        Ok(build_running_result(
                            session_id, &raw, dropped, max_lines, max_bytes,
                        ))
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;
    use zp_agent::validate_arguments;
    use zp_ai::UserContent;

    fn result_text(result: &AgentToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(UserContent::as_text)
            .collect()
    }

    async fn run_tool(tool: &dyn AgentTool, args: Value) -> anyhow::Result<AgentToolResult> {
        run_tool_with(
            tool,
            args,
            ToolContext::detached("call", CancellationToken::new()),
        )
        .await
    }

    async fn run_tool_with(
        tool: &dyn AgentTool,
        args: Value,
        ctx: ToolContext,
    ) -> anyhow::Result<AgentToolResult> {
        let args = validate_arguments(&tool.parameters(), tool.prepare_arguments(args))
            .map_err(|e| anyhow!(e))?;
        tool.execute(args, ctx).await
    }

    #[tokio::test]
    async fn short_command_exits_within_yield_time() {
        let dir = tempfile::tempdir().unwrap();
        let pool = PtySessionPool::new();
        let exec = ExecCommandTool::new(dir.path(), pool.clone());

        let result = run_tool(&exec, json!({"command": "echo hello-pty"}))
            .await
            .unwrap();
        assert!(!result.is_error);
        assert!(result_text(&result).contains("hello-pty"));
        let details = result.details.unwrap();
        assert_eq!(details["exited"], true);
        assert_eq!(details["exitCode"], 0);
        assert_eq!(pool.active_sessions(), 0);

        let fail = run_tool(&exec, json!({"command": "echo oops; exit 5"}))
            .await
            .unwrap();
        assert!(fail.is_error);
        let text = result_text(&fail);
        assert!(text.contains("oops"), "{text}");
        assert!(text.contains("Command exited with code 5"), "{text}");
        assert_eq!(fail.details.unwrap()["exitCode"], 5);
        assert_eq!(pool.active_sessions(), 0);
    }

    #[tokio::test]
    async fn interactive_session_reads_stdin_and_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pool = PtySessionPool::new();
        let exec = ExecCommandTool::new(dir.path(), pool.clone());
        let write_stdin = WriteStdinTool::new(pool.clone());

        let started = run_tool(
            &exec,
            json!({
                "command": "sh -c 'read line; echo \"got:$line\"'",
                "yield_time_ms": 200
            }),
        )
        .await
        .unwrap();
        assert!(!started.is_error);
        let details = started.details.as_ref().unwrap();
        assert_eq!(details["running"], true);
        let session_id = details["sessionId"].as_u64().unwrap();
        assert!(result_text(&started).contains(&format!("session_id: {session_id}")));
        assert_eq!(pool.active_sessions(), 1);

        let reply = run_tool(
            &write_stdin,
            json!({
                "session_id": session_id,
                "chars": "hello\n",
                "yield_time_ms": 5000
            }),
        )
        .await
        .unwrap();
        assert!(!reply.is_error);
        let text = result_text(&reply);
        assert!(text.contains("got:hello"), "{text}");
        let reply_details = reply.details.unwrap();
        assert_eq!(reply_details["exited"], true);
        assert_eq!(reply_details["exitCode"], 0);
        assert_eq!(pool.active_sessions(), 0);
    }

    #[tokio::test]
    async fn long_running_command_can_be_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pool = PtySessionPool::new();
        let exec = ExecCommandTool::new(dir.path(), pool.clone());
        let write_stdin = WriteStdinTool::new(pool.clone());

        let started = run_tool(
            &exec,
            json!({
                "command": "echo alive; sleep 30",
                "yield_time_ms": 250
            }),
        )
        .await
        .unwrap();
        let session_id = started.details.as_ref().unwrap()["sessionId"]
            .as_u64()
            .unwrap();
        assert!(result_text(&started).contains("alive"));
        assert_eq!(pool.active_sessions(), 1);

        let killed = run_tool(
            &write_stdin,
            json!({
                "session_id": session_id,
                "kill": true
            }),
        )
        .await
        .unwrap();
        assert!(!killed.is_error);
        assert!(result_text(&killed).contains("Process terminated"));
        assert_eq!(killed.details.unwrap()["killed"], true);
        assert_eq!(pool.active_sessions(), 0);

        let err = run_tool(&write_stdin, json!({"session_id": session_id}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Unknown or already closed"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ctrl_c_interrupts_running_command() {
        let dir = tempfile::tempdir().unwrap();
        let pool = PtySessionPool::new();
        let exec = ExecCommandTool::new(dir.path(), pool.clone());
        let write_stdin = WriteStdinTool::new(pool.clone());

        let started = run_tool(
            &exec,
            json!({
                "command": "sleep 30",
                "yield_time_ms": 200
            }),
        )
        .await
        .unwrap();
        let session_id = started.details.as_ref().unwrap()["sessionId"]
            .as_u64()
            .unwrap();

        let interrupted = run_tool(
            &write_stdin,
            json!({
                "session_id": session_id,
                "chars": "\u{0003}",
                "yield_time_ms": 5000
            }),
        )
        .await
        .unwrap();
        let details = interrupted.details.unwrap();
        assert_eq!(details["exited"], true);
        assert_ne!(details["exitCode"], 0);
        assert_eq!(pool.active_sessions(), 0);
    }

    #[tokio::test]
    async fn exec_command_respects_workdir_and_head_tail_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("nested");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("marker.txt"), "inside-nested").unwrap();

        let pool = PtySessionPool::new();
        let exec = ExecCommandTool::new(dir.path(), pool.clone());

        let res = run_tool(
            &exec,
            json!({
                "command": "cat marker.txt",
                "workdir": "nested"
            }),
        )
        .await
        .unwrap();
        assert!(result_text(&res).contains("inside-nested"));

        let big = run_tool(
            &exec,
            json!({
                "command": "for i in $(seq 1 200); do echo line-$i; done",
                "max_output_lines": 20
            }),
        )
        .await
        .unwrap();
        assert!(!big.is_error);
        let text = result_text(&big);
        assert!(text.contains("line-1\n"), "{text}");
        assert!(text.contains("omitted "), "{text}");
        assert!(text.contains("line-200"), "{text}");
        assert!(!text.contains("line-100\n"), "{text}");
        assert_eq!(big.details.unwrap()["truncation"]["truncated"], true);
    }

    #[tokio::test]
    async fn cancel_kills_running_exec_command() {
        let dir = tempfile::tempdir().unwrap();
        let pool = PtySessionPool::new();
        let exec = ExecCommandTool::new(dir.path(), pool.clone());
        let cancel = CancellationToken::new();
        let ctx = ToolContext::detached("call", cancel.clone());

        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            canceller.cancel();
        });

        let err = run_tool_with(
            &exec,
            json!({"command": "echo before-cancel; sleep 30", "yield_time_ms": 10000}),
            ctx,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Command aborted"), "{err:#}");
        assert_eq!(pool.active_sessions(), 0);
    }

    #[tokio::test]
    async fn pool_enforces_max_sessions_cap() {
        let dir = tempfile::tempdir().unwrap();
        let pool = PtySessionPool::with_max_sessions(2);
        let exec = ExecCommandTool::new(dir.path(), pool.clone());
        let write_stdin = WriteStdinTool::new(pool.clone());

        let s1 = run_tool(&exec, json!({"command": "sleep 30", "yield_time_ms": 100}))
            .await
            .unwrap()
            .details
            .unwrap()["sessionId"]
            .as_u64()
            .unwrap();
        let s2 = run_tool(&exec, json!({"command": "sleep 30", "yield_time_ms": 100}))
            .await
            .unwrap()
            .details
            .unwrap()["sessionId"]
            .as_u64()
            .unwrap();
        assert_eq!(pool.active_sessions(), 2);

        // Spawning a third session evicts the oldest session (s1).
        let s3 = run_tool(&exec, json!({"command": "sleep 30", "yield_time_ms": 100}))
            .await
            .unwrap()
            .details
            .unwrap()["sessionId"]
            .as_u64()
            .unwrap();
        assert_eq!(pool.active_sessions(), 2);

        let err = run_tool(&write_stdin, json!({"session_id": s1}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Unknown or already closed"));

        // Clean up remaining live sessions.
        for sid in [s2, s3] {
            let res = run_tool(&write_stdin, json!({"session_id": sid, "kill": true}))
                .await
                .unwrap();
            assert_eq!(res.details.unwrap()["killed"], true);
        }
        assert_eq!(pool.active_sessions(), 0);
    }
}
