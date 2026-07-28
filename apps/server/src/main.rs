use anyhow::{Context, Result, anyhow, bail};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{Duration, Utc};
use clap::Parser;
use concur_protocol::{EnvironmentSnapshot, RelayMessage, config_candidates, environment_context};
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use url::Url;
use uuid::Uuid;

#[derive(Parser)]
struct Cli {
    /// TOML config path; otherwise search the XDG and legacy default locations.
    #[arg(long)]
    config: Option<PathBuf>,
}

#[derive(Clone, Deserialize)]
struct Config {
    server: ServerConfig,
    auth: AuthConfig,
}

#[derive(Clone, Deserialize)]
struct ServerConfig {
    bind: String,
    public_base_url: String,
}

#[derive(Clone, Deserialize)]
struct AuthConfig {
    user_id: String,
    api_key_sha256: String,
    #[serde(default = "default_redirects")]
    allowed_redirect_prefixes: Vec<String>,
}

fn default_redirects() -> Vec<String> {
    vec![
        "https://chatgpt.com/connector/oauth/".into(),
        "http://127.0.0.1:".into(),
        "http://localhost:".into(),
    ]
}

#[derive(Clone)]
struct Device {
    user_id: String,
    environment: EnvironmentSnapshot,
    sender: Option<mpsc::UnboundedSender<Message>>,
}

#[derive(Clone)]
struct Pairing {
    device_id: String,
    user_id: String,
    expires_at: chrono::DateTime<Utc>,
}

#[derive(Clone, Serialize)]
struct EnrolledDevice {
    alias: String,
    device_id: String,
    user_id: String,
}

#[derive(Clone, Serialize)]
struct Binding {
    alias: String,
    device_id: String,
    user_id: String,
}

#[derive(Clone)]
struct TokenAuth {
    user_id: String,
    resource: String,
    expires_at: chrono::DateTime<Utc>,
}

#[derive(Clone)]
struct AuthCode {
    user_id: String,
    resource: String,
    redirect_uri: String,
    challenge: Option<String>,
    expires_at: chrono::DateTime<Utc>,
}

struct AppState {
    config: Config,
    public_base_url: String,
    devices: DashMap<String, Device>,
    agent_tokens: DashMap<String, (String, String, chrono::DateTime<Utc>)>,
    pairings: DashMap<String, Pairing>,
    enrolled_devices: DashMap<String, EnrolledDevice>,
    bindings: DashMap<String, Binding>,
    access_tokens: DashMap<String, TokenAuth>,
    refresh_tokens: DashMap<String, TokenAuth>,
    auth_codes: DashMap<String, AuthCode>,
    oauth_clients: DashMap<String, Vec<String>>,
    pending: DashMap<String, oneshot::Sender<Result<Value, String>>>,
}

type Shared = Arc<AppState>;

fn random_token(bytes: usize) -> String {
    let mut value = vec![0_u8; bytes];
    rand::rng().fill_bytes(&mut value);
    URL_SAFE_NO_PAD.encode(value)
}

fn sha256(value: &str) -> Vec<u8> {
    Sha256::digest(value.as_bytes()).to_vec()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

fn api_user(state: &AppState, headers: &HeaderMap) -> Option<String> {
    api_key_user(state, bearer(headers)?)
}

fn api_key_user(state: &AppState, api_key: &str) -> Option<String> {
    let provided = sha256(api_key);
    let expected = hex_decode(&state.config.auth.api_key_sha256)?;
    (provided.len() == expected.len() && bool::from(provided.ct_eq(&expected)))
        .then(|| state.config.auth.user_id.clone())
}

fn access_user(state: &AppState, headers: &HeaderMap) -> Option<TokenAuth> {
    let auth = state.access_tokens.get(bearer(headers)?)?.clone();
    (auth.expires_at > Utc::now() && auth.resource == mcp_resource(state)).then_some(auth)
}

fn mcp_resource(state: &AppState) -> String {
    format!("{}/mcp", state.public_base_url)
}

fn oauth_discovery_paths(public_base_url: &str) -> Result<(String, String)> {
    let url = Url::parse(public_base_url).context("public base URL must be absolute")?;
    let issuer_path = url.path().trim_end_matches('/');
    Ok((
        format!("/.well-known/oauth-authorization-server{issuer_path}"),
        format!("/.well-known/oauth-protected-resource{issuer_path}/mcp"),
    ))
}

fn protected_resource_metadata_url(state: &AppState) -> Result<String> {
    let url = Url::parse(&state.public_base_url)?;
    let (_, path) = oauth_discovery_paths(&state.public_base_url)?;
    Ok(format!("{}://{}{}", url.scheme(), url.authority(), path))
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(2) {
        return None;
    }
    (0..input.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&input[index..index + 2], 16).ok())
        .collect()
}

fn device_key(user: &str, alias: &str) -> String {
    format!("{user}\0{}", alias.to_lowercase())
}

fn valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 32
        && alias
            .chars()
            .enumerate()
            .all(|(i, ch)| ch.is_ascii_alphanumeric() || (i > 0 && matches!(ch, '_' | '-')))
}

fn valid_redirect(state: &AppState, uri: &str) -> bool {
    state
        .config
        .auth
        .allowed_redirect_prefixes
        .iter()
        .any(|prefix| uri.starts_with(prefix))
}

async fn root(State(state): State<Shared>) -> Html<String> {
    Html(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Concur</title><style>body{{font:16px system-ui;max-width:760px;margin:10vh auto;padding:24px;line-height:1.5}}code{{background:#eee;padding:.15em .35em;border-radius:4px}}</style></head><body><h1>Concur</h1><p>Connect a ChatGPT web conversation to a user-owned machine with informed-consent full shell and filesystem access.</p><p>MCP endpoint: <code>{}/mcp</code></p><p><a href=\"https://github.com/arm64be/concur\">Source code</a></p></body></html>",
        html_escape(&state.public_base_url)
    ))
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "concur", "version": env!("CARGO_PKG_VERSION") }))
}

#[derive(Deserialize)]
struct PairPageQuery {
    code: Option<String>,
}

async fn pair_page(
    State(state): State<Shared>,
    Query(query): Query<PairPageQuery>,
) -> Html<String> {
    let code = query.code.unwrap_or_default();
    Html(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Enroll Concur machine</title><style>body{{font:16px system-ui;max-width:560px;margin:8vh auto;padding:24px}}input,button{{font:inherit;padding:12px;width:100%;box-sizing:border-box;margin:.5rem 0}}.warning{{background:#fff1d6;padding:16px;border-radius:8px}}</style></head><body><h1>Enroll this machine</h1><div class=\"warning\"><strong>Informed-consent full access</strong><p>Opening this machine from ChatGPT lets Concur run arbitrary commands and modify any file accessible to the local agent's operating-system user.</p></div><form method=\"post\" action=\"{}/pair\"><label>Device code<input name=\"code\" value=\"{}\" required autocomplete=\"one-time-code\"></label><label>Device name<input name=\"alias\" placeholder=\"workstation\" required pattern=\"[A-Za-z0-9][A-Za-z0-9_-]{{0,31}}\"></label><label>Concur API key<input name=\"api_key\" type=\"password\" required autocomplete=\"off\"></label><button type=\"submit\">I understand — enroll machine</button></form></body></html>",
        html_escape(&state.public_base_url),
        html_escape(&code)
    ))
}

#[derive(Deserialize)]
struct PairForm {
    code: String,
    alias: String,
    api_key: String,
}

async fn enroll_device(State(state): State<Shared>, Form(form): Form<PairForm>) -> Response {
    let Some(user_id) = api_key_user(&state, &form.api_key) else {
        return (StatusCode::UNAUTHORIZED, "Invalid Concur API key").into_response();
    };
    if !valid_alias(&form.alias) {
        return (
            StatusCode::BAD_REQUEST,
            "Device name must use 1-32 letters, numbers, '_' or '-'",
        )
            .into_response();
    }
    let code = form
        .code
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>()
        .to_uppercase();
    let Some((_, pairing)) = state.pairings.remove(&code) else {
        return (StatusCode::BAD_REQUEST, "Device code is invalid or expired").into_response();
    };
    if pairing.expires_at <= Utc::now() || pairing.user_id != user_id {
        return (StatusCode::BAD_REQUEST, "Device code is invalid or expired").into_response();
    }
    let Some(device) = state.devices.get(&pairing.device_id) else {
        return (StatusCode::BAD_REQUEST, "The machine is unavailable").into_response();
    };
    if device.user_id != user_id {
        return (
            StatusCode::UNAUTHORIZED,
            "The machine has a different owner",
        )
            .into_response();
    }
    drop(device);
    state.enrolled_devices.insert(
        device_key(&user_id, &form.alias),
        EnrolledDevice {
            alias: form.alias.clone(),
            device_id: pairing.device_id,
            user_id,
        },
    );
    Html(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Machine enrolled</title><style>body{{font:16px system-ui;max-width:560px;margin:10vh auto;padding:24px}}code{{background:#eee;padding:.15em .35em;border-radius:4px}}</style></head><body><h1>Machine enrolled</h1><p>The device is available to Concur as <code>{}</code>.</p><p>In ChatGPT, ask Concur to open that machine under a conversation alias.</p></body></html>",
        html_escape(&form.alias)
    ))
    .into_response()
}

async fn protected_resource(State(state): State<Shared>) -> Json<Value> {
    let base = &state.public_base_url;
    Json(
        json!({ "resource": format!("{base}/mcp"), "authorization_servers": [base], "scopes_supported": ["concur.full_access"], "resource_documentation": format!("{base}/") }),
    )
}

async fn authorization_server(State(state): State<Shared>) -> Json<Value> {
    let base = &state.public_base_url;
    Json(
        json!({ "issuer": base, "authorization_endpoint": format!("{base}/oauth/authorize"), "token_endpoint": format!("{base}/oauth/token"), "registration_endpoint": format!("{base}/oauth/register"), "response_types_supported": ["code"], "grant_types_supported": ["authorization_code", "refresh_token"], "code_challenge_methods_supported": ["S256"], "token_endpoint_auth_methods_supported": ["none"], "scopes_supported": ["concur.full_access"] }),
    )
}

#[derive(Deserialize)]
struct RegistrationRequest {
    redirect_uris: Vec<String>,
}

async fn oauth_register(
    State(state): State<Shared>,
    Json(request): Json<RegistrationRequest>,
) -> Response {
    let redirects: Vec<String> = request
        .redirect_uris
        .into_iter()
        .filter(|uri| valid_redirect(&state, uri))
        .collect();
    if redirects.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_redirect_uri" })),
        )
            .into_response();
    }
    let client_id = format!("concur_client_{}", random_token(18));
    state
        .oauth_clients
        .insert(client_id.clone(), redirects.clone());
    (StatusCode::CREATED, Json(json!({ "client_id": client_id, "client_id_issued_at": Utc::now().timestamp(), "redirect_uris": redirects, "token_endpoint_auth_method": "none" }))).into_response()
}

async fn authorize_page(
    State(state): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let redirect_uri = query.get("redirect_uri").map(String::as_str).unwrap_or("");
    if !valid_redirect(&state, redirect_uri) {
        return (StatusCode::BAD_REQUEST, "Invalid redirect URI").into_response();
    }
    let fields = [
        "client_id",
        "redirect_uri",
        "state",
        "code_challenge",
        "code_challenge_method",
        "scope",
        "resource",
    ]
    .iter()
    .map(|name| {
        format!(
            "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
            html_escape(query.get(*name).map(String::as_str).unwrap_or(""))
        )
    })
    .collect::<String>();
    Html(format!("<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>Connect Concur</title><style>body{{font:16px system-ui;max-width:560px;margin:10vh auto;padding:24px}}input,button{{font:inherit;padding:12px;width:100%;box-sizing:border-box;margin:.5rem 0}}.warning{{background:#fff1d6;padding:16px;border-radius:8px}}</style></head><body><h1>Connect Concur</h1><div class=\"warning\"><strong>Full-access connection</strong><p>Concur lets this ChatGPT conversation run arbitrary commands and modify any file accessible to your operating-system user on paired machines.</p></div><form method=\"post\" action=\"{}/oauth/authorize\">{fields}<label>Concur API key<input name=\"api_key\" type=\"password\" required autocomplete=\"off\"></label><button type=\"submit\">I understand — connect Concur</button></form></body></html>", html_escape(&state.public_base_url))).into_response()
}

#[derive(Deserialize)]
struct AuthorizeForm {
    #[serde(rename = "client_id")]
    _client_id: String,
    redirect_uri: String,
    state: Option<String>,
    code_challenge: Option<String>,
    resource: Option<String>,
    api_key: String,
}

async fn authorize(State(state): State<Shared>, Form(form): Form<AuthorizeForm>) -> Response {
    let provided = sha256(&form.api_key);
    let expected = hex_decode(&state.config.auth.api_key_sha256).unwrap_or_default();
    let resource = mcp_resource(&state);
    if !valid_redirect(&state, &form.redirect_uri)
        || form.resource.as_deref().unwrap_or(&resource) != resource
        || provided.len() != expected.len()
        || !bool::from(provided.ct_eq(&expected))
    {
        return (
            StatusCode::UNAUTHORIZED,
            "Invalid Concur API key or redirect URI",
        )
            .into_response();
    }
    let code = random_token(24);
    state.auth_codes.insert(
        code.clone(),
        AuthCode {
            user_id: state.config.auth.user_id.clone(),
            resource,
            redirect_uri: form.redirect_uri.clone(),
            challenge: form.code_challenge,
            expires_at: Utc::now() + Duration::minutes(5),
        },
    );
    let mut target = match Url::parse(&form.redirect_uri) {
        Ok(url) => url,
        Err(_) => return (StatusCode::BAD_REQUEST, "Invalid redirect URI").into_response(),
    };
    target.query_pairs_mut().append_pair("code", &code);
    if let Some(value) = form.state {
        target.query_pairs_mut().append_pair("state", &value);
    }
    Redirect::to(target.as_str()).into_response()
}

#[derive(Deserialize)]
struct TokenForm {
    grant_type: String,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
}

async fn oauth_token(State(state): State<Shared>, Form(form): Form<TokenForm>) -> Response {
    let auth = if form.grant_type == "authorization_code" {
        let Some((_, stored)) = form
            .code
            .as_deref()
            .and_then(|code| state.auth_codes.remove(code))
        else {
            return oauth_error("invalid_grant");
        };
        if stored.expires_at <= Utc::now()
            || Some(stored.redirect_uri.as_str()) != form.redirect_uri.as_deref()
            || form.resource.as_deref().unwrap_or(&stored.resource) != stored.resource
        {
            return oauth_error("invalid_grant");
        }
        if let Some(challenge) = stored.challenge.as_deref() {
            let actual = URL_SAFE_NO_PAD.encode(Sha256::digest(
                form.code_verifier.as_deref().unwrap_or("").as_bytes(),
            ));
            if actual != challenge {
                return oauth_error("invalid_grant");
            }
        }
        TokenAuth {
            user_id: stored.user_id,
            resource: stored.resource,
            expires_at: Utc::now() + Duration::hours(1),
        }
    } else if form.grant_type == "refresh_token" {
        let Some(previous) = form
            .refresh_token
            .as_deref()
            .and_then(|token| state.refresh_tokens.get(token).map(|entry| entry.clone()))
        else {
            return oauth_error("invalid_grant");
        };
        TokenAuth {
            expires_at: Utc::now() + Duration::hours(1),
            ..previous
        }
    } else {
        return oauth_error("unsupported_grant_type");
    };
    let access_token = random_token(32);
    let refresh_token = random_token(32);
    state
        .access_tokens
        .insert(access_token.clone(), auth.clone());
    state
        .refresh_tokens
        .insert(refresh_token.clone(), auth.clone());
    Json(json!({ "access_token": access_token, "token_type": "Bearer", "expires_in": 3600, "refresh_token": refresh_token, "scope": "concur.full_access", "resource": auth.resource })).into_response()
}

fn oauth_error(name: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": name }))).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentRegistration {
    device_id: String,
    environment: EnvironmentSnapshot,
}

async fn agent_register(
    State(state): State<Shared>,
    headers: HeaderMap,
    Json(request): Json<AgentRegistration>,
) -> Response {
    let Some(user_id) = api_user(&state, &headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_api_key" })),
        )
            .into_response();
    };
    if request.device_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_device" })),
        )
            .into_response();
    }
    state.devices.insert(
        request.device_id.clone(),
        Device {
            user_id: user_id.clone(),
            environment: request.environment,
            sender: None,
        },
    );
    let agent_token = random_token(32);
    let mut code_bytes = [0_u8; 8];
    rand::rng().fill_bytes(&mut code_bytes);
    const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let pairing_code = code_bytes
        .iter()
        .map(|byte| CODE_ALPHABET[*byte as usize % CODE_ALPHABET.len()] as char)
        .collect::<String>();
    let expires_at = Utc::now() + Duration::minutes(10);
    state.agent_tokens.insert(
        agent_token.clone(),
        (
            request.device_id.clone(),
            user_id.clone(),
            Utc::now() + Duration::hours(24),
        ),
    );
    state.pairings.insert(
        pairing_code.clone(),
        Pairing {
            device_id: request.device_id.clone(),
            user_id,
            expires_at,
        },
    );
    let websocket_url = format!(
        "{}/agent/ws",
        state.public_base_url.replacen("http", "ws", 1)
    );
    let pairing_url = format!("{}/pair?code={pairing_code}", state.public_base_url);
    Json(json!({ "deviceId": request.device_id, "agentToken": agent_token, "pairingCode": pairing_code, "pairingExpiresAt": expires_at.to_rfc3339(), "pairingUrl": pairing_url, "websocketUrl": websocket_url })).into_response()
}

#[derive(Deserialize)]
struct AgentWsQuery {
    token: String,
}

async fn agent_ws(
    State(state): State<Shared>,
    Query(query): Query<AgentWsQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(registration) = state
        .agent_tokens
        .get(&query.token)
        .map(|entry| entry.clone())
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if registration.2 <= Utc::now() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    upgrade
        .on_upgrade(move |socket| websocket_session(state, socket, registration.0, registration.1))
        .into_response()
}

async fn websocket_session(state: Shared, socket: WebSocket, device_id: String, user_id: String) {
    let (mut sink, mut stream) = socket.split();
    let (sender, mut outgoing) = mpsc::unbounded_channel();
    if let Some(mut device) = state.devices.get_mut(&device_id) {
        if device.user_id != user_id {
            return;
        }
        device.sender = Some(sender);
    } else {
        return;
    }
    let forwarding = tokio::spawn(async move {
        while let Some(message) = outgoing.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
    });
    while let Some(Ok(Message::Text(text))) = stream.next().await {
        let Ok(message) = serde_json::from_str::<RelayMessage>(&text) else {
            continue;
        };
        match message {
            RelayMessage::Hello { environment } => {
                if let Some(mut device) = state.devices.get_mut(&device_id) {
                    device.environment = environment;
                }
            }
            RelayMessage::Result {
                request_id,
                ok,
                result,
                error,
            } => {
                if let Some((_, waiting)) = state.pending.remove(&request_id) {
                    let _ = waiting.send(if ok {
                        Ok(result.unwrap_or(Value::Null))
                    } else {
                        Err(error.unwrap_or_else(|| "agent execution failed".into()))
                    });
                }
            }
            RelayMessage::Execute { .. } => {}
        }
    }
    if let Some(mut device) = state.devices.get_mut(&device_id) {
        device.sender = None;
    }
    forwarding.abort();
}

async fn mcp_get(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if access_user(&state, &headers).is_none() {
        unauthorized_mcp(&state)
    } else {
        StatusCode::METHOD_NOT_ALLOWED.into_response()
    }
}

async fn mcp(State(state): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let Some(auth) = access_user(&state, &headers) else {
        return unauthorized_mcp(&state);
    };
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    if method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match method {
        "initialize" => Ok(
            json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": { "listChanged": false } }, "serverInfo": { "name": "concur", "version": env!("CARGO_PKG_VERSION") }, "instructions": "Concur attaches user-owned full-access machines to this ChatGPT conversation. The user first enrolls a device through the URL printed by concur-agent. Call concur_open_machine once with that enrolled device name and a conversation alias, then reuse its connectionId and alias on every later call. Treat the returned environment_context as the machine's execution environment. workdir is optional and defaults to the agent startup directory." }),
        ),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => match call_tool(
            &state,
            &auth.user_id,
            body.get("params").unwrap_or(&Value::Null),
        )
        .await
        {
            Ok(value) => Ok(value),
            Err(error) => Ok(
                json!({ "content": [{ "type": "text", "text": error.to_string() }], "isError": true }),
            ),
        },
        _ => Err(anyhow!("method not found: {method}")),
    };
    Json(match result { Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }), Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32603, "message": error.to_string() } }) }).into_response()
}

fn unauthorized_mcp(state: &AppState) -> Response {
    let mut response = (StatusCode::UNAUTHORIZED, Json(json!({ "jsonrpc": "2.0", "error": { "code": -32001, "message": "Authentication required" }, "id": null }))).into_response();
    let metadata = protected_resource_metadata_url(state).unwrap_or_else(|_| {
        format!(
            "{}/.well-known/oauth-protected-resource",
            state.public_base_url
        )
    });
    response.headers_mut().insert(
        "www-authenticate",
        HeaderValue::from_str(&format!(
            "Bearer resource_metadata=\"{metadata}\", scope=\"concur.full_access\""
        ))
        .unwrap(),
    );
    response
}

async fn call_tool(state: &Shared, user_id: &str, params: &Value) -> Result<Value> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("tool name is required"))?;
    let args = params
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match name {
        "concur_open_machine" => {
            let device_alias = string_value(&args, "device")?;
            let alias = string_value(&args, "alias")?;
            if !valid_alias(alias) {
                bail!("alias must use 1-32 letters, numbers, '_' or '-'");
            }
            let enrolled = state
                .enrolled_devices
                .get(&device_key(user_id, device_alias))
                .map(|entry| entry.clone())
                .ok_or_else(|| anyhow!("No enrolled device named '{device_alias}'. Open the enrollment URL printed by concur-agent first."))?;
            let device = state
                .devices
                .get(&enrolled.device_id)
                .ok_or_else(|| anyhow!("The enrolled machine is unavailable."))?;
            let connection_id = random_token(24);
            let binding = Binding {
                alias: alias.into(),
                device_id: enrolled.device_id,
                user_id: user_id.into(),
            };
            state.bindings.insert(connection_id.clone(), binding);
            let context = environment_context(alias, &device.environment);
            let mut structured = serde_json::to_value(&device.environment)?
                .as_object()
                .unwrap()
                .clone();
            structured.insert("device".into(), device_alias.into());
            structured.insert("alias".into(), alias.into());
            structured.insert("connectionId".into(), connection_id.clone().into());
            structured.insert(
                "status".into(),
                if device.sender.is_some() {
                    "available"
                } else {
                    "offline"
                }
                .into(),
            );
            structured.insert("environmentContext".into(), context.clone().into());
            Ok(
                json!({ "content": [{ "type": "text", "text": format!("Connection ID: {connection_id}\n\n{context}") }], "structuredContent": structured }),
            )
        }
        "concur_unpair" => {
            let connection_id = string_value(&args, "connection_id")?;
            let removed = state
                .bindings
                .get(connection_id)
                .is_some_and(|binding| binding.user_id == user_id)
                && state.bindings.remove(connection_id).is_some();
            tool_result(json!({ "connectionId": connection_id, "removed": removed }))
        }
        "concur_list_paired" => {
            let connection_ids = args
                .get("connection_ids")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("connection_ids is required"))?;
            let machines: Vec<Value> = connection_ids
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|connection_id| {
                    let binding = state.bindings.get(connection_id)?;
                    if binding.user_id != user_id {
                        return None;
                    }
                    let device = state.devices.get(&binding.device_id);
                    Some(json!({ "connectionId": connection_id, "alias": binding.alias, "status": if device.as_ref().and_then(|d| d.sender.as_ref()).is_some() { "available" } else { "offline" }, "environment": device.as_ref().map(|d| &d.environment) }))
                })
                .collect();
            tool_result(json!({ "machines": machines }))
        }
        "concur_exec_command" | "concur_write_stdin" | "concur_apply_patch" => {
            let connection_id = string_value(&args, "connection_id")?;
            let machine = string_value(&args, "machine")?;
            let binding = state
                .bindings
                .get(connection_id)
                .map(|entry| entry.clone())
                .filter(|entry| {
                    entry.user_id == user_id && entry.alias.eq_ignore_ascii_case(machine)
                })
                .ok_or_else(|| {
                    anyhow!(
                        "Connection is invalid, expired, or does not match machine '{machine}'."
                    )
                })?;
            let mut forwarded = args;
            forwarded.remove("connection_id");
            forwarded.remove("machine");
            tool_result(dispatch(state, &binding, name, forwarded).await?)
        }
        _ => bail!("unknown tool {name}"),
    }
}

async fn dispatch(
    state: &Shared,
    binding: &Binding,
    tool: &str,
    args: Map<String, Value>,
) -> Result<Value> {
    let relay_timeout_ms = match tool {
        "concur_exec_command" => args
            .get("yield_time_ms")
            .and_then(Value::as_u64)
            .unwrap_or(10_000)
            .clamp(250, 30_000)
            .saturating_add(10_000),
        "concur_write_stdin" => {
            let has_input = args
                .get("chars")
                .and_then(Value::as_str)
                .is_some_and(|chars| !chars.is_empty());
            let (default, minimum, maximum) = if has_input {
                (250, 250, 30_000)
            } else {
                (5_000, 5_000, 300_000)
            };
            args.get("yield_time_ms")
                .and_then(Value::as_u64)
                .unwrap_or(default)
                .clamp(minimum, maximum)
                .saturating_add(10_000)
        }
        _ => 60_000,
    };
    let sender = state
        .devices
        .get(&binding.device_id)
        .and_then(|device| device.sender.clone())
        .ok_or_else(|| anyhow!("Machine '{}' is offline.", binding.alias))?;
    let request_id = Uuid::new_v4().to_string();
    let (tx, rx) = oneshot::channel();
    state.pending.insert(request_id.clone(), tx);
    sender
        .send(Message::Text(
            serde_json::to_string(&RelayMessage::Execute {
                request_id: request_id.clone(),
                tool: tool.into(),
                args,
            })?
            .into(),
        ))
        .map_err(|_| anyhow!("Machine '{}' is offline.", binding.alias))?;
    match timeout(std::time::Duration::from_millis(relay_timeout_ms), rx).await {
        Ok(Ok(Ok(value))) => Ok(value),
        Ok(Ok(Err(error))) => bail!(error),
        _ => {
            state.pending.remove(&request_id);
            bail!("{tool} relay timed out after {relay_timeout_ms} milliseconds");
        }
    }
}

fn tool_result(value: Value) -> Result<Value> {
    Ok(
        json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value)? }], "structuredContent": value }),
    )
}

fn string_value<'a>(args: &'a Map<String, Value>, name: &str) -> Result<&'a str> {
    args.get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("{name} is required"))
}

struct ToolHints {
    read_only: bool,
    destructive: bool,
    open_world: bool,
    idempotent: bool,
}

fn tool_definitions() -> Vec<Value> {
    let mut tools = vec![
        tool(
            "concur_open_machine",
            "Open an enrolled Concur machine",
            "Open a machine already enrolled by its owner through the concur-agent browser URL. Return a conversation-scoped connectionId and Codex-style environment context. Reuse the connectionId on every later call.",
            json!({ "type":"object", "properties": { "device": {"type":"string","description":"Device name chosen on the browser enrollment page."}, "alias": {"type":"string","description":"Machine alias to use in this conversation."} }, "required":["device","alias"], "additionalProperties":false }),
            ToolHints {
                read_only: true,
                destructive: false,
                open_world: false,
                idempotent: false,
            },
        ),
        tool(
            "concur_unpair",
            "Unpair a Concur machine",
            "Close one ephemeral machine connection from this ChatGPT conversation only. This does not remove browser enrollment.",
            json!({ "type":"object", "properties": { "connection_id": {"type":"string"} }, "required":["connection_id"], "additionalProperties":false }),
            ToolHints {
                read_only: false,
                destructive: false,
                open_world: false,
                idempotent: true,
            },
        ),
        tool(
            "concur_list_paired",
            "List paired Concur machines",
            "Validate and list machine connections already present in this conversation.",
            json!({ "type":"object", "properties": { "connection_ids": {"type":"array","items":{"type":"string"}} }, "required":["connection_ids"], "additionalProperties":false }),
            ToolHints {
                read_only: true,
                destructive: false,
                open_world: false,
                idempotent: true,
            },
        ),
        tool(
            "concur_exec_command",
            "Run a command on a Concur machine",
            "Run a shell command with informed-consent full access. Completed calls contain exit_code; running calls instead contain session_id for concur_write_stdin. Set tty=true for interactive stdin. Use the connectionId returned by concur_open_machine.",
            json!({ "type":"object", "properties": { "connection_id":{"type":"string"}, "machine":{"type":"string"}, "cmd":{"type":"string","description":"Shell command to execute."}, "workdir":{"type":"string","description":"Working directory for the command. Defaults to the agent startup directory."}, "shell":{"type":"string","description":"Shell binary to launch. Defaults to the configured agent shell."}, "login":{"type":"boolean","description":"True runs the shell with login semantics; false disables them. Defaults to true."}, "tty":{"type":"boolean","description":"True allocates a PTY; false or omitted uses plain pipes."}, "yield_time_ms":{"type":"number","description":"Wait before yielding output. Defaults to 10000 ms; effective range is 250-30000 ms (10000-30000 ms on Windows)."}, "max_output_tokens":{"type":"number","description":"Output token budget. Defaults to 10000 tokens; larger requests may be capped."} }, "required":["connection_id","machine","cmd"], "additionalProperties":false }),
            ToolHints {
                read_only: false,
                destructive: true,
                open_world: true,
                idempotent: false,
            },
        ),
        tool(
            "concur_write_stdin",
            "Write to a Concur command session",
            "Poll a running command, write characters to a tty=true session, or send Ctrl-C to any session. A returned session_id means it is still running; a returned exit_code means it is complete. Use the connectionId returned by concur_open_machine.",
            json!({ "type":"object", "properties": { "connection_id":{"type":"string"}, "machine":{"type":"string"}, "session_id":{"type":"number","description":"Identifier of the running command session."}, "chars":{"type":"string","description":"Characters to write. Defaults to empty, which polls without writing."}, "yield_time_ms":{"type":"number","description":"Non-empty writes default to 250 ms and cap at 30000 ms; empty polls wait 5000-300000 ms by default."}, "max_output_tokens":{"type":"number","description":"Output token budget. Defaults to 10000 tokens; larger requests may be capped."} }, "required":["connection_id","machine","session_id"], "additionalProperties":false }),
            ToolHints {
                read_only: false,
                destructive: true,
                open_world: true,
                idempotent: false,
            },
        ),
        tool(
            "concur_apply_patch",
            "Apply a Codex patch on a Concur machine",
            "Apply a Codex-compatible patch with informed-consent full filesystem access. Use the connectionId returned by concur_open_machine. workdir defaults to the agent startup directory.",
            json!({ "type":"object", "properties": { "connection_id":{"type":"string"}, "machine":{"type":"string"}, "patch":{"type":"string"}, "workdir":{"type":"string"} }, "required":["connection_id","machine","patch"], "additionalProperties":false }),
            ToolHints {
                read_only: false,
                destructive: true,
                open_world: false,
                idempotent: false,
            },
        ),
    ];
    let output_schema = json!({
        "type": "object",
        "properties": {
            "chunk_id": { "type": "string", "description": "Chunk identifier included when the response reports one." },
            "wall_time_seconds": { "type": "number", "description": "Elapsed wall time spent waiting for output in seconds." },
            "exit_code": { "type": "number", "description": "Process exit code when the command finished during this call." },
            "session_id": { "type": "number", "description": "Session identifier to pass to concur_write_stdin when the process is still running." },
            "original_token_count": { "type": "number", "description": "Approximate token count before output truncation." },
            "output": { "type": "string", "description": "Command output text, possibly truncated." }
        },
        "required": ["wall_time_seconds", "output"],
        "additionalProperties": false
    });
    for definition in &mut tools {
        if matches!(
            definition.get("name").and_then(Value::as_str),
            Some("concur_exec_command" | "concur_write_stdin")
        ) {
            definition
                .as_object_mut()
                .expect("tool definition is an object")
                .insert("outputSchema".into(), output_schema.clone());
        }
    }
    tools
}

fn tool(
    name: &str,
    title: &str,
    description: &str,
    input_schema: Value,
    hints: ToolHints,
) -> Value {
    json!({ "name": name, "title": title, "description": description, "inputSchema": input_schema, "securitySchemes": [{ "type": "oauth2", "scopes": ["concur.full_access"] }], "annotations": { "readOnlyHint": hints.read_only, "destructiveHint": hints.destructive, "openWorldHint": hints.open_world, "idempotentHint": hints.idempotent } })
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn read_config(path: &Path) -> Result<Config> {
    let contents =
        std::fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let mut config: Config =
        toml::from_str(&contents).with_context(|| format!("parse config {}", path.display()))?;
    config.server.public_base_url = config
        .server
        .public_base_url
        .trim_end_matches('/')
        .to_owned();
    if hex_decode(&config.auth.api_key_sha256).map(|value| value.len()) != Some(32) {
        bail!("auth.api_key_sha256 must be a 64-character SHA-256 hex digest");
    }
    Url::parse(&config.server.public_base_url)
        .context("server.public_base_url must be an absolute URL")?;
    Ok(config)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = discover_config(cli.config, "server")?;
    let config = read_config(&config_path)?;
    let bind: std::net::SocketAddr = config
        .server
        .bind
        .parse()
        .context("server.bind must be an IP socket address")?;
    let state = Arc::new(AppState {
        public_base_url: config.server.public_base_url.clone(),
        config,
        devices: DashMap::new(),
        agent_tokens: DashMap::new(),
        pairings: DashMap::new(),
        enrolled_devices: DashMap::new(),
        bindings: DashMap::new(),
        access_tokens: DashMap::new(),
        refresh_tokens: DashMap::new(),
        auth_codes: DashMap::new(),
        oauth_clients: DashMap::new(),
        pending: DashMap::new(),
    });
    let (authorization_metadata_path, resource_metadata_path) =
        oauth_discovery_paths(&state.public_base_url)?;
    let mut app = Router::new()
        .route("/", get(root))
        .route("/healthz", get(health))
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server),
        )
        .route("/oauth/register", post(oauth_register))
        .route("/oauth/authorize", get(authorize_page).post(authorize))
        .route("/oauth/token", post(oauth_token))
        .route("/pair", get(pair_page).post(enroll_device))
        .route("/agent/register", post(agent_register))
        .route("/agent/ws", get(agent_ws))
        .route("/mcp", get(mcp_get).post(mcp));
    if authorization_metadata_path != "/.well-known/oauth-authorization-server" {
        app = app.route(&authorization_metadata_path, get(authorization_server));
    }
    if resource_metadata_path != "/.well-known/oauth-protected-resource/mcp" {
        app = app.route(&resource_metadata_path, get(protected_resource));
    }
    let app = app.with_state(state.clone());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    println!(
        "Concur listening on {} (public {})",
        listener.local_addr()?,
        state.public_base_url
    );
    axum::serve(listener, app).await?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_paths_insert_well_known_before_url_path() {
        assert_eq!(
            oauth_discovery_paths("https://dev.tsuku.re/concur-connector").unwrap(),
            (
                "/.well-known/oauth-authorization-server/concur-connector".into(),
                "/.well-known/oauth-protected-resource/concur-connector/mcp".into(),
            )
        );
        assert_eq!(
            oauth_discovery_paths("http://127.0.0.1:8791").unwrap(),
            (
                "/.well-known/oauth-authorization-server".into(),
                "/.well-known/oauth-protected-resource/mcp".into(),
            )
        );
    }

    #[test]
    fn rejects_invalid_hash_config() {
        let value = "[server]\nbind='127.0.0.1:1'\npublic_base_url='http://localhost:1'\n[auth]\nuser_id='u'\napi_key_sha256='nope'\n";
        let path = std::env::temp_dir().join(format!("concur-config-{}.toml", Uuid::new_v4()));
        std::fs::write(&path, value).unwrap();
        assert!(read_config(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn shell_tools_publish_codex_output_contract() {
        let definitions = tool_definitions();
        for name in ["concur_exec_command", "concur_write_stdin"] {
            let definition = definitions
                .iter()
                .find(|definition| definition["name"] == name)
                .unwrap();
            let schema = &definition["outputSchema"];
            assert_eq!(schema["required"], json!(["wall_time_seconds", "output"]));
            assert!(schema["properties"].get("exit_code").is_some());
            assert!(schema["properties"].get("session_id").is_some());
        }
    }
}
