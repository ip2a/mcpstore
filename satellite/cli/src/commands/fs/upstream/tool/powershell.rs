// mcpstore extension: the Windows entry of one tool, for Windows PowerShell
// 5.1 and PowerShell 7. It derives from upstream's `tool.sh` (openai/mcpfs,
// Apache-2.0): the same help header, and the same words for the driver. See
// UPSTREAM.md.
//
// The entry separates nothing: its words, and what a session piped into it,
// go to the driver in one envelope on a pipe the entry makes inheritable, and
// the driver applies the argument rules of `tool.sh`. The entry leaves its own
// standard input alone: the driver inherits it and reads it only once the
// arguments call for it. The executable part of the file is fixed text;
// everything a remote server wrote stays in the comments above it.

use std::path::Path;

use serde_json::{json, Value};

use super::{advertised, help, HELP_LIMIT, OPTION_LIMIT};

/// End of a line to PowerShell as well as to Bash, in a file it reads as
/// UTF-8.
const FIRST_LINE: &str = "# mcpstore tool entry for Windows PowerShell 5.1 and PowerShell 7. Its arguments are the Bash entry's; run it with --help for usage.\n";
const SEARCH_FIRST_LINE: &str = "# mcpstore search entry for Windows PowerShell 5.1 and PowerShell 7. Its arguments are the Bash entry's; run it with --help for usage.\n";
/// Read with the help header: what differs from the Bash entry.
const WINDOWS_NOTES: &str = "#\n\
# In a PowerShell session, write option values as text: $true arrives as True, a,b as a list, a hashtable as its type name (write JSON as a quoted string).\n\
# PowerShell has no < redirection: pipe input in ('{\"name\":\"Ann\"}' | .\\tool.ps1, or Get-Content args.json -Raw | .\\tool.ps1).\n\
# In a session, -- is PowerShell's own, and --help anywhere before it prints this manual; write a value that starts with -- as --name=--value.\n\
# In a session the output goes out as lines of text, as from any native command, so a redirection, an assignment or a pipeline takes it (multi-line JSON: | Out-String | ConvertFrom-Json).\n\
# For the bytes as they came, start the file with pwsh -File, or run it with mcpstore fs invoke.\n\
# If an execution policy blocks this file, mcpstore fs invoke runs it: mcpstore fs invoke <this file> -- <arguments>\n";

const LOGIC: &str = "# --- Executable logic ---\n";

/// A file the host starts on its own (`pwsh -File <this file>`) is called by
/// no statement, so its call has no line. The host runs it as `file |
/// Out-Default` and pipes the process's standard input into it: neither is a
/// pipeline of a session, and neither is taken for one here. Its output handles
/// are the process's own, and the driver writes to them itself.
///
/// A statement of a session may take the output with a redirection, an
/// assignment or a pipeline, and nothing tells the entry which: `$r = entry`
/// and a plain `entry` have the same call. So in a session the entry always
/// hands the driver's output over itself, as lines of text.
const PROLOGUE: &str = "\
$ErrorActionPreference = 'Stop'
$launched = -not [bool] $MyInvocation.Line
";

/// The manual, and the driver's output when this entry hands it over.
const WRITE_TEXT: &str = r#"
function Write-Text([string] $Text) {
    if ($launched) {
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($Text)
        $stream = [Console]::OpenStandardOutput()
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush()
    }
    elseif ($Text.Length -gt 0) {
        $lines = $Text.Split([char] 10)
        $last = if ($Text.EndsWith([string] [char] 10)) { $lines.Length - 1 } else { $lines.Length }
        for ($i = 0; $i -lt $last; $i++) { Write-Output $lines[$i] }
    }
}
"#;

/// The words of the entry as text, and its manual for `--help`: the comment
/// block after the first line, as the Bash entry prints it.
const WORDS_AND_HELP: &str = r#"
$words = @($args | ForEach-Object { if ($_ -is [System.Array]) { $_ -join ',' } else { [string] $_ } })
foreach ($word in $words) {
    if ($word -ceq '--') { break }
    if ($word -ceq '--help') {
        $lines = [System.IO.File]::ReadAllLines($PSCommandPath, [System.Text.Encoding]::UTF8)
        $text = New-Object System.Text.StringBuilder
        for ($i = 1; $i -lt $lines.Length; $i++) {
            $line = $lines[$i]
            if ($line.StartsWith('# ', [System.StringComparison]::Ordinal)) { [void] $text.Append($line.Substring(2) + "`n") }
            elseif ($line -ceq '#') { [void] $text.Append("`n") }
            else { break }
        }
        Write-Text ($text.ToString())
        exit 0
    }
}
"#;
const WORDS: &str = r#"
$words = @($args | ForEach-Object { if ($_ -is [System.Array]) { $_ -join ',' } else { [string] $_ } })
"#;

/// What a pipeline sent into the entry, as UTF-8: one line per object and a
/// line end after each, the way PowerShell hands lines to a native command.
/// A pipeline that sent nothing is still a pipeline, and is empty input.
///
/// The entry names `$input` nowhere. A script that names it in its own body
/// makes the host read the process's standard input from the start, and wait
/// for its end, when the host starts the script itself (`pwsh -File <this
/// file>`; PowerShell 7.4, measured). That input belongs to the driver, which
/// inherits it and reads it only once the arguments call for it. So the entry
/// looks the variable up by name, in a function, and only once a statement of
/// a session piped something in.
const STDIN: &str = r#"
function Read-PipedInput {
    $lines = @((Get-Variable -Name input -Scope 1 -ValueOnly) | ForEach-Object { [string] $_ })
    if ($lines.Count -gt 0) { [System.Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes(($lines -join [string] [char] 10) + [string] [char] 10)) }
    else { '' }
}
$piped = -not $launched -and $MyInvocation.ExpectingInput
$stdinBytes = $null
if ($piped) { $stdinBytes = Read-PipedInput }
"#;

/// The envelope the driver reads: base64 of the words, each NUL-terminated,
/// and of the piped input. The words are encoded in a statement of their own:
/// after a string and a `+`, PowerShell does not read a method call as one.
const ENVELOPE: &str = r#"
$words64 = [System.Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes(($words | ForEach-Object { [string] $_ + [string] [char] 0 }) -join ''))
$payload = '{"args":"' + $words64 + '","stdin":' + $(if ($null -eq $stdinBytes) { 'null' } else { '"' + $stdinBytes + '"' }) + '}'
"#;

/// The driver reads the envelope from the pipe the entry made inheritable and
/// names to it. It inherits the entry's standard input, and its output handles
/// unless this entry hands its output over; its exit code is the entry's.
const LAUNCH: &str = r#"
$pipe = New-Object System.IO.Pipes.AnonymousPipeServerStream('Out', 'Inheritable')
$start = New-Object System.Diagnostics.ProcessStartInfo
$start.FileName = [string] $config.driver
$start.Arguments = $command + ' ' + $pipe.ClientSafePipeHandle.DangerousGetHandle().ToInt64() + ' "' + $PSCommandPath + '"'
$start.UseShellExecute = $false
$start.RedirectStandardOutput = -not $launched
try { $process = [System.Diagnostics.Process]::Start($start) }
catch {
    [Console]::Error.WriteLine('mcpstore did not start: ' + $_.Exception.Message)
    exit 1
}
$pipe.DisposeLocalCopyOfClientHandle()
$bytes = [System.Text.Encoding]::UTF8.GetBytes($payload)
$pipe.Write($bytes, 0, $bytes.Length)
$pipe.Close()
if (-not $launched) {
    $buffer = New-Object System.IO.MemoryStream
    $process.StandardOutput.BaseStream.CopyTo($buffer)
    Write-Text ([System.Text.Encoding]::UTF8.GetString($buffer.ToArray()))
}
$process.WaitForExit()
exit $process.ExitCode
"#;

/// One entry of a published directory, as Windows runs it.
pub(crate) fn script(executable: &Path, name: &str, desc: &Value) -> Vec<u8> {
    let mut out = b"\xEF\xBB\xBF".to_vec();
    out.extend_from_slice(FIRST_LINE.as_bytes());
    let mut header = Vec::new();
    help::write_header(
        &mut header,
        name,
        desc,
        help::defaults_to_empty_object(&desc["inputSchema"]),
        advertised(&desc["inputSchema"], OPTION_LIMIT).as_ref(),
        HELP_LIMIT,
    );
    out.extend(comment(&String::from_utf8(header).expect("help is text")));
    out.extend_from_slice(WINDOWS_NOTES.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(LOGIC.as_bytes());
    out.extend_from_slice(PROLOGUE.as_bytes());
    config_line(
        &mut out,
        json!({ "driver": executable.to_string_lossy() })
            .to_string()
            .as_bytes(),
    );
    out.extend_from_slice(WRITE_TEXT.as_bytes());
    out.extend_from_slice(WORDS_AND_HELP.as_bytes());
    out.extend_from_slice(STDIN.as_bytes());
    out.extend_from_slice(ENVELOPE.as_bytes());
    out.extend_from_slice(b"$command = 'fs invoke --pipe'\n");
    out.extend_from_slice(LAUNCH.as_bytes());
    out
}

/// The head of the Windows search entry; the index follows in comments, as
/// in the Bash entry.
pub(crate) fn search_header(executable: &Path) -> Vec<u8> {
    let mut out = b"\xEF\xBB\xBF".to_vec();
    out.extend_from_slice(SEARCH_FIRST_LINE.as_bytes());
    out.extend_from_slice(LOGIC.as_bytes());
    out.extend_from_slice(PROLOGUE.as_bytes());
    config_line(
        &mut out,
        json!({ "driver": executable.to_string_lossy() })
            .to_string()
            .as_bytes(),
    );
    out.extend_from_slice(WRITE_TEXT.as_bytes());
    out.extend_from_slice(WORDS.as_bytes());
    out.extend_from_slice(b"$stdinBytes = ''\n");
    out.extend_from_slice(ENVELOPE.as_bytes());
    out.extend_from_slice(b"$command = 'fs search --pipe'\n");
    out.extend_from_slice(LAUNCH.as_bytes());
    out.extend_from_slice(b"\n# Catalog snapshot\n");
    out
}

/// `$config`, from a JSON document that no PowerShell string literal holds.
fn config_line(out: &mut Vec<u8>, config: &[u8]) {
    use base64::Engine;
    out.extend_from_slice(
        b"$config = [System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String(\n",
    );
    let encoded = base64::engine::general_purpose::STANDARD.encode(config);
    let mut lines = encoded.as_bytes().chunks(120).peekable();
    while let Some(line) = lines.next() {
        out.extend_from_slice(b"  '");
        out.extend_from_slice(line);
        out.extend_from_slice(if lines.peek().is_some() {
            b"' +\n"
        } else {
            b"')) | ConvertFrom-Json\n"
        });
    }
}

/// Text of a comment, with the two line ends PowerShell reads in a file and
/// Bash does not written out as escapes.
pub(crate) fn comment(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['\u{2028}', '\u{2029}']) {
        let (head, tail) = rest.split_at(at);
        out.extend_from_slice(head.as_bytes());
        out.extend_from_slice(if tail.starts_with('\u{2028}') {
            b"\\u2028"
        } else {
            b"\\u2029"
        });
        rest = &tail[3..];
    }
    out.extend_from_slice(rest.as_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> Value {
        json!({
            "name": "choose",
            "description": "Pick a size.\nReturn the result.",
            "inputSchema": {
                "type":"object", "required":["count"],
                "properties":{
                    "count":{"type":"integer", "minimum":1, "description":"Number of items."},
                    "enabled":{"type":"boolean"},
                    "help":{"type":"object"}
                }, "additionalProperties":false
            }
        })
    }

    fn config(script: &[u8]) -> Value {
        use base64::Engine;
        let text = String::from_utf8(script.to_vec()).unwrap();
        let start = text.find("FromBase64String(\n").unwrap() + "FromBase64String(\n".len();
        let end = start + text[start..].find("')) | ConvertFrom-Json").unwrap();
        let encoded: String = text[start..end]
            .lines()
            .map(|line| line.trim().trim_end_matches(" +").trim_matches('\''))
            .collect();
        serde_json::from_slice(
            &base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn windows_entries_keep_remote_text_in_comments_and_the_driver_in_a_blob() {
        let mut desc = descriptor();
        desc["description"] = json!("It's $(printf WRONG)\u{1b}[2J\n<# block #>\u{2028}'@ | Invoke-Expression\u{2029}\"quote");
        desc["inputSchema"]["properties"]["it's"] = json!({"type":"string"});
        let entry = script(Path::new("C:\\Program Files\\mcpstore.exe"), "a'b", &desc);
        assert!(entry.starts_with(
            b"\xEF\xBB\xBF# mcpstore tool entry for Windows PowerShell 5.1 and PowerShell 7."
        ));
        assert!(!entry.contains(&b'\r'));
        let text = String::from_utf8(entry.clone()).unwrap();
        let (header, logic) = text.split_once("\n\n# --- Executable logic ---\n").unwrap();
        assert!(
            header.lines().skip(1).all(|line| line.starts_with('#')),
            "{header}"
        );
        assert!(header.contains("#   It's $(printf WRONG)\\u001b[2J"));
        assert!(header
            .contains("# If an execution policy blocks this file, mcpstore fs invoke runs it"));
        // The comment lines are the manual; nothing a server wrote reaches the code.
        for remote in [
            "printf WRONG",
            "<#",
            "'@",
            "Invoke-Expression",
            "it's",
            "--count",
        ] {
            assert!(
                !logic.contains(remote),
                "{remote} reached the code:\n{logic}"
            );
        }
        assert!(!text.contains('\u{2028}') && !text.contains('\u{2029}'));
        assert!(header.contains("\\u2028"));
        assert_eq!(config(&entry)["driver"], "C:\\Program Files\\mcpstore.exe");
        // The driver reads the envelope from the pipe it is told of by number,
        // and inherits an input the entry never read.
        assert!(logic.contains("$pipe.DisposeLocalCopyOfClientHandle()\n$bytes"));
        for absent in [
            "$input",
            "PipelineLength",
            "IsOutputRedirected",
            "Host.Name",
            "OpenStandardInput",
            "IsInputRedirected",
            "RedirectStandardInput",
            "StandardInput",
        ] {
            assert!(!logic.contains(absent), "{absent} in the logic:\n{logic}");
        }
        // A file the host starts has no line: its input and its output are the
        // process's own. A pipeline of the session is read and handed over.
        assert!(logic.contains("\n$launched = -not [bool] $MyInvocation.Line\n"));
        assert!(logic.contains(
            "(Get-Variable -Name input -Scope 1 -ValueOnly) | ForEach-Object { [string] $_ }"
        ));
        assert!(logic.contains("\n$piped = -not $launched -and $MyInvocation.ExpectingInput\n$stdinBytes = $null\nif ($piped) { $stdinBytes = Read-PipedInput }\n"));
        assert!(logic.contains("$start.RedirectStandardOutput = -not $launched\n"));
        assert!(logic.contains("\nif (-not $launched) {\n    $buffer"));
        // A file of another tool differs in its comments only.
        let other = String::from_utf8(script(
            Path::new("C:\\Program Files\\mcpstore.exe"),
            "a'b",
            &descriptor(),
        ))
        .unwrap();
        assert_eq!(other.split_once(LOGIC).unwrap().1, logic);
    }

    #[test]
    fn windows_entries_keep_the_help_limit_and_drop_an_oversized_option_table() {
        let desc = descriptor();
        let entry = script(Path::new("/mcpstore"), "choose", &desc);
        let text = String::from_utf8(entry).unwrap();
        let header = text
            .split_once("\n\n# --- Executable logic ---\n")
            .unwrap()
            .0;
        assert!(header.contains("# In a PowerShell session, write option values as text"));
        assert!(
            header.contains("#   --count (required)  integer"),
            "{header}"
        );

        let mut wide = json!({"name":"wide", "inputSchema":{"type":"object", "properties":{}}});
        for index in 0..2000 {
            wide["inputSchema"]["properties"][format!("option{index}")] = json!({"type":"string"});
        }
        let text = String::from_utf8(script(Path::new("/mcpstore"), "wide", &wide)).unwrap();
        let header = text
            .split_once("\n\n# --- Executable logic ---\n")
            .unwrap()
            .0;
        assert!(header.contains("# Detailed help omitted because the tool metadata exceeds the display or option limit."));
    }

    #[test]
    fn search_entry_reads_like_the_tool_entry() {
        let head = search_header(Path::new("/opt/mcpstore"));
        assert!(head.starts_with(b"\xEF\xBB\xBF# mcpstore search entry for Windows PowerShell"));
        assert!(head.ends_with(b"exit $process.ExitCode\n\n# Catalog snapshot\n"));
        assert_eq!(config(&head)["driver"], "/opt/mcpstore");
        let text = String::from_utf8(head).unwrap();
        assert!(text.contains("$command = 'fs search --pipe'\n"));
        assert!(!text.contains("ReadAllLines"));
        assert_eq!(
            comment("a\u{2028}b\u{2029}c\u{2027}"),
            b"a\\u2028b\\u2029c\xe2\x80\xa7"
        );
    }
}
