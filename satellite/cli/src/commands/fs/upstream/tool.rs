// Vendored from openai/mcpfs (Apache-2.0), vfs/src/tool.rs. See UPSTREAM.md.
// Local changes: crate-local error type instead of anyhow; the helper entry
// point is `fs invoke` (tool.sh); the bash-driven tests run on Unix only;
// `advertised`, `hints` and `default_stdin` let `fs invoke` and the Windows
// entry work from the option table and the default input of `tool.sh`;
// `input_from` reads the bytes of a pipeline from the entry's envelope; and
// `powershell` is the Windows entry.
mod help;
pub(crate) mod powershell;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::Path;

use serde_json::{Map, Value};

use super::{bail, ensure, Result, MAX_TOOL_INPUT};

// Use literal shell words for paths and case patterns, including quotes.
pub(crate) fn shell_word(script: &mut Vec<u8>, bytes: &[u8]) {
    script.push(b'\'');
    for &byte in bytes {
        if byte == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(byte);
        }
    }
    script.push(b'\'');
}

const HELP_LIMIT: usize = 64 * 1024;
const OPTION_LIMIT: usize = 64 * 1024;

/// Return the encoded shell-word length when it fits in the supplied space.
pub(crate) fn quoted_len(bytes: &[u8], limit: usize) -> Option<usize> {
    if bytes.len() > limit {
        return None;
    }
    let size = 2 + bytes.len() + 3 * bytes.iter().filter(|&&b| b == b'\'').count();
    (size <= limit).then_some(size)
}

fn option_table(fields: &BTreeMap<&str, String>, fallback: &str, limit: usize) -> Option<Vec<u8>> {
    let mut table = Vec::new();
    for (&key, hint) in fields {
        if !is_option_name(key) || hint == fallback {
            continue;
        }
        let remaining = limit - table.len();
        let size = quoted_len(key.as_bytes(), remaining)?
            + b") value_type=".len()
            + quoted_len(hint.as_bytes(), remaining)?
            + b" ;;\n".len();
        if size > remaining {
            return None;
        }
        shell_word(&mut table, key.as_bytes());
        table.extend_from_slice(b") value_type=");
        shell_word(&mut table, hint.as_bytes());
        table.extend_from_slice(b" ;;\n");
    }
    let remaining = limit - table.len();
    if b"*) value_type=".len() + quoted_len(fallback.as_bytes(), remaining)? + b" ;;\n".len()
        > remaining
    {
        return None;
    }
    table.extend_from_slice(b"*) value_type=");
    shell_word(&mut table, fallback.as_bytes());
    table.extend_from_slice(b" ;;\n");
    Some(table)
}

/// Bash entry of one tool: readable help header above the argument logic.
pub(crate) fn script(executable: &Path, name: &str, desc: &Value) -> Vec<u8> {
    script_with_limits(executable, name, desc, HELP_LIMIT, OPTION_LIMIT)
}

fn script_with_limits(
    executable: &Path,
    name: &str,
    desc: &Value,
    help_limit: usize,
    option_limit: usize,
) -> Vec<u8> {
    let input = &desc["inputSchema"];
    let default_empty = help::defaults_to_empty_object(input);
    let options = advertised(input, option_limit);
    let table = options
        .as_ref()
        .and_then(|options| option_table(&options.fields, &options.fallback, option_limit));
    let mut out = b"#!/bin/bash\n".to_vec();
    help::write_header(
        &mut out,
        name,
        desc,
        default_empty,
        options.as_ref().filter(|_| table.is_some()),
        help_limit,
    );
    out.extend_from_slice(b"\n# --- Executable logic ---\ndriver=");
    shell_word(&mut out, executable.as_os_str().as_encoded_bytes());
    out.extend_from_slice(if default_empty {
        b"\ndefault_stdin=--stdin-or-empty"
    } else {
        b"\ndefault_stdin=-"
    });
    out.extend_from_slice(b"\nset_value_type() {\n  case \"$1\" in\n");
    out.extend_from_slice(
        table
            .as_deref()
            .unwrap_or(b"*) value_type='json-only' ;;\n"),
    );
    out.extend_from_slice(b"  esac\n}\n");
    out.extend_from_slice(include_bytes!("tool.sh"));
    out
}

/// The named options whose help and option table are written: none when the
/// table of them does not fit, so help cannot advertise what the entry rejects.
fn advertised<'a>(input: &'a Value, limit: usize) -> Option<help::Options<'a>> {
    help::option_types(input, limit)
        .filter(|options| option_table(&options.fields, &options.fallback, limit).is_some())
}

/// The type every named option of an entry is read as, and the type of a name
/// the table does not list: the table `tool.sh` matches names against.
#[derive(Debug, Default)]
pub(crate) struct Hints<'a> {
    pub fields: BTreeMap<&'a str, String>,
    pub fallback: String,
}

/// `hints` (mcpstore): the option table of an entry for whoever separates its
/// arguments in Rust, as `tool.sh` does in Bash.
pub(crate) fn hints(desc: &Value) -> Hints<'_> {
    advertised(&desc["inputSchema"], OPTION_LIMIT).map_or(
        Hints {
            fields: BTreeMap::new(),
            fallback: "json-only".into(),
        },
        |options| Hints {
            fields: options.fields,
            fallback: options.fallback,
        },
    )
}

/// What an entry with no arguments reads (mcpstore): the `default_stdin` line
/// of `tool.sh`.
pub(crate) fn default_stdin(desc: &Value) -> &'static str {
    if help::defaults_to_empty_object(&desc["inputSchema"]) {
        "--stdin-or-empty"
    } else {
        "-"
    }
}

fn is_option_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

// Decode each value separately so even quotes, newlines and commas are always data.
fn option_value(name: &str, hint: &str, text: &str) -> Result<Value> {
    ensure!(hint != "forbidden", "unknown option --{name}");
    if hint == "string" {
        return Ok(Value::String(text.into()));
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        let kind = help::json_type(&value);
        if hint == "auto"
            || hint.split('|').any(|allowed| {
                allowed == kind
                    || (allowed == "number" && value.is_number())
                    || (allowed == "integer" && value.as_f64().is_some_and(|n| n.fract() == 0.0))
            })
        {
            return Ok(value);
        }
    }
    if hint == "auto" || hint.split('|').any(|kind| kind == "string") {
        return Ok(Value::String(text.into()));
    }
    bail!(
        "--{name} expects a JSON value of type {}",
        hint.replace('|', " or ")
    )
}

fn named_input(fields: &[OsString]) -> Result<Vec<u8>> {
    let (fields, remainder) = fields.as_chunks::<3>();
    ensure!(
        remainder.is_empty() && !fields.is_empty(),
        "invalid named arguments"
    );
    let mut object = Map::new();
    for [name, hint, value] in fields {
        let name = name.to_str().ok_or("option name must be UTF-8")?;
        let hint = hint.to_str().ok_or("invalid option type")?;
        let value = value.to_str().ok_or("option value must be UTF-8")?;
        ensure!(!object.contains_key(name), "duplicate option --{name}");
        object.insert(name.into(), option_value(name, hint, value)?);
    }
    Ok(serde_json::to_vec(&object)?)
}

/// Decode the arguments the tool script separated: nothing, `--fields NAME TYPE
/// VALUE...`, one JSON object, `-` or `--stdin-or-empty`.
pub fn input(args: &[OsString]) -> Result<Vec<u8>> {
    input_from(args, &mut io::stdin().lock())
}

/// `input`, with the bytes an entry read from the pipeline into it supplied by
/// the caller: they reach the driver in the entry's envelope (mcpstore).
pub fn input_from(args: &[OsString], piped: &mut impl Read) -> Result<Vec<u8>> {
    if args.is_empty() {
        return Ok(b"{}".to_vec());
    }
    if args.first().is_some_and(|mode| mode == "--fields") {
        let bytes = named_input(&args[1..])?;
        ensure!(bytes.len() <= MAX_TOOL_INPUT, "tool arguments exceed 8 MiB");
        return Ok(bytes);
    }
    let default_empty = matches!(args, [arg] if arg == "--stdin-or-empty");
    let stdin = default_empty || matches!(args, [arg] if arg == "-");
    let bytes = if stdin {
        let mut bytes = Vec::new();
        (&mut *piped)
            .take(MAX_TOOL_INPUT as u64 + 1)
            .read_to_end(&mut bytes)?;
        bytes
    } else {
        let [arg] = args else {
            bail!("expected one JSON object or - for stdin")
        };
        arg.as_encoded_bytes().to_vec()
    };
    ensure!(bytes.len() <= MAX_TOOL_INPUT, "tool arguments exceed 8 MiB");
    if default_empty && bytes.is_empty() {
        return Ok(b"{}".to_vec());
    }
    if stdin && bytes.iter().all(u8::is_ascii_whitespace) {
        bail!("expected a JSON object on stdin; use {{}} for a call with no arguments");
    }
    let error = if stdin {
        "expected a JSON object on stdin"
    } else {
        "expected a JSON object"
    };
    serde_json::from_slice::<Map<String, Value>>(&bytes)
        .map_err(|cause| format!("{error}: {cause}"))?;
    Ok(bytes)
}

#[cfg(all(test, unix))]
mod tests;
