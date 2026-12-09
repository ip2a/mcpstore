// Vendored from openai/mcpfs (Apache-2.0), vfs/src/tool/help.rs. See UPSTREAM.md.
// Local change: the import path of the vendored tree module.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write};

use serde_json::Value;

use crate::commands::fs::upstream::tree::component;

pub(super) fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

// Count visits and string/collection work across the whole tool, including repeated
// references. The per-hint recursion limit still handles recursive references.
struct Work(Option<usize>);

impl Work {
    fn charge(&mut self, amount: usize) -> Option<()> {
        self.0 = self.0?.checked_sub(amount);
        self.0.map(|_| ())
    }
}

// A hint controls CLI conversion only. The server still validates the full JSON Schema.
fn type_hint(schema: &Value, root: &Value, work: &mut Work) -> Option<String> {
    // Local references can be recursive or shared across many branches.
    infer(schema, root, &mut 64, work)
}

fn declared_type(value: &Value) -> Option<String> {
    match value.as_str()? {
        kind @ ("array" | "boolean" | "integer" | "null" | "number" | "object" | "string") => {
            Some(kind.to_owned())
        }
        _ => None,
    }
}

fn infer(schema: &Value, root: &Value, budget: &mut usize, work: &mut Work) -> Option<String> {
    work.charge(1)?;
    *budget = budget.checked_sub(1)?;
    let direct = infer_direct(schema, root, budget, work);
    let conjuncts = schema["allOf"].as_array().map_or(&[][..], Vec::as_slice);
    work.charge(conjuncts.len())?;
    agreed_type(
        direct.into_iter().chain(
            conjuncts
                .iter()
                .filter_map(|s| infer(s, root, budget, work)),
        ),
    )
}

fn infer_direct(
    schema: &Value,
    root: &Value,
    budget: &mut usize,
    work: &mut Work,
) -> Option<String> {
    let types: BTreeSet<String> = match &schema["type"] {
        kind @ Value::String(_) => return declared_type(kind),
        Value::Array(types) => {
            work.charge(types.len())?;
            types.iter().map(declared_type).collect::<Option<_>>()?
        }
        _ => {
            if let Some(pointer) = schema["$ref"].as_str().and_then(|s| s.strip_prefix('#')) {
                work.charge(pointer.len())?;
                return infer(root.pointer(pointer)?, root, budget, work);
            }
            if let Some(choices) = schema["oneOf"]
                .as_array()
                .or_else(|| schema["anyOf"].as_array())
            {
                work.charge(choices.len())?;
                let mut types = BTreeSet::new();
                for choice in choices {
                    let hint = infer(choice, root, budget, work)?;
                    types.extend(hint.split('|').map(str::to_owned));
                }
                types
            } else if let Some(choices) = schema["enum"].as_array() {
                work.charge(choices.len())?;
                choices.iter().map(|v| json_type(v).to_owned()).collect()
            } else {
                return schema.get("const").map(|v| json_type(v).to_owned());
            }
        }
    };
    (!types.is_empty()).then(|| types.into_iter().collect::<Vec<_>>().join("|"))
}

fn agreed_type(mut hints: impl Iterator<Item = String>) -> Option<String> {
    let first = hints.next()?;
    hints.all(|hint| hint == first).then_some(first)
}

// Constraints in an allOf apply unconditionally. Leave alternatives, references
// at the object level, and pattern matching to the server.
fn clauses<'a>(schema: &'a Value, work: &mut Work) -> Option<Vec<&'a Value>> {
    let mut clauses = vec![schema];
    let mut index = 0;
    while let Some(schema) = clauses.get(index) {
        if let Some(children) = schema["allOf"].as_array() {
            work.charge(children.len())?;
            clauses.extend(children);
        }
        index += 1;
    }
    Some(clauses)
}

fn properties<'a>(
    clauses: &[&'a Value],
    work: &mut Work,
) -> Option<BTreeMap<&'a str, Vec<&'a Value>>> {
    let mut fields = BTreeMap::<_, Vec<_>>::new();
    for clause in clauses {
        if let Some(properties) = clause["properties"].as_object() {
            for (name, field) in properties {
                work.charge(1 + name.len())?;
                fields.entry(name.as_str()).or_default().push(field);
            }
        }
    }
    Some(fields)
}

fn is_composed(schema: &Value) -> bool {
    [
        "$ref",
        "$dynamicRef",
        "$recursiveRef",
        "allOf",
        "anyOf",
        "oneOf",
        "if",
        "not",
        "dependencies",
        "dependentSchemas",
        "dependentRequired",
        "unevaluatedProperties",
    ]
    .iter()
    .any(|key| schema.get(key).is_some())
        || schema["patternProperties"]
            .as_object()
            .is_some_and(|patterns| !patterns.is_empty())
}

fn option_type(specs: &[&Value], root: &Value, composed: bool, work: &mut Work) -> String {
    agreed_type(specs.iter().filter_map(|spec| type_hint(spec, root, work))).unwrap_or_else(|| {
        if composed || specs.iter().any(|spec| is_composed(spec)) {
            "json-only".into()
        } else {
            "auto".into()
        }
    })
}

pub(super) struct Options<'a> {
    pub(super) fields: BTreeMap<&'a str, String>,
    pub(super) fallback: String,
}

pub(super) fn option_types(schema: &Value, limit: usize) -> Option<Options<'_>> {
    let mut work = Work(Some(limit));
    let composed = is_composed(schema);
    let mut fields = BTreeMap::new();
    for (name, specs) in properties(&clauses(schema, &mut work)?, &mut work)? {
        let hint = option_type(&specs, schema, composed, &mut work);
        work.0?;
        fields.insert(name, hint);
    }
    let extra = &schema["additionalProperties"];
    let fallback = if composed {
        "json-only".into()
    } else if extra == false {
        "forbidden".into()
    } else {
        option_type(&[extra], schema, false, &mut work)
    };
    work.0.map(|_| Options { fields, fallback })
}

// Fixed help is also used when the option table is omitted, so detailed help
// cannot advertise named options the script will reject.
const SHORT_HEADER: &[u8] = b"# USAGE\n#   Pass a JSON object as an argument or pipe it on stdin.\n#   Use --pretty to indent JSON output.\n#\n# Detailed help omitted because the tool metadata exceeds the display or option limit.\n";

// Charge each node, key and string before sorting properties or formatting JSON.
fn fits_help_budget(value: &Value, remaining: &mut usize, depth: usize) -> bool {
    if depth > 128 || *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    match value {
        Value::Object(fields) => fields.iter().all(|(key, field)| {
            take_bytes(remaining, key.len()) && fits_help_budget(field, remaining, depth + 1)
        }),
        Value::Array(items) => items
            .iter()
            .all(|item| fits_help_budget(item, remaining, depth + 1)),
        Value::String(text) => take_bytes(remaining, text.len()),
        _ => true,
    }
}

fn take_bytes(remaining: &mut usize, count: usize) -> bool {
    if count > *remaining {
        return false;
    }
    *remaining -= count;
    true
}

// Write shell comments directly and count their prefixes and newlines against the cap.
struct HelpPage<'a> {
    bytes: &'a mut Vec<u8>,
    limit: usize,
    line_start: bool,
}

impl Write for HelpPage<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for part in text.split_inclusive('\n') {
            let prefix: &[u8] = match (self.line_start, part) {
                (false, _) => b"",
                (true, "\n") => b"#",
                (true, _) => b"# ",
            };
            if prefix.len() + part.len() > self.limit - self.bytes.len() {
                return Err(fmt::Error);
            }
            self.bytes.extend_from_slice(prefix);
            self.bytes.extend_from_slice(part.as_bytes());
            self.line_start = part.ends_with('\n');
        }
        Ok(())
    }
}

fn visible(text: &str) -> String {
    let mut result = String::new();
    for c in text.chars() {
        if c.is_control() {
            write!(result, "\\u{:04x}", c as u32).unwrap();
        } else {
            result.push(c);
        }
    }
    result
}

fn line(out: &mut HelpPage, indent: usize, text: &str) -> fmt::Result {
    for part in text.split('\n') {
        writeln!(out, "{:indent$}{}", "", visible(part))?;
    }
    Ok(())
}

fn sorted_fields(v: &Value) -> Vec<(&String, &Value)> {
    let mut fields: Vec<_> = v.as_object().into_iter().flatten().collect();
    fields.sort_unstable_by(|a, b| a.0.cmp(b.0));
    fields
}

// Only infer a bare call for a plain argument object. A schema with no properties
// can still require input through required, minProperties, a reference or a composition.
pub(super) fn defaults_to_empty_object(input: &Value) -> bool {
    input["type"] == "object"
        && input.as_object().is_some_and(|schema| {
            schema.iter().all(|(key, value)| match key.as_str() {
                "type" | "$schema" | "$id" | "$comment" | "$defs" | "definitions" | "title"
                | "description" | "default" | "examples" | "deprecated" | "readOnly"
                | "writeOnly" => true,
                "properties" | "patternProperties" => {
                    value.as_object().is_some_and(|p| p.is_empty())
                }
                "required" => value.as_array().is_some_and(Vec::is_empty),
                "additionalProperties" => value.is_boolean(),
                _ => false,
            })
        })
}

// Render annotations, constraints and schema keywords not given a special layout below.
fn detail(out: &mut HelpPage, indent: usize, key: &str, v: &Value) -> fmt::Result {
    match v {
        Value::Object(_) => {
            line(out, indent, key)?;
            for (name, value) in sorted_fields(v) {
                detail(out, indent + 2, &visible(name), value)?;
            }
        }
        Value::Array(values) if values.iter().any(|v| v.is_array() || v.is_object()) => {
            line(out, indent, key)?;
            for value in values {
                detail(out, indent + 2, "-", value)?;
            }
        }
        Value::Array(values) => {
            write!(out, "{:indent$}{key}  ", "")?;
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    out.write_str(", ")?;
                }
                out.write_str(&visible(&value.to_string()))?;
            }
            out.write_char('\n')?;
        }
        _ => line(out, indent, &format!("{key}  {v}"))?,
    }
    Ok(())
}

fn schema(
    out: &mut HelpPage,
    indent: usize,
    label: &str,
    value: &Value,
    root: &Value,
    flags: bool,
    work: &mut Work,
) -> fmt::Result {
    work.charge(1).ok_or(fmt::Error)?;
    // Top-level input properties are the tool's arguments. Nested objects and
    // the result schema describe actual values and retain their type heading.
    let indent = if flags && value["type"] == "object" {
        indent
    } else {
        let kind = match value.as_bool() {
            Some(false) => "no values".into(),
            Some(true) => "any type".into(),
            None => type_hint(value, root, work)
                .unwrap_or_else(|| "type unspecified".into())
                .replace('|', " or "),
        };
        line(out, indent, &format!("{label}{kind}"))?;
        indent + 2
    };
    if let Some(description) = value["description"].as_str() {
        line(out, indent, description)?;
    }
    work.0.ok_or(fmt::Error)?;
    let clauses = clauses(value, work).ok_or(fmt::Error)?;
    let properties = properties(&clauses, work).ok_or(fmt::Error)?;
    let required: BTreeSet<_> = clauses
        .iter()
        .flat_map(|schema| schema["required"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    let composed = is_composed(value);
    for (name, specs) in &properties {
        let option_type = option_type(specs, root, composed, work);
        work.0.ok_or(fmt::Error)?;
        let named = flags && option_type != "json-only" && super::is_option_name(name);
        let prefix = match *name {
            "help" | "pretty" if named => "-- --",
            _ if named => "--",
            _ => "",
        };
        let status = if required.contains(name) {
            " (required)"
        } else if composed {
            ""
        } else {
            " (optional)"
        };
        let field = specs
            .iter()
            .find(|spec| type_hint(spec, root, work).as_deref() == Some(&option_type))
            .unwrap_or(&specs[0]);
        let label = format!("{prefix}{}{status}  ", visible(name));
        schema(out, indent, &label, field, root, false, work)?;
    }
    for (key, v) in sorted_fields(value) {
        match key.as_str() {
            "type" | "properties" | "description" | "$schema" => {}
            "required" if required.iter().all(|name| properties.contains_key(name)) => {}
            "additionalProperties" if flags && v.is_boolean() => {
                line(
                    out,
                    indent,
                    if v == true {
                        "The schema allows additional properties."
                    } else {
                        "The schema forbids additional properties."
                    },
                )?;
            }
            "items" if v.is_object() || v.is_boolean() => {
                schema(out, indent, "items  ", v, root, false, work)?
            }
            _ => detail(out, indent, &visible(key), v)?,
        }
    }
    Ok(())
}

pub(super) fn write_header(
    bytes: &mut Vec<u8>,
    name: &str,
    desc: &Value,
    default_empty: bool,
    options: Option<&Options<'_>>,
    limit: usize,
) {
    let start = bytes.len();
    let description = desc["description"]
        .as_str()
        .unwrap_or("No description supplied.");
    let mut remaining = limit;
    if let Some(options) = options {
        if take_bytes(&mut remaining, name.len())
            && take_bytes(&mut remaining, description.len())
            && fits_help_budget(&desc["inputSchema"], &mut remaining, 0)
            && fits_help_budget(&desc["outputSchema"], &mut remaining, 0)
        {
            let mut page = HelpPage {
                bytes,
                limit,
                line_start: true,
            };
            if render(
                &mut page,
                name,
                description,
                desc,
                default_empty,
                &options.fields,
                &options.fallback,
            )
            .is_ok()
            {
                return;
            }
            bytes.truncate(start);
        }
    }
    debug_assert!(start + SHORT_HEADER.len() <= limit);
    bytes.extend_from_slice(SHORT_HEADER);
}

fn render(
    out: &mut HelpPage,
    name: &str,
    description: &str,
    desc: &Value,
    default_empty: bool,
    fields: &BTreeMap<&str, String>,
    fallback: &str,
) -> fmt::Result {
    let mut work = Work(Some(out.limit));
    let command = component(name);
    let input = &desc["inputSchema"];
    let has_named_options = !matches!(fallback, "json-only" | "forbidden")
        || fields
            .iter()
            .any(|(name, hint)| super::is_option_name(name) && hint != "json-only");
    out.write_str("NAME\n")?;
    line(out, 2, &visible(name))?;
    out.write_str("\nDESCRIPTION\n")?;
    line(out, 2, description)?;
    writeln!(out, "\nSYNOPSIS\n  {command} --help")?;
    if default_empty {
        writeln!(out, "  {command} [--pretty]")?;
    } else if has_named_options {
        writeln!(out, "  {command} [--pretty] TOOL_OPTIONS")?;
    }
    write!(
        out,
        "  {command} [--pretty] < input.json\n  {command} [--pretty] 'JSON_OBJECT'\n"
    )?;
    out.write_str("\nOPTIONS\n  --help  Show this page.\n  --pretty[=true|false]  Indent JSON output. JSON defaults to one compact line.\n  --  Pass remaining options to the tool. Use -- --pretty=VALUE or -- --help=VALUE.\n\nINPUT SCHEMA\n")?;
    if fallback == "json-only" || fields.values().any(|hint| hint == "json-only") {
        line(
            out,
            2,
            "Use a JSON object for inputs without a named option.",
        )?;
    }
    if default_empty {
        line(
            out,
            2,
            "No declared parameters. A call with no input sends {}.",
        )?;
        if input.get("additionalProperties").is_none() {
            line(out, 2, "The schema allows additional properties.")?;
        }
    }
    schema(out, 2, "", input, input, true, &mut work)?;
    out.write_str("\nOUTPUT SCHEMA\n")?;
    match desc.get("outputSchema") {
        Some(output) if !output.is_null() => schema(out, 2, "", output, output, false, &mut work)?,
        _ => line(out, 2, "No output schema supplied.")?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_preflight_counts_schema_nodes_keys_and_utf8_bytes() {
        let schema = serde_json::json!({"enum":["café"]});
        // Three nodes, four key bytes, five UTF-8 bytes in the enum value.
        assert!(fits_help_budget(&schema, &mut 12, 0));
        assert!(!fits_help_budget(&schema, &mut 11, 0));
    }
}
