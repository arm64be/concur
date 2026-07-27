use anyhow::{Context, Result, anyhow, bail};
use chrono::Local;
use clap::Parser;
use concur_protocol::{EnvironmentSnapshot, RegistrationResponse, RelayMessage, config_candidates};
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::{Mutex, Notify};
use tokio::time::{Duration, sleep};
use tokio_tungstenite::tungstenite::Message;

const CONSENT: &str = "I UNDERSTAND CONCUR HAS FULL ACCESS";

#[derive(Parser)]
struct Cli {
    /// TOML config path; otherwise search the XDG and legacy default locations.
    #[arg(long)]
    config: Option<PathBuf>,
}

#[derive(Clone, Deserialize)]
struct Config {
    agent: AgentConfig,
}

#[derive(Clone, Deserialize)]
struct AgentConfig {
    server_url: String,
    api_key: String,
    #[serde(default)]
    default_workdir: Option<PathBuf>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    informed_consent: bool,
}

struct CommandSession {
    stdin: Mutex<Option<ChildStdin>>,
    output: Mutex<String>,
    exit_code: Mutex<Option<i32>>,
    complete: Notify,
}

struct Runtime {
    default_workdir: PathBuf,
    shell: String,
    sessions: DashMap<u64, Arc<CommandSession>>,
    next_session: AtomicU64,
}

impl Runtime {
    async fn execute(&self, tool: &str, args: &Map<String, Value>) -> Result<Value> {
        match tool {
            "concur_exec_command" => self.exec_command(args).await,
            "concur_write_stdin" => self.write_stdin(args).await,
            "concur_apply_patch" => self.apply_patch(args),
            _ => bail!("unsupported tool {tool}"),
        }
    }

    async fn exec_command(&self, args: &Map<String, Value>) -> Result<Value> {
        let command = string_arg(args, "cmd")?;
        let workdir = workdir_arg(args, &self.default_workdir)?;
        let shell = args
            .get("shell")
            .and_then(Value::as_str)
            .unwrap_or(&self.shell);
        let login = args.get("login").and_then(Value::as_bool).unwrap_or(true);
        let mut child = Command::new(shell)
            .arg(if cfg!(windows) {
                "-Command"
            } else if login {
                "-lc"
            } else {
                "-c"
            })
            .arg(command)
            .current_dir(workdir)
            .kill_on_drop(false)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .with_context(|| format!("start shell {shell}"))?;
        let session_id = self.next_session.fetch_add(1, Ordering::Relaxed);
        let session = Arc::new(CommandSession {
            stdin: Mutex::new(child.stdin.take()),
            output: Mutex::new(String::new()),
            exit_code: Mutex::new(None),
            complete: Notify::new(),
        });
        let stdout_task = child
            .stdout
            .take()
            .map(|stdout| collect_stream(stdout, session.clone()));
        let stderr_task = child
            .stderr
            .take()
            .map(|stderr| collect_stream(stderr, session.clone()));
        let waiting = session.clone();
        tokio::spawn(async move {
            let code = child
                .wait()
                .await
                .ok()
                .and_then(|status| status.code())
                .unwrap_or(1);
            if let Some(task) = stdout_task {
                let _ = task.await;
            }
            if let Some(task) = stderr_task {
                let _ = task.await;
            }
            *waiting.exit_code.lock().await = Some(code);
            waiting.complete.notify_waiters();
        });
        self.sessions.insert(session_id, session.clone());
        let result = collect_result(
            &session,
            duration_arg(args, "yield_time_ms", 10_000, 250, 30_000),
            max_bytes(args),
        )
        .await;
        if !result["running"].as_bool().unwrap_or(false) {
            self.sessions.remove(&session_id);
        }
        Ok(if result["running"].as_bool() == Some(true) {
            with_session(result, session_id)
        } else {
            result
        })
    }

    async fn write_stdin(&self, args: &Map<String, Value>) -> Result<Value> {
        let id = args
            .get("session_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("session_id is required"))?;
        let session = self
            .sessions
            .get(&id)
            .map(|entry| entry.value().clone())
            .ok_or_else(|| anyhow!("unknown or completed session {id}"))?;
        let chars = args.get("chars").and_then(Value::as_str).unwrap_or("");
        if !chars.is_empty() {
            let mut guard = session.stdin.lock().await;
            let stdin = guard
                .as_mut()
                .ok_or_else(|| anyhow!("stdin is closed for session {id}"))?;
            stdin.write_all(chars.as_bytes()).await?;
            stdin.flush().await?;
        }
        let default_wait = if chars.is_empty() { 5_000 } else { 250 };
        let result = collect_result(
            &session,
            duration_arg(args, "yield_time_ms", default_wait, 250, 300_000),
            max_bytes(args),
        )
        .await;
        if !result["running"].as_bool().unwrap_or(false) {
            self.sessions.remove(&id);
        }
        Ok(if result["running"].as_bool() == Some(true) {
            with_session(result, id)
        } else {
            result
        })
    }

    fn apply_patch(&self, args: &Map<String, Value>) -> Result<Value> {
        let patch = string_arg(args, "patch")?;
        let workdir = workdir_arg(args, &self.default_workdir)?;
        let output = concur_apply_patch::apply_patch(patch, &workdir)?;
        Ok(json!({ "output": output, "exitCode": 0, "running": false }))
    }
}

fn collect_stream(
    mut stream: impl AsyncRead + Unpin + Send + 'static,
    session: Arc<CommandSession>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = [0_u8; 8192];
        while let Ok(count) = stream.read(&mut buffer).await {
            if count == 0 {
                break;
            }
            session
                .output
                .lock()
                .await
                .push_str(&String::from_utf8_lossy(&buffer[..count]));
        }
    })
}

async fn collect_result(session: &CommandSession, wait_ms: u64, limit: usize) -> Value {
    if session.exit_code.lock().await.is_none() {
        tokio::select! { _ = session.complete.notified() => {}, _ = sleep(Duration::from_millis(wait_ms)) => {} }
    }
    let running = session.exit_code.lock().await.is_none();
    let exit_code = *session.exit_code.lock().await;
    let mut output = session.output.lock().await;
    let split = output.len().saturating_sub(limit);
    let split = output.floor_char_boundary(split);
    let text = output[split..].to_owned();
    output.clear();
    json!({ "output": text, "exitCode": exit_code, "running": running })
}

fn with_session(mut value: Value, id: u64) -> Value {
    value
        .as_object_mut()
        .unwrap()
        .insert("sessionId".into(), id.into());
    value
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

fn max_bytes(args: &Map<String, Value>) -> usize {
    (args
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(10_000)
        .clamp(256, 500_000)
        * 4) as usize
}

fn read_config(path: &Path) -> Result<Config> {
    let contents =
        std::fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    toml::from_str(&contents).with_context(|| format!("parse config {}", path.display()))
}

fn confirm_full_access(configured: bool) -> Result<()> {
    if configured {
        return Ok(());
    }
    eprintln!(
        "\nConcur grants paired ChatGPT conversations unrestricted shell and filesystem access as your user. Commands may read secrets, alter or delete files, install software, and transmit data.\n"
    );
    eprint!("Type exactly '{CONSENT}' to continue: ");
    io::stderr().flush()?;
    let mut response = String::new();
    io::stdin().read_line(&mut response)?;
    if response.trim_end() != CONSENT {
        bail!("full-access consent was not granted");
    }
    Ok(())
}

fn environment(device_id: String, cwd: &Path, shell: &str) -> EnvironmentSnapshot {
    EnvironmentSnapshot {
        device_id,
        cwd: cwd.display().to_string(),
        shell: Path::new(shell)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        hostname: hostname::get()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        current_date: Local::now().format("%Y-%m-%d").to_string(),
        timezone: iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".into()),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = discover_config(cli.config, "agent")?;
    let config = read_config(&config_path)?;
    confirm_full_access(config.agent.informed_consent)?;
    let cwd = config
        .agent
        .default_workdir
        .clone()
        .unwrap_or(std::env::current_dir()?);
    let cwd = cwd
        .canonicalize()
        .with_context(|| format!("resolve default_workdir {}", cwd.display()))?;
    let shell = config.agent.shell.clone().unwrap_or_else(|| {
        if cfg!(windows) {
            "powershell".into()
        } else {
            "/bin/sh".into()
        }
    });
    let identity = format!(
        "{}\0{}\0{}",
        hostname::get()?.to_string_lossy(),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let device_id = hex::encode(Sha256::digest(identity.as_bytes()))[..24].to_owned();
    let snapshot = environment(device_id.clone(), &cwd, &shell);
    let base = config.agent.server_url.trim_end_matches('/');
    let registration = reqwest::Client::new()
        .post(format!("{base}/agent/register"))
        .bearer_auth(&config.agent.api_key)
        .json(&json!({ "deviceId": device_id, "environment": snapshot }))
        .send()
        .await?;
    if !registration.status().is_success() {
        bail!(
            "registration failed: {} {}",
            registration.status(),
            registration.text().await?
        );
    }
    let registration: RegistrationResponse = registration.json().await?;
    println!(
        "Enrollment URL: {}\nDevice code: {}\nExpires: {}\nDefault directory: {}",
        registration.pairing_url,
        registration.pairing_code,
        registration.pairing_expires_at,
        cwd.display()
    );
    let mut websocket_url = url::Url::parse(&registration.websocket_url)?;
    websocket_url
        .query_pairs_mut()
        .append_pair("token", &registration.agent_token);
    let (socket, _) = tokio_tungstenite::connect_async(websocket_url.as_str()).await?;
    let (mut sender, mut receiver) = socket.split();
    sender
        .send(Message::Text(
            serde_json::to_string(&RelayMessage::Hello {
                environment: snapshot,
            })?
            .into(),
        ))
        .await?;
    let runtime = Arc::new(Runtime {
        default_workdir: cwd,
        shell,
        sessions: DashMap::new(),
        next_session: AtomicU64::new(1),
    });
    while let Some(message) = receiver.next().await {
        let Message::Text(text) = message? else {
            continue;
        };
        let RelayMessage::Execute {
            request_id,
            tool,
            args,
        } = serde_json::from_str(&text)?
        else {
            continue;
        };
        let response = match runtime.execute(&tool, &args).await {
            Ok(result) => RelayMessage::Result {
                request_id,
                ok: true,
                result: Some(result),
                error: None,
            },
            Err(error) => RelayMessage::Result {
                request_id,
                ok: false,
                result: None,
                error: Some(format!("{error:#}")),
            },
        };
        sender
            .send(Message::Text(serde_json::to_string(&response)?.into()))
            .await?;
    }
    bail!("Concur relay disconnected")
}

fn discover_config(explicit: Option<PathBuf>, component: &str) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    let candidates = config_candidates(component);
    candidates
        .iter()
        .find(|path| path.is_file())
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "no Concur {component} config found; searched {}",
                candidates
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}
