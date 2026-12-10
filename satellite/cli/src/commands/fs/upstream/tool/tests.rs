// Vendored from openai/mcpfs (Apache-2.0), vfs/src/tool/tests.rs. See UPSTREAM.md.
// Local change: the captured helper argv starts with `fs invoke "$0" --entry --`.
use super::*;
use serde_json::json;
use std::io::Write;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

fn descriptor() -> Value {
    json!({
        "name": "choose",
        "description": "Pick a size.\nReturn the result.",
        "inputSchema": {
            "type":"object", "required":["count"],
            "properties":{
                "size":{"type":"string", "enum":["small","large"], "default":"small"},
                "count":{"type":"integer", "minimum":1, "description":"Number of items."},
                "help":{"type":"object","properties":{"topic":{"type":"string"}}}
            }, "additionalProperties":false
        },
        "outputSchema":{
            "type":"object", "required":["items"],
            "properties":{"items":{"type":"array","items":{"type":"object","properties":{"ok":{"type":"boolean"}}}}}
        }
    })
}

// Capture the argv that the generated script would exec. The kernel test uses the real helper.
fn shell(desc: &Value, args: &[&str]) -> Output {
    let script = script(Path::new("/a b/c'd"), desc["name"].as_str().unwrap(), desc);
    shell_script(&script, args)
}

fn shell_script(script: &[u8], args: &[&str]) -> Output {
    static NEXT_SCRIPT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "mcpfs-tool-{}-{}",
        std::process::id(),
        NEXT_SCRIPT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::File::create_new(&path)
        .unwrap()
        .write_all(script)
        .unwrap();
    let output = Command::new("/bin/bash")
        .args([
            "-c",
            "exec() { printf '%s\\0' \"$@\"; exit 0; }; script=$1; shift; source \"$script\"",
            "mounted tool",
        ])
        .arg(&path)
        .args(args)
        .env_clear()
        .env("PATH", "/no-external-commands")
        .output();
    std::fs::remove_file(path).unwrap();
    output.unwrap()
}

fn arguments(desc: &Value, args: &[&str]) -> Result<Value> {
    decoded_arguments(shell(desc, args))
}

fn decoded_arguments(output: Output) -> Result<Value> {
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let words: Vec<_> = std::str::from_utf8(&output.stdout)?
        .split_terminator('\0')
        .map(OsString::from)
        .collect();
    assert_eq!(
        &words[..6],
        ["/a b/c'd", "fs", "invoke", "mounted tool", "--entry", "--"].map(OsString::from)
    );
    Ok(serde_json::from_slice(&input(&words[6..])?)?)
}

#[test]
fn manual_formats_input_and_output_as_text() {
    let output = shell(&descriptor(), &["--help"]);
    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manual = String::from_utf8(output.stdout).unwrap();
    assert!(manual.contains("DESCRIPTION\n  Pick a size.\n  Return the result."));
    assert!(manual.contains("-- --pretty=VALUE or -- --help=VALUE"));
    assert_eq!(
        manual.split_once("INPUT SCHEMA\n").unwrap().1,
        "  --count (required)  integer
    Number of items.
    minimum  1
  -- --help (optional)  object
    topic (optional)  string
  --size (optional)  string
    default  \"small\"
    enum  \"small\", \"large\"
  The schema forbids additional properties.

OUTPUT SCHEMA
  object
    items (required)  array
      items  object
        ok (optional)  boolean
"
    );
}

#[test]
fn empty_parameters_are_distinct_from_constraints_without_named_properties() {
    for (schema, empty, expected) in [
        (
            json!({"type":"object", "properties":{}, "$schema":"https://json-schema.org/draft/2020-12/schema"}),
            true,
            "The schema allows additional properties.",
        ),
        (
            json!({"type":"object", "required":[], "additionalProperties":false}),
            true,
            "The schema forbids additional properties.",
        ),
        (
            json!({"type":"object", "minProperties":1}),
            false,
            "minProperties  1",
        ),
        (
            json!({"type":"object", "allOf":[{"required":["name"]}]}),
            false,
            "required  \"name\"",
        ),
    ] {
        let desc = json!({"name":"list", "inputSchema":schema});
        let output = shell(&desc, &["--pretty", "--help"]);
        assert!(output.status.success());
        let manual = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            manual.contains("No declared parameters."),
            empty,
            "{manual}"
        );
        assert!(manual.contains(expected), "{manual}");
    }
}

#[test]
fn script_starts_with_readable_metadata_comments() {
    let desc = descriptor();
    let source = String::from_utf8(script(Path::new("/driver"), "choose", &desc)).unwrap();
    let (header, logic) = source
        .split_once("\n\n# --- Executable logic ---\n")
        .unwrap();
    assert!(header.starts_with("#!/bin/bash\n# NAME\n#   choose\n#\n# DESCRIPTION\n"));
    assert!(header.lines().all(|line| line.starts_with('#')));
    let help = shell(&desc, &["--help"]);
    assert!(help.status.success());
    let commented_help = header
        .lines()
        .skip(1)
        .map(|line| line.strip_prefix("# ").unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        String::from_utf8(help.stdout).unwrap(),
        commented_help + "\n"
    );
    assert!(logic.starts_with("driver="));
}

#[test]
fn literal_metadata_and_missing_output() {
    let desc = json!({
        "name":"a/b", "description":"It's $(printf WRONG) \u{1b}[2J\nexit 7\nDon't expand \\\n$(printf WRONG)",
        "inputSchema":{"type":"object","properties":{"a'b*":{"type":"string"}}, "additionalProperties":false}
    });
    let output = shell(&desc, &["--help"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("  a%2Fb --help"));
    assert!(text.contains("It's $(printf WRONG) \\u001b[2J"));
    assert!(text.contains("--a'b* (optional)  string"));
    assert!(text.ends_with("OUTPUT SCHEMA\n  No output schema supplied.\n"));
    assert_eq!(
        arguments(&desc, &["--a'b*=001"]).unwrap(),
        json!({"a'b*":"001"})
    );
    assert!(
        arguments(&desc, &["--a'bZZ=001"])
            .unwrap_err()
            .to_string()
            .contains("unknown option")
    );
}

#[test]
fn named_options_preserve_types_delimiters_and_literal_values() {
    let desc = json!({"name":"example", "inputSchema": {
        "type":"object", "$defs":{"toggle":{"type":"boolean"}},
        "properties":{
            "foo":{"type":"integer"}, "amount":{"type":"number"}, "query":{"type":"string"},
            "yes":{"$ref":"#/$defs/toggle"}, "rows":{"type":"array"}, "item":{"type":"object"},
            "enabled":{"type":["boolean","null"]}, "pretty":{"type":"boolean"}, "help":{"type":"boolean"},
            "maybe":{"anyOf":[{"type":"string"},{"type":"null"}]}
        }
    }});
    let value = arguments(
        &desc,
        &[
            "--foo",
            "1234",
            "--query=00123",
            "--yes",
            "--enabled",
            "false",
            "--amount",
            "-3.5",
            "--rows",
            "[1,\"two\"]",
            "--item={\"x\":\"a=b\"}",
            "--maybe=null",
            "--extra=it's \"literal\"\\\n$(printf WRONG)",
            "--empty=",
            "--dash=--xyz",
            "--",
            "--pretty",
            "--help=false",
        ],
    )
    .unwrap();
    assert_eq!(
        value,
        json!({
            "foo":1234, "query":"00123", "yes":true, "enabled":false, "pretty":true, "help":false, "amount":-3.5, "rows":[1,"two"],
            "item":{"x":"a=b"}, "maybe":null, "extra":"it's \"literal\"\\\n$(printf WRONG)",
            "empty":"", "dash":"--xyz"
        })
    );
}

#[test]
fn recursive_references_require_explicit_json() {
    let desc = json!({"name":"example", "inputSchema":{
        "type":"object", "$defs":{"loop":{"$ref":"#/$defs/loop"}},
        "properties":{"data":{"$ref":"#/$defs/loop"}, "label":{"type":"invalid\0type"}}
    }});
    assert_eq!(
        arguments(&desc, &["--label=text"]).unwrap(),
        json!({"label":"text"})
    );
    assert!(
        arguments(&desc, &["--data=1234"])
            .unwrap_err()
            .to_string()
            .contains("Pass a JSON object")
    );
}

#[test]
fn extra_properties_use_their_declared_type_when_unambiguous() {
    let mut desc = json!({"name":"example", "inputSchema":{
        "type":"object", "additionalProperties":{"type":"string"}
    }});
    assert_eq!(
        arguments(&desc, &["--code=1234"]).unwrap(),
        json!({"code":"1234"})
    );
    desc["inputSchema"]["patternProperties"] = json!({"^count_":{"type":"integer"}});
    assert!(
        arguments(&desc, &["--count_a=12"])
            .unwrap_err()
            .to_string()
            .contains("Pass a JSON object")
    );
    let manual = shell(&desc, &["--help"]);
    assert!(manual.status.success());
    assert!(
        !String::from_utf8(manual.stdout)
            .unwrap()
            .contains("TOOL_OPTIONS")
    );
    let explicit = json!({"count_a":12});
    assert_eq!(
        arguments(&desc, &[&explicit.to_string()]).unwrap(),
        explicit
    );
}

#[test]
fn composed_schemas_share_types_and_required_names_between_help_and_flags() {
    let desc = json!({"name":"composed", "inputSchema": {
        "type":"object",
        "properties":{"query":{"type":"string"},"maybe":{}},
        "allOf":[
            {"required":["query","code"],"properties":{"code":{"type":"string"}}},
            {"properties":{"enabled":{"allOf":[{"type":"boolean"}]}}}
        ],
        "anyOf":[{"properties":{"maybe":{"type":"string"}}},{"properties":{"maybe":{"type":"integer"}}}]
    }});
    let output = shell(&desc, &["--help"]);
    assert!(output.status.success());
    let manual = String::from_utf8(output.stdout).unwrap();
    assert!(manual.contains("--query (required)  string"));
    assert!(manual.contains("--code (required)  string"));
    assert!(manual.contains("--enabled  boolean"));
    assert!(!manual.contains("--maybe"));
    assert!(manual.contains("Use a JSON object for inputs without a named option."));
    assert_eq!(
        arguments(&desc, &["--query=x", "--code", "123", "--enabled"]).unwrap(),
        json!({"query":"x","code":"123","enabled":true})
    );
    assert!(
        arguments(&desc, &["--maybe", "123"])
            .unwrap_err()
            .to_string()
            .contains("Pass a JSON object")
    );
}

#[test]
fn omitted_helper_input_defaults_to_an_empty_object() {
    assert_eq!(input(&[]).unwrap(), b"{}");
}

#[test]
fn malformed_options_cannot_turn_into_another_argument() {
    let desc = descriptor();
    for (args, message) in [
        (vec!["--count", "--size=one"], "needs a value"),
        (vec!["--=x"], "Expected a name"),
        (vec!["{}", "--count=1"], "Pass one JSON object"),
        (
            vec!["--count=1", "--count", "2"],
            "duplicate option --count",
        ),
        (
            vec!["--count=1,\"size\":\"large\""],
            "expects a JSON value of type integer",
        ),
        (vec!["--other=1"], "unknown option --other"),
        (vec!["--pretty=bad"], "--pretty expects true or false"),
        (vec!["--help=false"], "--help takes no value"),
        (vec!["?"], "expected a JSON object"),
        (
            vec!["--pretty", "--pretty=false"],
            "Duplicate option --pretty",
        ),
    ] {
        let error = arguments(&desc, &args).unwrap_err();
        assert!(error.to_string().contains(message), "{args:?}: {error}");
    }
}

#[test]
fn help_limit_counts_shell_comment_bytes_and_retains_named_options() {
    let mut desc = descriptor();
    desc["description"] = json!("Choose café.\n\nChoose a size.");
    let generate =
        |limit| script_with_limits(Path::new("/a b/c'd"), "choose", &desc, limit, OPTION_LIMIT);
    let normal = generate(HELP_LIMIT);
    let header = std::str::from_utf8(&normal)
        .unwrap()
        .split_once("\n# --- Executable logic")
        .unwrap()
        .0;
    assert_eq!(generate(header.len()), normal);
    let short = generate(header.len() - 1);
    let text = std::str::from_utf8(&short).unwrap();
    assert!(text.split_once("\n# --- Executable logic").unwrap().0.len() < header.len());
    let help = shell_script(&short, &["--help"]);
    assert!(help.status.success());
    assert!(
        std::str::from_utf8(&help.stdout)
            .unwrap()
            .contains("Detailed help omitted")
    );
    assert_eq!(
        decoded_arguments(shell_script(&short, &["--count=3"])).unwrap(),
        json!({"count":3})
    );
}

#[test]
fn option_limit_counts_escaped_bytes_and_falls_back_to_explicit_json() {
    let desc = json!({"inputSchema": {"type":"object", "properties": {
        "name's": {"type":"string"}, "quantity": {"type":"integer"}
    }}});
    let generate =
        |limit| script_with_limits(Path::new("/a b/c'd"), "choose", &desc, HELP_LIMIT, limit);
    let normal = generate(OPTION_LIMIT);
    let script = std::str::from_utf8(&normal).unwrap();
    let (_, cases) = script.split_once("  case \"$1\" in\n").unwrap();
    let table = cases.split_once("  esac\n").unwrap().0;
    assert_eq!(generate(table.len()), normal);
    let short = generate(table.len() - 1);
    let help = shell_script(&short, &["--help"]);
    assert!(help.status.success());
    assert!(
        std::str::from_utf8(&help.stdout)
            .unwrap()
            .contains("Pass a JSON object")
    );
    let named = shell_script(&short, &["--quantity=3"]);
    assert!(!named.status.success());
    assert!(
        std::str::from_utf8(&named.stderr)
            .unwrap()
            .contains("Pass a JSON object")
    );
    let input = json!({"name's":"001", "quantity":3});
    assert_eq!(
        decoded_arguments(shell_script(&short, &[&input.to_string()])).unwrap(),
        input
    );
}

#[test]
fn option_analysis_skips_descriptive_text_and_stops_at_its_work_budget() {
    let schema = json!({"properties":{"count":{
        "type":"integer", "description":"The number of items to return."
    }}});
    let options = help::option_types(&schema, 16).unwrap();
    assert_eq!(options.fields["count"], "integer");
    assert!(help::option_types(&schema, 4).is_none());
}
