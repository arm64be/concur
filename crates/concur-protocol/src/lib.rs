use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentSnapshot {
    pub device_id: String,
    pub cwd: String,
    pub shell: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub current_date: String,
    pub timezone: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrationResponse {
    pub device_id: String,
    pub agent_token: String,
    pub pairing_code: String,
    pub pairing_expires_at: String,
    pub pairing_url: String,
    pub websocket_url: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RelayMessage {
    Execute {
        #[serde(rename = "requestId")]
        request_id: String,
        tool: String,
        args: Map<String, Value>,
    },
    Result {
        #[serde(rename = "requestId")]
        request_id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Hello {
        environment: EnvironmentSnapshot,
    },
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn environment_context(alias: &str, environment: &EnvironmentSnapshot) -> String {
    format!(
        "<environment_context>\n  <environments>\n    <environment id=\"{}\">\n      <cwd>{}</cwd>\n      <shell>{}</shell>\n    </environment>\n  </environments>\n  <current_date>{}</current_date>\n  <timezone>{}</timezone>\n  <filesystem><workspace_roots><root>/</root></workspace_roots><permission_profile type=\"disabled\"><file_system type=\"unrestricted\" /></permission_profile></filesystem>\n</environment_context>",
        xml_escape(alias),
        xml_escape(&environment.cwd),
        xml_escape(&environment.shell),
        xml_escape(&environment.current_date),
        xml_escape(&environment.timezone)
    )
}

/// Returns config paths in precedence order for a Concur component.
///
/// Concur supports the requested singular `XDG_CONFIG_DIR` in addition to the
/// standard `XDG_CONFIG_HOME` and colon-separated `XDG_CONFIG_DIRS` variables.
pub fn config_candidates(component: &str) -> Vec<PathBuf> {
    let filename = format!("{component}.toml");
    let mut candidates = Vec::new();
    if let Some(root) = nonempty_env("XDG_CONFIG_HOME") {
        candidates.push(PathBuf::from(root).join("concur").join(&filename));
    }
    if let Some(root) = nonempty_env("XDG_CONFIG_DIR") {
        candidates.push(PathBuf::from(root).join("concur").join(&filename));
    }
    if let Some(home) = nonempty_env("HOME") {
        candidates.push(PathBuf::from(home).join(".config/concur").join(&filename));
    }
    let system_roots = nonempty_env("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
    for root in system_roots.split(':').filter(|root| !root.is_empty()) {
        candidates.push(PathBuf::from(root).join("concur").join(&filename));
    }
    candidates.push(PathBuf::from(format!("concur-{component}.toml")));
    let mut seen = HashSet::new();
    candidates.retain(|path| seen.insert(path.clone()));
    candidates
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_matches_codex_shape_and_escapes_values() {
        let environment = EnvironmentSnapshot {
            device_id: "d".into(),
            cwd: "/tmp/a&b".into(),
            shell: "zsh".into(),
            hostname: "host".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            current_date: "2026-07-27".into(),
            timezone: "Europe/Prague".into(),
        };
        let context = environment_context("studio", &environment);
        assert!(context.contains("<environment id=\"studio\">"));
        assert!(context.contains("<cwd>/tmp/a&amp;b</cwd>"));
        assert!(context.contains("permission_profile type=\"disabled\""));
    }
}
