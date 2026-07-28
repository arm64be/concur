use anyhow::{Context, Result, anyhow, bail};
use chrono::Local;
use clap::Parser;
use concur_protocol::{EnvironmentSnapshot, RegistrationResponse, RelayMessage, config_candidates};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_tungstenite::tungstenite::Message;

mod shell;

use shell::ShellRuntime;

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
    let runtime = Arc::new(ShellRuntime::new(cwd, shell));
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
