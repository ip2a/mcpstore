//! Generate `satellite/plugins/<id>/plugin.toml` from two mutually exclusive
//! inputs, so manifests are never hand-edited:
//!
//! - `satellite/plugins/agents.toml` — canonical upstream facts (config
//!   format/paths, servers key, entry shapes), transcribed from the magpie and
//!   mcporter references. Owns every field except the ones below.
//! - `satellite/plugins/overlays/<id>.toml` — local metadata and detection
//!   policy (`plugin.label/description/plugin_version/icon`,
//!   `discover.cli_commands`).
//!
//! Ownership is exclusive: a field present in both inputs is an error, so an
//! upstream refresh can never clobber local policy.
//!
//! Usage:
//!   plugins-gen [--root <repo>] [--check] [--also <mirror-clients-dir>]
//!
//! Default root is the current directory; it must contain `satellite/plugins`.
//! Without `--check` the generator writes `satellite/plugins/<id>/plugin.toml`
//! (plus the mirror dir when `--also` is given). With `--check` it only
//! compares against what is on disk and exits non-zero on any drift — this is
//! the CI lock.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use toml::{Table, Value};

/// Fields agents.toml may set at the client level.
const UP_KEYS: &[&str] = &[
    "format",
    "servers_key",
    "supported_fields",
    "command_shape",
    "env_key",
    "reject_disabled",
    "type_map",
    "gateway_entry",
    "discover",
];
/// Fields agents.toml may set under [discover] (per-OS overrides included).
const UP_DISCOVER_KEYS: &[&str] = &[
    "config_paths",
    "config_paths_macos",
    "config_paths_linux",
    "config_paths_windows",
    "config_dirs",
    "config_dirs_macos",
    "config_dirs_linux",
    "config_dirs_windows",
];
/// Tables an overlay may contain.
const OV_KEYS: &[&str] = &["plugin", "discover"];
/// Fields an overlay may set under [plugin]; everything else is generator-set.
const OV_PLUGIN_KEYS: &[&str] = &["label", "description", "plugin_version", "icon"];

fn main() -> ExitCode {
    let mut root = PathBuf::from(".");
    let mut also: Option<PathBuf> = None;
    let mut check = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--root" => match args.next() {
                Some(v) => root = PathBuf::from(v),
                None => return fail("--root needs a value"),
            },
            "--also" => match args.next() {
                Some(v) => also = Some(PathBuf::from(v)),
                None => return fail("--also needs a value"),
            },
            "--check" => check = true,
            other => return fail(&format!("unknown argument {other}")),
        }
    }

    match run(&root, also.as_deref(), check) {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(&e),
    }
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("error: {msg}");
    ExitCode::FAILURE
}

fn run(root: &Path, also: Option<&Path>, check: bool) -> Result<String, String> {
    let plugins = root.join("satellite").join("plugins");
    let agents: Table = parse(&fs::read_to_string(plugins.join("agents.toml"))
        .map_err(|e| format!("read agents.toml: {e}"))?, "agents.toml")?;

    let overlays_dir = plugins.join("overlays");
    let mut overlays: Vec<(String, Table)> = Vec::new();
    for entry in fs::read_dir(&overlays_dir).map_err(|e| format!("read overlays/: {e}"))? {
        let entry = entry.map_err(|e| format!("read overlays/: {e}"))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".toml") {
            continue;
        }
        let id = name.trim_end_matches(".toml").to_string();
        if !agents.contains_key(&id) {
            return Err(format!("overlay {name}: no matching client in agents.toml"));
        }
        let t: Table = parse(&fs::read_to_string(entry.path())
            .map_err(|e| format!("read overlays/{name}: {e}"))?, &format!("overlays/{name}"))?;
        overlays.push((id, t));
    }

    // Every client needs an overlay, and every manifest dir must be covered.
    for id in agents.keys() {
        if !overlays.iter().any(|(o, _)| o == id) {
            return Err(format!("client {id}: missing overlays/{id}.toml"));
        }
    }
    for entry in fs::read_dir(&plugins).map_err(|e| format!("read plugins/: {e}"))? {
        let entry = entry.map_err(|e| format!("read plugins/: {e}"))?;
        if !entry.path().join("plugin.toml").exists() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        if !agents.contains_key(&id) {
            return Err(format!("plugins/{id}/plugin.toml exists but {id} is not in agents.toml"));
        }
    }

    let mut wrote = 0usize;
    let mut drifted = Vec::new();
    for (id, up) in agents.iter() {
        let up = up.as_table().ok_or_else(|| format!("client {id}: not a table"))?;
        let ov = &overlays.iter().find(|(o, _)| o == id).unwrap().1;
        validate_ownership(id, up, ov)?;
        let manifest = emit(id, up, ov)?;

        let target = plugins.join(id).join("plugin.toml");
        sync(&target, &manifest, check, &mut wrote, &mut drifted)?;
        if let Some(mirror) = also {
            sync(&mirror.join(id).join("plugin.toml"), &manifest, check, &mut wrote, &mut drifted)?;
        }
    }

    if !drifted.is_empty() {
        return Err(format!(
            "{} drifted from agents.toml + overlays; regenerate (drop --check)",
            drifted.join(", ")
        ));
    }
    if check {
        Ok(format!("check ok: {} clients in sync", agents.len()))
    } else {
        Ok(format!("generated {} clients ({} file writes)", agents.len(), wrote))
    }
}

fn sync(target: &Path, manifest: &str, check: bool, wrote: &mut usize, drifted: &mut Vec<String>) -> Result<(), String> {
    let current = fs::read_to_string(target).unwrap_or_default();
    if current == manifest {
        return Ok(());
    }
    if check {
        let label = target.display().to_string();
        drifted.push(label);
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    fs::write(target, manifest).map_err(|e| format!("write {}: {e}", target.display()))?;
    *wrote += 1;
    Ok(())
}

fn parse(text: &str, label: &str) -> Result<Table, String> {
    toml::from_str(text).map_err(|e| format!("parse {label}: {e}"))
}

fn validate_ownership(id: &str, up: &Table, ov: &Table) -> Result<(), String> {
    for k in up.keys() {
        if !UP_KEYS.contains(&k.as_str()) {
            return Err(format!("client {id}: agents.toml field '{k}' is not a known upstream field"));
        }
        if k == "discover" {
            let d = up["discover"].as_table().ok_or("discover must be a table")?;
            for dk in d.keys() {
                if !UP_DISCOVER_KEYS.contains(&dk.as_str()) {
                    return Err(format!(
                        "client {id}: agents.toml discover field '{dk}' is not upstream-owned (cli_commands lives in the overlay)"
                    ));
                }
            }
        }
    }
    for k in ov.keys() {
        if !OV_KEYS.contains(&k.as_str()) {
            return Err(format!("client {id}: overlay field '{k}' is not local-owned (upstream facts live in agents.toml)"));
        }
    }
    if let Some(p) = ov.get("plugin") {
        let p = p.as_table().ok_or("overlay [plugin] must be a table")?;
        for k in p.keys() {
            if !OV_PLUGIN_KEYS.contains(&k.as_str()) {
                return Err(format!("client {id}: overlay plugin field '{k}' is generator-set (id/spec_version) or upstream-owned"));
            }
        }
    }
    if let Some(d) = ov.get("discover") {
        let d = d.as_table().ok_or("overlay [discover] must be a table")?;
        for k in d.keys() {
            if k != "cli_commands" {
                return Err(format!("client {id}: overlay discover field '{k}' is upstream-owned (config paths live in agents.toml)"));
            }
        }
    }
    Ok(())
}

fn section(header: &str, lines: Vec<String>) -> String {
    let mut out = String::from(header);
    out.push('\n');
    out.push_str(&lines.join("\n"));
    out
}

fn emit(id: &str, up: &Table, ov: &Table) -> Result<String, String> {
    let plugin = ov.get("plugin")
        .ok_or_else(|| format!("client {id}: overlay missing [plugin]"))?
        .as_table()
        .ok_or_else(|| format!("client {id}: overlay [plugin] not a table"))?;
    let mut p = vec![
        format!("id = {}", esc(id)),
        format!("label = {}", esc(&str_of(plugin.get("label"), id, "plugin.label")?)),
        "spec_version = 1".to_string(),
        format!("plugin_version = {}", esc(&str_of(plugin.get("plugin_version"), id, "plugin.plugin_version")?)),
    ];
    if let Some(d) = plugin.get("description") {
        p.push(format!("description = {}", esc(&str_of(Some(d), id, "plugin.description")?)));
    }
    if let Some(i) = plugin.get("icon") {
        p.push(format!("icon = {}", esc(&str_of(Some(i), id, "plugin.icon")?)));
    }

    let mut c = vec![
        format!("format = {}", esc(&str_of(up.get("format"), id, "format")?)),
        format!("servers_key = {}", esc(&str_of(up.get("servers_key"), id, "servers_key")?)),
        format!(
            "supported_fields = {}",
            inline_arr(&arr_of(up.get("supported_fields"), id, "supported_fields")?)
        ),
    ];
    if let Some(v) = up.get("command_shape") {
        c.push(format!("command_shape = {}", esc(&str_of(Some(v), id, "command_shape")?)));
    }
    if let Some(v) = up.get("env_key") {
        c.push(format!("env_key = {}", esc(&str_of(Some(v), id, "env_key")?)));
    }
    if let Some(v) = up.get("reject_disabled") {
        c.push(format!("reject_disabled = {}", bool_of(Some(v), id, "reject_disabled")?));
    }

    let mut sections = vec![section("[plugin]", p), section("[config]", c)];

    if let Some(tm) = up.get("type_map") {
        let t = tm.as_table().ok_or_else(|| format!("client {id}: type_map not a table"))?;
        let lines = t
            .iter()
            .map(|(k, v)| {
                Ok(format!(
                    "{} = {}",
                    toml_key(k),
                    esc(&str_of(Some(v), id, "type_map value")?)
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        sections.push(section("[config.type_map]", lines));
    }

    if let Some(gw) = up.get("gateway_entry") {
        let t = gw.as_table().ok_or_else(|| format!("client {id}: gateway_entry not a table"))?;
        let mut g = Vec::new();
        if let Some(v) = t.get("url_key") {
            g.push(format!("url_key = {}", esc(&str_of(Some(v), id, "gateway_entry.url_key")?)));
        }
        if let Some(v) = t.get("extra") {
            g.push(format!("extra = {}", inline_val(v, id)?));
        }
        if let Some(v) = t.get("supports_remote") {
            g.push(format!("supports_remote = {}", bool_of(Some(v), id, "gateway_entry.supports_remote")?));
        }
        if !g.is_empty() {
            sections.push(section("[gateway_entry]", g));
        }
    }

    let disc_up = up.get("discover")
        .ok_or_else(|| format!("client {id}: agents.toml missing [discover]"))?
        .as_table()
        .ok_or_else(|| format!("client {id}: [discover] not a table"))?;
    let disc_ov = ov.get("discover")
        .ok_or_else(|| format!("client {id}: overlay missing [discover]"))?
        .as_table()
        .ok_or_else(|| format!("client {id}: overlay [discover] not a table"))?;
    let mut d = Vec::new();
    for k in ["config_paths", "config_paths_macos", "config_paths_linux", "config_paths_windows"] {
        if let Some(v) = disc_up.get(k) {
            d.push(format!("{k} = {}", inline_arr(&arr_of(Some(v), id, k)?)));
        }
    }
    for k in ["config_dirs", "config_dirs_macos", "config_dirs_linux", "config_dirs_windows"] {
        if let Some(v) = disc_up.get(k) {
            d.push(format!("{k} = {}", inline_arr(&arr_of(Some(v), id, k)?)));
        }
    }
    d.push(format!(
        "cli_commands = {}",
        inline_arr(&arr_of(disc_ov.get("cli_commands"), id, "discover.cli_commands")?)
    ));
    sections.push(section("[discover]", d));

    Ok(sections.join("\n\n") + "\n")
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn toml_key(k: &str) -> String {
    // Match the hand-written manifests' style: bare keys are alphanumeric or
    // underscore only, anything else (e.g. "streamable-http") gets quoted.
    let bare = !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if bare {
        k.to_string()
    } else {
        esc(k)
    }
}

fn inline_arr(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| esc(s)).collect::<Vec<_>>().join(", "))
}

fn inline_val(v: &Value, id: &str) -> Result<String, String> {
    match v {
        Value::String(s) => Ok(esc(s)),
        Value::Boolean(b) => Ok(b.to_string()),
        Value::Integer(i) => Ok(i.to_string()),
        Value::Table(t) => {
            let parts = t
                .iter()
                .map(|(k, val)| {
                    let rendered = match val {
                        Value::String(s) => esc(s),
                        Value::Boolean(b) => b.to_string(),
                        Value::Integer(i) => i.to_string(),
                        _ => return Err(format!("client {id}: gateway_entry.extra must be flat scalars")),
                    };
                    Ok(format!("{} = {}", toml_key(k), rendered))
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(format!("{{ {} }}", parts.join(", ")))
        }
        _ => Err(format!("client {id}: gateway_entry.extra unsupported value")),
    }
}

fn str_of(v: Option<&Value>, id: &str, field: &str) -> Result<String, String> {
    v.and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| format!("client {id}: {field} must be a string"))
}

fn arr_of(v: Option<&Value>, id: &str, field: &str) -> Result<Vec<String>, String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|i| {
                    i.as_str().map(|s| s.to_string())
                        .ok_or_else(|| format!("client {id}: {field} must be an array of strings"))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .ok_or_else(|| format!("client {id}: {field} must be an array of strings"))
}

fn bool_of(v: Option<&Value>, id: &str, field: &str) -> Result<bool, String> {
    v.and_then(Value::as_bool)
        .ok_or_else(|| format!("client {id}: {field} must be a boolean"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(text: &str) -> Table {
        toml::from_str(text).expect("test toml")
    }

    /// claude shape: [gateway_entry] with a single-key inline extra table.
    #[test]
    fn claude_golden() {
        let up = t(
            r#"
format = "json"
servers_key = "mcpServers"
supported_fields = ["command", "args", "env", "url", "headers"]

[gateway_entry]
url_key = "url"
extra = { type = "http" }

[discover]
config_paths = ["~/.claude.json"]
config_dirs = ["~/.claude"]
"#,
        );
        let ov = t(
            r#"
[plugin]
label = "Claude Code"
plugin_version = "1.0.0"

[discover]
cli_commands = ["claude"]
"#,
        );
        let expected = "[plugin]\nid = \"claude\"\nlabel = \"Claude Code\"\nspec_version = 1\nplugin_version = \"1.0.0\"\n\n[config]\nformat = \"json\"\nservers_key = \"mcpServers\"\nsupported_fields = [\"command\", \"args\", \"env\", \"url\", \"headers\"]\n\n[gateway_entry]\nurl_key = \"url\"\nextra = { type = \"http\" }\n\n[discover]\nconfig_paths = [\"~/.claude.json\"]\nconfig_dirs = [\"~/.claude\"]\ncli_commands = [\"claude\"]\n";
        assert_eq!(emit("claude", &up, &ov).unwrap(), expected);
    }

    /// opencode shape: type_map, command_shape/env_key/reject_disabled, and a
    /// multi-key inline extra table whose key order must survive.
    #[test]
    fn opencode_golden() {
        let up = t(
            r#"
format = "json"
servers_key = "mcp"
supported_fields = ["type", "command", "url", "headers", "enabled", "environment"]
command_shape = "array"
env_key = "environment"
reject_disabled = true

[type_map]
local = "command"
remote = "url"

[gateway_entry]
url_key = "url"
extra = { type = "remote", enabled = true }

[discover]
config_paths = ["~/.config/opencode/opencode.json", "~/.opencode.json"]
config_dirs = ["~/.config/opencode"]
"#,
        );
        let ov = t(
            r#"
[plugin]
label = "OpenCode"
plugin_version = "1.0.0"

[discover]
cli_commands = ["opencode"]
"#,
        );
        let out = emit("opencode", &up, &ov).unwrap();
        assert!(out.contains("command_shape = \"array\"\nenv_key = \"environment\"\nreject_disabled = true\n"));
        assert!(out.contains("extra = { type = \"remote\", enabled = true }\n"));
        assert!(out.contains("\"streamable-http\"") == false);
        assert!(out.ends_with("cli_commands = [\"opencode\"]\n"));
    }

    /// Overlapping ownership is rejected: cli_commands belongs to the overlay.
    #[test]
    fn ownership_conflict_rejected() {
        let up = t("[discover]\nconfig_paths = [\"x\"]\ncli_commands = [\"nope\"]\n");
        let ov = t("[plugin]\nlabel = \"X\"\nplugin_version = \"1.0.0\"\n[discover]\ncli_commands = [\"x\"]\n");
        assert!(validate_ownership("x", &up, &ov).is_err());
    }
}
