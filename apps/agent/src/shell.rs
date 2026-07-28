use anyhow::{Context, Result, anyhow, bail};
use dashmap::DashMap;
use portable_pty::{ChildKiller, CommandBuilder, PtySize, native_pty_system};
use rand::Rng;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio::time::{Duration, sleep};

const MIN_YIELD_TIME_MS: u64 = 250;
const MIN_EMPTY_YIELD_TIME_MS: u64 = 5_000;
const MAX_YIELD_TIME_MS: u64 = 30_000;
const MAX_EMPTY_YIELD_TIME_MS: u64 = 300_000;
const DEFAULT_MAX_OUTPUT_TOKENS: usize = 10_000;
const OUTPUT_CAP_BYTES: usize = 1024 * 1024;
const POST_EXIT_CLOSE_WAIT: Duration = Duration::from_millis(50);
const MAX_SESSIONS: usize = 64;

const CODEX_EXEC_ENV: [(&str, &str); 10] = [
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("LANG", "C.UTF-8"),
    ("LC_CTYPE", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
    ("COLORTERM", ""),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("CODEX_CI", "1"),
];

pub(crate) struct ShellRuntime {
    default_workdir: PathBuf,
    shell: String,
    sessions: DashMap<u64, Arc<CommandSession>>,
    next_session: AtomicU64,
}

struct CommandSession {
    tty: bool,
    input: SessionInput,
    output: Arc<OutputState>,
    exit: watch::Receiver<Option<i32>>,
    started: Instant,
    terminator: Terminator,
}

enum SessionInput {
    Pipe(Mutex<Option<ChildStdin>>),
    Pty(StdMutex<Box<dyn Write + Send>>),
}

enum Terminator {
    Pipe {
        control: mpsc::UnboundedSender<Control>,
        process_group_id: Option<u32>,
    },
    Pty {
        killer: StdMutex<Box<dyn ChildKiller + Send + Sync>>,
        process_group_id: Option<u32>,
    },
}

#[derive(Clone, Copy)]
enum Control {
    Interrupt,
    Kill,
}

struct OutputState {
    buffer: Mutex<HeadTailBuffer>,
    output_notify: Notify,
    output_closed: AtomicBool,
    output_closed_notify: Notify,
}

#[derive(Default)]
struct HeadTailBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: usize,
}

struct OutputSnapshot {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
}

impl ShellRuntime {
    pub(crate) fn new(default_workdir: PathBuf, shell: String) -> Self {
        Self {
            default_workdir,
            shell,
            sessions: DashMap::new(),
            next_session: AtomicU64::new(1),
        }
    }

    pub(crate) async fn execute(&self, tool: &str, args: &Map<String, Value>) -> Result<Value> {
        match tool {
            "concur_exec_command" => self.exec_command(args).await,
            "concur_write_stdin" => self.write_stdin(args).await,
            "concur_apply_patch" => self.apply_patch(args),
            _ => bail!("unsupported tool {tool}"),
        }
    }

    pub(crate) async fn exec_command(&self, args: &Map<String, Value>) -> Result<Value> {
        self.reap_stale();
        let active_sessions = self
            .sessions
            .iter()
            .filter(|entry| entry.exit.borrow().is_none())
            .count();
        if active_sessions >= MAX_SESSIONS {
            bail!("too many active command sessions (maximum {MAX_SESSIONS})");
        }
        let command = string_arg(args, "cmd")?;
        let workdir = workdir_arg(args, &self.default_workdir)?;
        let shell = args
            .get("shell")
            .and_then(Value::as_str)
            .unwrap_or(&self.shell);
        let login = args.get("login").and_then(Value::as_bool).unwrap_or(true);
        let tty = args.get("tty").and_then(Value::as_bool).unwrap_or(false);
        let session_id = self.next_session.fetch_add(1, Ordering::Relaxed);
        let session = if tty {
            spawn_pty(shell, command, login, &workdir)?
        } else {
            spawn_pipe(shell, command, login, &workdir).await?
        };
        self.sessions.insert(session_id, Arc::clone(&session));
        let minimum_yield = if cfg!(windows) {
            10_000
        } else {
            MIN_YIELD_TIME_MS
        };
        let result = collect_result(
            &session,
            duration_arg(
                args,
                "yield_time_ms",
                10_000,
                minimum_yield,
                MAX_YIELD_TIME_MS,
            ),
            max_tokens(args),
        )
        .await;
        if result.get("exit_code").is_some() {
            self.sessions.remove(&session_id);
        }
        Ok(add_session_id(result, session_id))
    }

    pub(crate) async fn write_stdin(&self, args: &Map<String, Value>) -> Result<Value> {
        let id = args
            .get("session_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("session_id is required"))?;
        let session = self
            .sessions
            .get(&id)
            .map(|entry| Arc::clone(entry.value()))
            .ok_or_else(|| anyhow!("unknown or completed session {id}"))?;
        let chars = args.get("chars").and_then(Value::as_str).unwrap_or("");
        if !chars.is_empty() {
            if session.tty {
                session.write(chars.as_bytes()).await?;
                sleep(Duration::from_millis(100)).await;
            } else if chars == "\u{3}" {
                session.interrupt()?;
            } else {
                bail!("stdin is closed for non-TTY session {id}; only Ctrl-C is supported");
            }
        }
        let (default_wait, minimum, maximum) = if chars.is_empty() {
            (5_000, MIN_EMPTY_YIELD_TIME_MS, MAX_EMPTY_YIELD_TIME_MS)
        } else {
            (250, MIN_YIELD_TIME_MS, MAX_YIELD_TIME_MS)
        };
        let result = collect_result(
            &session,
            duration_arg(args, "yield_time_ms", default_wait, minimum, maximum),
            max_tokens(args),
        )
        .await;
        if result.get("exit_code").is_some() {
            self.sessions.remove(&id);
        }
        Ok(add_session_id(result, id))
    }

    fn apply_patch(&self, args: &Map<String, Value>) -> Result<Value> {
        let patch = string_arg(args, "patch")?;
        let workdir = workdir_arg(args, &self.default_workdir)?;
        let started = Instant::now();
        let output = concur_apply_patch::apply_patch(patch, &workdir)?;
        Ok(json!({
            "wall_time_seconds": started.elapsed().as_secs_f64(),
            "exit_code": 0,
            "output": output,
        }))
    }

    fn reap_stale(&self) {
        let stale: Vec<u64> = self
            .sessions
            .iter()
            .filter(|entry| {
                entry.exit.borrow().is_some() && entry.started.elapsed() >= Duration::from_secs(300)
            })
            .map(|entry| *entry.key())
            .collect();
        for id in stale {
            self.sessions.remove(&id);
        }
    }
}

impl CommandSession {
    async fn write(&self, bytes: &[u8]) -> Result<()> {
        match &self.input {
            SessionInput::Pipe(stdin) => {
                let mut guard = stdin.lock().await;
                let writer = guard.as_mut().ok_or_else(|| anyhow!("stdin is closed"))?;
                writer.write_all(bytes).await?;
                writer.flush().await?;
            }
            SessionInput::Pty(writer) => {
                let mut writer = writer
                    .lock()
                    .map_err(|_| anyhow!("PTY writer lock is poisoned"))?;
                writer.write_all(bytes)?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    fn interrupt(&self) -> Result<()> {
        match &self.terminator {
            Terminator::Pipe {
                control,
                process_group_id,
            } => {
                #[cfg(unix)]
                if let Some(process_group_id) = process_group_id {
                    return signal_process_group(*process_group_id, libc::SIGINT);
                }
                control
                    .send(Control::Interrupt)
                    .map_err(|_| anyhow!("process already exited"))
            }
            Terminator::Pty {
                killer,
                process_group_id,
            } => {
                #[cfg(unix)]
                if let Some(process_group_id) = process_group_id {
                    return signal_process_group(*process_group_id, libc::SIGINT);
                }
                killer
                    .lock()
                    .map_err(|_| anyhow!("PTY killer lock is poisoned"))?
                    .kill()
                    .context("interrupt PTY process")
            }
        }
    }
}

impl Drop for CommandSession {
    fn drop(&mut self) {
        match &self.terminator {
            Terminator::Pipe {
                control,
                process_group_id,
            } => {
                #[cfg(unix)]
                if let Some(process_group_id) = process_group_id {
                    let _ = signal_process_group(*process_group_id, libc::SIGKILL);
                }
                let _ = control.send(Control::Kill);
            }
            Terminator::Pty {
                killer,
                process_group_id,
            } => {
                #[cfg(unix)]
                if let Some(process_group_id) = process_group_id {
                    let _ = signal_process_group(*process_group_id, libc::SIGKILL);
                }
                if let Ok(mut killer) = killer.lock() {
                    let _ = killer.kill();
                }
            }
        }
    }
}

impl HeadTailBuffer {
    fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len());
        let half = OUTPUT_CAP_BYTES / 2;
        let head_space = half.saturating_sub(self.head.len());
        let head_count = head_space.min(bytes.len());
        self.head.extend_from_slice(&bytes[..head_count]);
        for byte in &bytes[head_count..] {
            if self.tail.len() == half {
                self.tail.pop_front();
            }
            self.tail.push_back(*byte);
        }
    }

    fn drain(&mut self) -> OutputSnapshot {
        OutputSnapshot {
            head: std::mem::take(&mut self.head),
            tail: self.tail.drain(..).collect(),
            total: std::mem::take(&mut self.total),
        }
    }

    fn push_snapshot(&mut self, snapshot: OutputSnapshot) {
        let retained = snapshot.head.len() + snapshot.tail.len();
        self.push(&snapshot.head);
        self.total = self
            .total
            .saturating_add(snapshot.total.saturating_sub(retained));
        self.push(&snapshot.tail);
    }
}

impl OutputSnapshot {
    fn total_bytes(&self) -> usize {
        self.total
    }

    fn into_bytes(self) -> Vec<u8> {
        let omitted = self.total.saturating_sub(self.head.len() + self.tail.len());
        if omitted == 0 {
            let mut bytes = self.head;
            bytes.extend(self.tail);
            return bytes;
        }
        let marker = format!("\n... {omitted} bytes omitted ...\n");
        let mut bytes = self.head;
        bytes.extend_from_slice(marker.as_bytes());
        bytes.extend(self.tail);
        bytes
    }
}

fn spawn_output_aggregator(mut receiver: mpsc::Receiver<Vec<u8>>) -> Arc<OutputState> {
    let state = Arc::new(OutputState {
        buffer: Mutex::new(HeadTailBuffer::default()),
        output_notify: Notify::new(),
        output_closed: AtomicBool::new(false),
        output_closed_notify: Notify::new(),
    });
    let output = Arc::clone(&state);
    tokio::spawn(async move {
        while let Some(bytes) = receiver.recv().await {
            output.buffer.lock().await.push(&bytes);
            output.output_notify.notify_waiters();
        }
        output.output_closed.store(true, Ordering::Release);
        output.output_closed_notify.notify_waiters();
    });
    state
}

async fn spawn_pipe(
    shell: &str,
    command: &str,
    login: bool,
    workdir: &Path,
) -> Result<Arc<CommandSession>> {
    let mut child_command = Command::new(shell);
    child_command
        .args(shell_args(shell, command, login))
        .current_dir(workdir)
        .kill_on_drop(false)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    apply_codex_env_tokio(&mut child_command);
    #[cfg(unix)]
    unsafe {
        child_command.pre_exec(detach_process_group);
    }
    let mut child = child_command
        .spawn()
        .with_context(|| format!("start shell {shell}"))?;
    let process_id = child
        .id()
        .ok_or_else(|| anyhow!("child has no process ID"))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (output_tx, output_rx) = mpsc::channel(256);
    if let Some(stdout) = stdout {
        tokio::spawn(read_stream(stdout, output_tx.clone()));
    }
    if let Some(stderr) = stderr {
        tokio::spawn(read_stream(stderr, output_tx.clone()));
    }
    drop(output_tx);
    let output = spawn_output_aggregator(output_rx);
    let (exit_tx, exit_rx) = watch::channel(None);
    let (control_tx, mut control_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let code = loop {
            tokio::select! {
                status = child.wait() => break status.map(exit_code).unwrap_or(-1),
                control = control_rx.recv() => match control {
                    Some(Control::Interrupt) => {
                        #[cfg(unix)]
                        let _ = signal_process_group(process_id, libc::SIGINT);
                        #[cfg(not(unix))]
                        let _ = child.start_kill();
                    }
                    Some(Control::Kill) | None => {
                        #[cfg(unix)]
                        let _ = signal_process_group(process_id, libc::SIGKILL);
                        #[cfg(not(unix))]
                        let _ = child.start_kill();
                    }
                }
            }
        };
        exit_tx.send_replace(Some(code));
    });
    Ok(Arc::new(CommandSession {
        tty: false,
        input: SessionInput::Pipe(Mutex::new(stdin)),
        output,
        exit: exit_rx,
        started: Instant::now(),
        terminator: Terminator::Pipe {
            control: control_tx,
            process_group_id: Some(process_id),
        },
    }))
}

fn spawn_pty(
    shell: &str,
    command: &str,
    login: bool,
    workdir: &Path,
) -> Result<Arc<CommandSession>> {
    let pair = native_pty_system().openpty(PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    })?;
    let mut builder = CommandBuilder::new(shell);
    for arg in shell_args(shell, command, login) {
        builder.arg(arg);
    }
    builder.cwd(workdir);
    apply_codex_env_pty(&mut builder);
    let mut child = pair.slave.spawn_command(builder)?;
    let process_group_id = child.process_id();
    let killer = child.clone_killer();
    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;
    let (output_tx, output_rx) = mpsc::channel(256);
    tokio::task::spawn_blocking(move || {
        let mut buffer = [0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    if output_tx.blocking_send(buffer[..count].to_vec()).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let output = spawn_output_aggregator(output_rx);
    let (exit_tx, exit_rx) = watch::channel(None);
    tokio::task::spawn_blocking(move || {
        let code = child
            .wait()
            .map(|status| status.exit_code() as i32)
            .unwrap_or(-1);
        exit_tx.send_replace(Some(code));
    });
    drop(pair.slave);
    Ok(Arc::new(CommandSession {
        tty: true,
        input: SessionInput::Pty(StdMutex::new(writer)),
        output,
        exit: exit_rx,
        started: Instant::now(),
        terminator: Terminator::Pty {
            killer: StdMutex::new(killer),
            process_group_id,
        },
    }))
}

async fn read_stream(mut stream: impl AsyncRead + Unpin, sender: mpsc::Sender<Vec<u8>>) {
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => break,
            Ok(count) => {
                if sender.send(buffer[..count].to_vec()).await.is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

async fn collect_result(session: &CommandSession, wait_ms: u64, max_tokens: usize) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    let mut exit = session.exit.clone();
    let mut collected = HeadTailBuffer::default();
    let mut post_exit_deadline = None;
    loop {
        let (snapshot, output_notified) = {
            let mut buffer = session.output.buffer.lock().await;
            let snapshot = buffer.drain();
            let notified = session.output.output_notify.notified();
            (snapshot, notified)
        };
        let has_output = snapshot.total_bytes() > 0;
        collected.push_snapshot(snapshot);
        let exit_code = *exit.borrow();
        let output_closed_notified = session.output.output_closed_notify.notified();
        if exit_code.is_some() && session.output.output_closed.load(Ordering::Acquire) {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if has_output {
            continue;
        }
        if exit_code.is_some() {
            let close_deadline = post_exit_deadline.get_or_insert_with(|| {
                tokio::time::Instant::now() + remaining.min(POST_EXIT_CLOSE_WAIT)
            });
            let close_remaining =
                close_deadline.saturating_duration_since(tokio::time::Instant::now());
            if close_remaining.is_zero() {
                break;
            }
            tokio::select! {
                _ = output_notified => {},
                _ = output_closed_notified => {},
                _ = sleep(close_remaining) => break,
            }
        } else {
            tokio::select! {
                _ = output_notified => {},
                _ = exit.changed() => {},
                _ = sleep(remaining) => break,
            }
        }
    }
    let final_snapshot = session.output.buffer.lock().await.drain();
    collected.push_snapshot(final_snapshot);
    let snapshot = collected.drain();
    let original_token_count = approximate_tokens(snapshot.total_bytes());
    let output = format_output(snapshot, max_tokens, original_token_count);
    let wall_time_seconds = session.started.elapsed().as_secs_f64();
    match *exit.borrow() {
        Some(exit_code) => json!({
            "chunk_id": chunk_id(),
            "wall_time_seconds": wall_time_seconds,
            "exit_code": exit_code,
            "original_token_count": original_token_count,
            "output": output,
        }),
        None => json!({
            "chunk_id": chunk_id(),
            "wall_time_seconds": wall_time_seconds,
            "original_token_count": original_token_count,
            "output": output,
        }),
    }
}

fn add_session_id(mut result: Value, id: u64) -> Value {
    if result.get("exit_code").is_none() {
        result
            .as_object_mut()
            .expect("shell result is an object")
            .insert("session_id".into(), id.into());
    }
    result
}

fn format_output(snapshot: OutputSnapshot, max_tokens: usize, original_tokens: usize) -> String {
    let retained = snapshot.head.len() + snapshot.tail.len();
    let buffer_omitted = snapshot.total.saturating_sub(retained);
    let bytes = snapshot.into_bytes();
    let max_bytes = max_tokens.saturating_mul(4);
    if bytes.len() <= max_bytes {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    let text = String::from_utf8_lossy(&bytes);
    let truncated = truncate_middle_tokens(&text, max_tokens);
    if buffer_omitted == 0 {
        return format!(
            "Warning: truncated output (original token count: {original_tokens})\nTotal output lines: {}\n\n{truncated}",
            text.lines().count()
        );
    }
    let omission_marker = format!("... {buffer_omitted} bytes omitted ...");
    let omission_notice = if truncated.contains(&omission_marker) {
        String::new()
    } else {
        format!("{omission_marker}\n")
    };
    format!(
        "Warning: truncated output (original token count: {original_tokens})\n{omission_notice}\n{truncated}"
    )
}

fn truncate_middle_tokens(text: &str, max_tokens: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let max_bytes = max_tokens.saturating_mul(4);
    if max_tokens > 0 && text.len() <= max_bytes {
        return text.to_owned();
    }
    if max_bytes == 0 {
        return format!("…{} tokens truncated…", approximate_tokens(text.len()));
    }
    let left_budget = max_bytes / 2;
    let right_budget = max_bytes.saturating_sub(left_budget);
    let tail_target = text.len().saturating_sub(right_budget);
    let mut prefix_end = 0;
    let mut suffix_start = text.len();
    let mut suffix_started = false;
    for (index, character) in text.char_indices() {
        let character_end = index + character.len_utf8();
        if character_end <= left_budget {
            prefix_end = character_end;
        } else if index >= tail_target && !suffix_started {
            suffix_start = index;
            suffix_started = true;
        }
    }
    if suffix_start < prefix_end {
        suffix_start = prefix_end;
    }
    let removed_bytes = text.len().saturating_sub(max_bytes);
    format!(
        "{}…{} tokens truncated…{}",
        &text[..prefix_end],
        approximate_tokens(removed_bytes),
        &text[suffix_start..]
    )
}

fn approximate_tokens(bytes: usize) -> usize {
    bytes.saturating_add(3) / 4
}

fn chunk_id() -> String {
    let mut rng = rand::rng();
    (0..6)
        .map(|_| format!("{:x}", rng.random_range(0..16)))
        .collect()
}

fn apply_codex_env_tokio(command: &mut Command) {
    for (key, value) in CODEX_EXEC_ENV {
        command.env(key, value);
    }
}

fn apply_codex_env_pty(command: &mut CommandBuilder) {
    for (key, value) in CODEX_EXEC_ENV {
        command.env(key, value);
    }
}

fn shell_args(shell: &str, command: &str, login: bool) -> Vec<String> {
    let name = Path::new(shell)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();
    if matches!(name.as_str(), "powershell" | "pwsh") {
        let mut args = Vec::new();
        if !login {
            args.push("-NoProfile".into());
        }
        args.push("-Command".into());
        args.push(command.into());
        args
    } else if name == "cmd" {
        vec!["/c".into(), command.into()]
    } else {
        vec![if login { "-lc" } else { "-c" }.into(), command.into()]
    }
}

#[cfg(unix)]
fn detach_process_group() -> std::io::Result<()> {
    let result = unsafe { libc::setsid() };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EPERM) {
            if unsafe { libc::setpgid(0, 0) } == -1 {
                return Err(std::io::Error::last_os_error());
            }
            return Ok(());
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(unix)]
fn signal_process_group(process_group_id: u32, signal: libc::c_int) -> Result<()> {
    let result = unsafe { libc::killpg(process_group_id as libc::pid_t, signal) };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error.into());
        }
    }
    Ok(())
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

fn string_arg<'a>(args: &'a Map<String, Value>, name: &str) -> Result<&'a str> {
    args.get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("{name} is required"))
}

fn workdir_arg(args: &Map<String, Value>, default: &Path) -> Result<PathBuf> {
    let path = args
        .get("workdir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| default.to_owned());
    Ok(if path.is_absolute() {
        path
    } else {
        default.join(path)
    })
}

fn duration_arg(args: &Map<String, Value>, name: &str, default: u64, min: u64, max: u64) -> u64 {
    args.get(name)
        .and_then(Value::as_u64)
        .unwrap_or(default)
        .clamp(min, max)
}

fn max_tokens(args: &Map<String, Value>) -> usize {
    args.get("max_output_tokens")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn runtime() -> (tempfile::TempDir, ShellRuntime) {
        let directory = tempdir().unwrap();
        let runtime = ShellRuntime::new(directory.path().to_owned(), "/bin/sh".into());
        (directory, runtime)
    }

    #[test]
    fn derives_codex_shell_arguments() {
        assert_eq!(shell_args("/bin/bash", "echo ok", true), ["-lc", "echo ok"]);
        assert_eq!(shell_args("/bin/zsh", "echo ok", false), ["-c", "echo ok"]);
        assert_eq!(
            shell_args("pwsh", "Write-Output ok", false),
            ["-NoProfile", "-Command", "Write-Output ok"]
        );
        assert_eq!(shell_args("cmd.exe", "echo ok", true), ["/c", "echo ok"]);
    }

    #[tokio::test]
    async fn short_command_returns_exit_without_session() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"printf hello", "login":false})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 0);
        assert!(result.get("session_id").is_none());
        assert_eq!(result["output"], "hello");
    }

    #[tokio::test]
    async fn running_command_uses_session_then_reports_exit() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"sleep 0.4; printf done", "login":false, "yield_time_ms":250})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        let session_id = result["session_id"].as_u64().unwrap();
        assert!(result.get("exit_code").is_none());
        let result = runtime
            .write_stdin(
                json!({"session_id":session_id, "yield_time_ms":5000})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 0);
        assert!(result.get("session_id").is_none());
        assert_eq!(result["output"], "done");
    }

    #[tokio::test]
    async fn root_exit_is_not_delayed_by_inherited_output_pipe() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"sleep 5 & printf done", "login":false, "yield_time_ms":1000})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 0);
        assert!(result.get("session_id").is_none());
        assert!(result["wall_time_seconds"].as_f64().unwrap() < 2.0);
    }

    #[tokio::test]
    async fn normalizes_noninteractive_environment() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(json!({"cmd":"printf '%s|%s|%s' \"$NO_COLOR\" \"$TERM\" \"$GIT_PAGER\"", "login":false}).as_object().unwrap())
            .await
            .unwrap();
        assert_eq!(result["output"], "1|dumb|cat");
    }

    #[tokio::test]
    async fn tty_flag_attaches_a_real_terminal() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"test -t 0 && printf tty", "login":false, "tty":true})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 0);
        assert!(result["output"].as_str().unwrap().contains("tty"));
    }

    #[tokio::test]
    async fn tty_session_accepts_interactive_input() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"read line; printf 'received:%s' \"$line\"", "login":false, "tty":true, "yield_time_ms":250})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        let session_id = result["session_id"].as_u64().unwrap();
        let result = runtime
            .write_stdin(
                json!({"session_id":session_id, "chars":"hello\n", "yield_time_ms":5000})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 0);
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("received:hello")
        );
    }

    #[tokio::test]
    async fn non_tty_session_rejects_regular_stdin() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"sleep 30", "login":false, "yield_time_ms":250})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        let session_id = result["session_id"].as_u64().unwrap();
        let error = runtime
            .write_stdin(
                json!({"session_id":session_id, "chars":"hello\n"})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("stdin is closed for non-TTY"));
    }

    #[tokio::test]
    async fn ctrl_c_interrupts_non_tty_process_group() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"sleep 30", "login":false, "yield_time_ms":250})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        let session_id = result["session_id"].as_u64().unwrap();
        let result = runtime
            .write_stdin(
                json!({"session_id":session_id, "chars":"\u{3}", "yield_time_ms":5000})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result["exit_code"], 130);
    }

    #[tokio::test]
    async fn decodes_utf8_after_chunk_collection() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"printf '%8191s' '' | tr ' ' x; printf '€'", "login":false})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(result["output"].as_str().unwrap().ends_with('€'));
        assert!(!result["output"].as_str().unwrap().contains('�'));
    }

    #[tokio::test]
    async fn reports_truncation_and_original_size() {
        let (_directory, runtime) = runtime();
        let result = runtime
            .exec_command(
                json!({"cmd":"printf 1234567890", "login":false, "max_output_tokens":1})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(result["original_token_count"], 3);
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .starts_with("Warning: truncated output")
        );
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("tokens truncated")
        );
    }
}
