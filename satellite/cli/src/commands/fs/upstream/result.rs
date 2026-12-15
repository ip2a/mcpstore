// Vendored from openai/mcpfs (Apache-2.0). See UPSTREAM.md.
// `tool_output` mirrors the payload selection of vfs/src/mcp.rs (`call`);
// `resource_data` mirrors the decoding in the same file; `json_line` mirrors
// the output of ioctl/src/lib.rs (`write_result`).
// Local change: the rules read wire JSON instead of typed rmcp models, so an
// absent field stays different from an explicit null.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::Value;

use super::{bail, Result};

/// What one tool call prints.
#[derive(Debug, PartialEq)]
pub(crate) enum ToolOutput {
    /// `isError: true`: the complete result object.
    Error(Value),
    /// `structuredContent`, an explicit `null` included.
    Structured(Value),
    /// Exactly one text block without annotations: its text, verbatim.
    Text(String),
    /// Any other `content` array.
    Content(Value),
}

fn contents(result: &Value) -> &[Value] {
    result["content"].as_array().map_or(&[], Vec::as_slice)
}

/// Select the payload of one `tools/call` result.
pub(crate) fn tool_output(result: &Value) -> ToolOutput {
    if result["isError"] == Value::Bool(true) {
        ToolOutput::Error(result.clone())
    } else if let Some(value) = result.get("structuredContent") {
        ToolOutput::Structured(value.clone())
    } else if let [block] = contents(result) {
        match (
            block["type"] == "text",
            block.get("annotations"),
            block["text"].as_str(),
        ) {
            // `annotations` must be absent or null: an annotated block stays structured.
            (true, None | Some(Value::Null), Some(text)) => ToolOutput::Text(text.to_owned()),
            _ => ToolOutput::Content(Value::Array(contents(result).to_vec())),
        }
    } else {
        ToolOutput::Content(Value::Array(contents(result).to_vec()))
    }
}

/// One JSON value as a compact line, indented with `pretty`.
pub(crate) fn json_line(value: &Value, pretty: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    if pretty {
        serde_json::to_writer_pretty(&mut out, value)?;
    } else {
        serde_json::to_writer(&mut out, value)?;
    }
    out.push(b'\n');
    Ok(out)
}

/// Decode one `resources/read` result: the original bytes for a single text or
/// blob part, lossless JSON for a multipart reply.
pub(crate) fn resource_data(result: &Value) -> Result<(Vec<u8>, Option<String>)> {
    let Some(parts) = result["contents"].as_array() else {
        bail!("expected a resources/read result");
    };
    let (bytes, mime) = if let [part] = parts.as_slice() {
        let mime = part["mimeType"].as_str().map(str::to_owned);
        match part["type"].as_str() {
            Some("text") => (
                part["text"]
                    .as_str()
                    .ok_or("resource text is missing")?
                    .as_bytes()
                    .to_vec(),
                mime,
            ),
            Some("blob") => (
                STANDARD.decode(part["blob"].as_str().ok_or("resource blob is missing")?)?,
                mime,
            ),
            _ => bail!("unsupported resource content"),
        }
    } else {
        (serde_json::to_vec(parts)?, Some("application/json".into()))
    };
    Ok((bytes, mime))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selection_keeps_an_explicit_null_and_a_verbatim_text_block() {
        assert_eq!(
            tool_output(&json!({"content": [], "structuredContent": null})),
            ToolOutput::Structured(Value::Null)
        );
        assert_eq!(
            tool_output(&json!({"content": [{"type": "text", "text": "a\nb\n"}]})),
            ToolOutput::Text("a\nb\n".into())
        );
        assert_eq!(
            tool_output(&json!({"content": [{"type": "text", "text": "a", "annotations": null}]})),
            ToolOutput::Text("a".into())
        );
        let annotated = json!({"content": [{"type": "text", "text": "a", "annotations": {"audience": ["user"]}}]});
        assert_eq!(
            tool_output(&annotated),
            ToolOutput::Content(annotated["content"].clone())
        );
        let many = json!({"content": [{"type": "text", "text": "a"}, {"type": "image", "data": "AA==", "mimeType": "image/png"}]});
        assert_eq!(
            tool_output(&many),
            ToolOutput::Content(many["content"].clone())
        );
        assert_eq!(
            tool_output(&json!({"content": []})),
            ToolOutput::Content(json!([]))
        );
    }

    #[test]
    fn a_tool_error_reports_the_whole_result() {
        let result = json!({"content": [{"type": "text", "text": "boom"}], "isError": true, "structuredContent": {"code": 1}});
        assert_eq!(tool_output(&result), ToolOutput::Error(result));
        assert_eq!(
            tool_output(&json!({"content": [], "isError": false})),
            ToolOutput::Content(json!([]))
        );
    }

    #[test]
    fn compact_and_pretty_json_preserve_newlines_inside_strings() {
        let result = json!({"structuredContent": {"text": "a\nb", "nested": {"n": 1}}});
        let ToolOutput::Structured(value) = tool_output(&result) else {
            unreachable!()
        };
        assert_eq!(
            json_line(&value, false).unwrap(),
            b"{\"text\":\"a\\nb\",\"nested\":{\"n\":1}}\n"
        );
        assert_eq!(
            json_line(&value, true).unwrap(),
            b"{\n  \"text\": \"a\\nb\",\n  \"nested\": {\n    \"n\": 1\n  }\n}\n"
        );
    }

    #[test]
    fn resource_parts_keep_their_bytes() {
        let text = json!({"contents": [{"uri": "file:///a.txt", "type": "text", "text": "caf\u{e9}\n", "mimeType": "text/plain"}]});
        assert_eq!(
            resource_data(&text).unwrap(),
            ("café\n".as_bytes().to_vec(), Some("text/plain".into()))
        );
        let blob = json!({"contents": [{"uri": "file:///a.bin", "type": "blob", "blob": "AAEC", "mimeType": "application/octet-stream"}]});
        assert_eq!(
            resource_data(&blob).unwrap(),
            (vec![0, 1, 2], Some("application/octet-stream".into()))
        );
        let parts =
            json!({"contents": [{"type": "text", "text": "a"}, {"type": "blob", "blob": "AA=="}]});
        assert_eq!(
            resource_data(&parts).unwrap(),
            (
                serde_json::to_vec(&parts["contents"]).unwrap(),
                Some("application/json".into())
            )
        );
        assert!(resource_data(
            &json!({"contents": [{"type": "resource", "resource": {"text": "a"}}]})
        )
        .is_err());
        assert!(resource_data(&json!({})).is_err());
    }
}
