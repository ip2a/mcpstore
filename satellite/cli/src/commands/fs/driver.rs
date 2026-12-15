//! What the entries of a published directory run: `fs invoke` for a tool,
//! `fs render` for a prompt. An entry is addressed by its path. The registry
//! on this machine says which directory and mount the path belongs to, the
//! directory's manifest says which public tool or prompt it holds, and the
//! request goes to the mount the directory was published from, asserting the
//! same surface. No path leads to a service or an instance directly.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};

use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::binding::{Binding, Registry};
use super::mount::{Mount, MountError, CALL_LIMIT};
use super::publish::{self, Item, Manifest};
use super::upstream::result::{json_line, tool_output, ToolOutput};
use super::upstream::tool::{self, Hints};
use super::upstream::MAX_TOOL_INPUT;
use crate::gateway::{call_left_pending, FsKind};

const ADVICE: &str = "Run this tool with --help for usage.";
const RENDER_ADVICE: &str = "Run `mcpstore fs render --help` for usage.";
const NOT_PUBLISHED: &str = "is not inside a directory this machine published with `mcpstore fs \
                             publish`. A directory copied from another machine carries no \
                             binding: publish it again";
/// Said of a call that did not come back within the time allowed for it.
const MAY_HAVE_RUN: &str = "may already have run: check its effect before calling it again";

/// How an entry ends, once its arguments and its mount answered.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    /// stdout, and exit 0.
    Done(Vec<u8>),
    /// stdout is the result of a tool that reported an error; exit 1. `pending`
    /// is said on stderr when the gateway stopped waiting while the tool was
    /// still running.
    ToolFailed {
        bytes: Vec<u8>,
        pending: Option<String>,
    },
    /// stderr, and exit 2: the entry was used wrongly.
    Misused(String),
}

/// End the process as `outcome` says. An `Err` is reported by `main` like
/// every other failure: on stderr, exit 1.
pub(super) fn finish(outcome: Result<Outcome, String>) -> Result<(), crate::BoxErr> {
    match outcome {
        Ok(Outcome::Done(bytes)) => print(&bytes)?,
        Ok(Outcome::ToolFailed { bytes, pending }) => {
            if let Some(pending) = pending {
                eprintln!("{pending}");
            }
            print(&bytes)?;
            std::process::exit(1);
        }
        Ok(Outcome::Misused(text)) => {
            eprint!("{text}");
            std::process::exit(2);
        }
        Err(message) => return Err(message.into()),
    }
    Ok(())
}

/// Write exactly these bytes. A reader that closed early is not an error.
fn print(bytes: &[u8]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

/// Run the tool an entry holds. A Windows entry wrote its words, and what a
/// pipeline sent into it, to a pipe it made inheritable and names (`--pipe`);
/// its standard input is this process's. A Bash entry (`--entry`) and a direct
/// call pass the words as arguments; the command line refuses both ways at
/// once. A Bash entry separated its words itself; the words of the other two
/// are separated here.
pub(super) async fn invoke(
    entry: PathBuf,
    pipe: Option<u64>,
    bash_entry: bool,
    args: Vec<OsString>,
) -> Result<Outcome, String> {
    let registry = Registry::open()?;
    let (piped, args, entry_separated) = match pipe {
        None => (Piped::Process, args, bash_entry),
        Some(number) => {
            let (args, piped) = read_envelope(number)?;
            (piped, args, false)
        }
    };
    invoke_in(&registry, entry, piped, args, entry_separated).await
}

async fn invoke_in(
    registry: &Registry,
    entry: PathBuf,
    mut piped: Piped,
    words: Vec<OsString>,
    entry_separated: bool,
) -> Result<Outcome, String> {
    let Some(published) = Published::at(&entry, registry)? else {
        return Ok(Outcome::Misused(not_published(&entry, registry)));
    };
    let Some(item) = published.item(FsKind::Tool) else {
        return Ok(Outcome::Misused(published.not_runnable(&entry)));
    };
    let (pretty, arguments) = match call(&words, &mut piped, item, entry_separated) {
        Ok(Call::Arguments { pretty, bytes }) => (pretty, bytes),
        Ok(Call::Help) => {
            return Ok(Outcome::Done(
                manual(&entry).map_err(|cause| format!("{}: {cause}", entry.display()))?,
            ));
        }
        Err(cause) => return Ok(Outcome::Misused(format!("{cause}\n{ADVICE}\n"))),
    };
    let result = published
        .mount()?
        .call_tool(&item.key, &arguments, CALL_LIMIT)
        .await
        .map_err(|error| failed(&entry, error, "tool"))?;
    let bytes = render_tool_result(&result, pretty)?;
    Ok(match tool_output(&result) {
        ToolOutput::Error(_) => Outcome::ToolFailed {
            bytes,
            pending: call_left_pending(&result)
                .then(|| format!("{}: the tool {MAY_HAVE_RUN}", entry.display())),
        },
        _ => Outcome::Done(bytes),
    })
}

/// Render the prompt an entry holds: the `prompts/get` result as JSON.
pub(super) async fn render(
    entry: PathBuf,
    pretty: bool,
    args_file: Option<String>,
) -> Result<Outcome, String> {
    render_in(&Registry::open()?, entry, pretty, args_file.as_deref()).await
}

async fn render_in(
    registry: &Registry,
    entry: PathBuf,
    pretty: bool,
    args_file: Option<&str>,
) -> Result<Outcome, String> {
    let Some(published) = Published::at(&entry, registry)? else {
        return Ok(Outcome::Misused(not_published(&entry, registry)));
    };
    let Some(item) = published.item(FsKind::Prompt) else {
        return Ok(Outcome::Misused(published.not_renderable(&entry)));
    };
    let arguments = match prompt_arguments(args_file) {
        Ok(arguments) => arguments,
        Err(cause) => return Ok(Outcome::Misused(format!("{cause}\n{RENDER_ADVICE}\n"))),
    };
    let result = published
        .mount()?
        .get_prompt(&item.key, arguments.as_deref(), CALL_LIMIT)
        .await
        .map_err(|error| failed(&entry, error, "prompt"))?;
    Ok(Outcome::Done(
        json_line(&result, pretty).map_err(|cause| cause.to_string())?,
    ))
}

/// stdout for one tool result, by what the wire JSON states: the whole result
/// of a tool that reported an error; else `structuredContent` (an explicit
/// `null` included) or the `content` array, as one JSON line unless `pretty`;
/// one unannotated text block as its text, verbatim.
pub(super) fn render_tool_result(raw: &Value, pretty: bool) -> Result<Vec<u8>, String> {
    let line = |value: &Value| json_line(value, pretty).map_err(|cause| cause.to_string());
    match tool_output(raw) {
        ToolOutput::Text(text) => Ok(text.into_bytes()),
        ToolOutput::Error(result) => line(&result),
        ToolOutput::Structured(value) | ToolOutput::Content(value) => line(&value),
    }
}

/// The message of a call that did not come back: the entry and the cause. A
/// timeout leaves the question open whether the call was carried out.
fn failed(entry: &Path, error: MountError, run: &str) -> String {
    let mut message = format!("{}: {error}", entry.display());
    if matches!(error, MountError::TimedOut) {
        message.push_str(&format!("; the {run} {MAY_HAVE_RUN}"));
    }
    message
}

/// Why an entry is neither run nor rendered: no directory on disk that this
/// machine published holds it. When a registration names the directory it is
/// in, what is missing is that directory or the entry, and the command or
/// the entry that goes on is named.
fn not_published(entry: &Path, registry: &Registry) -> String {
    let absent = |root: &Path| {
        fs::symlink_metadata(root).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    };
    let cause = match registered_root(entry, registry) {
        Some(root) if absent(&root) => format!(
            "is inside {}, which this machine published and which is not on disk now. Run \
             `mcpstore fs refresh --root {}`: it finishes a refresh that stopped between its two \
             renames",
            root.display(),
            root.display()
        ),
        Some(root) => format!(
            "no such entry in {}. Run the directory's search entry to list what it published",
            root.display()
        ),
        None => NOT_PUBLISHED.to_string(),
    };
    format!("{}: {cause}\n", entry.display())
}

/// The root of the registered directory `entry` is in, when no directory on
/// disk holds it: of the deepest one, on disk or not. The nearest directory
/// on disk is resolved, so the paths compare with a registered root, whose
/// parent was resolved when it was registered; the words below it are
/// compared as written.
fn registered_root(entry: &Path, registry: &Registry) -> Option<PathBuf> {
    let entry = std::path::absolute(entry).ok()?;
    if entry
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return None;
    }
    let mut below = Vec::new();
    let mut on_disk = entry.as_path();
    while fs::symlink_metadata(on_disk).is_err() {
        below.push(on_disk.file_name()?);
        on_disk = on_disk.parent()?;
    }
    let entry = fs::canonicalize(on_disk)
        .ok()?
        .join(below.iter().rev().collect::<PathBuf>());
    registry
        .read()
        .ok()?
        .into_iter()
        .filter(|registration| entry.starts_with(&registration.root))
        .max_by_key(|registration| registration.root.components().count())
        .map(|registration| registration.root)
}

/// A published directory that a registration on this machine holds, and the
/// entry of it that was addressed.
struct Published {
    registration: Binding,
    manifest: Manifest,
    /// The entry's path in the directory, as its manifest spells it.
    path: String,
}

impl Published {
    /// The directory `entry` is in and the entry's path in it, when a
    /// registration on this machine names that directory and the directory
    /// still holds what that registration published: the same registration,
    /// for the same surface. A directory copied from another machine, or one
    /// replaced by hand, is not run.
    fn at(entry: &Path, registry: &Registry) -> Result<Option<Self>, String> {
        let Some((registration, path)) = located(entry, registry)? else {
            return Ok(None);
        };
        let root = registration.root.display().to_string();
        let manifest = publish::read_manifest(&registration.root)
            .map_err(|cause| format!("{root}: {cause}"))?;
        if manifest.binding_id != registration.id {
            return Err(format!(
                "{root} holds a directory of registration {}, not of the one this machine holds \
                 for it ({}); publish the directory again",
                manifest.binding_id, registration.id
            ));
        }
        if manifest.binding != registration.binding {
            return Err(format!(
                "{root} was published for the {}, not for the {} the registry holds; publish the \
                 directory again",
                manifest.binding, registration.binding
            ));
        }
        Ok(Some(Self {
            registration,
            manifest,
            path,
        }))
    }

    /// The public item the entry publishes, when it is of `kind`.
    fn item(&self, kind: FsKind) -> Option<&Item> {
        self.held().filter(|item| item.kind == kind)
    }

    /// The public item the entry publishes.
    fn held(&self) -> Option<&Item> {
        let index = self.manifest.paths.get(&self.path)?.item?;
        self.manifest.items.get(index)
    }

    /// Why the entry is not run as a tool.
    fn not_runnable(&self, entry: &Path) -> String {
        let reason = match self.held().map(|item| item.kind) {
            Some(FsKind::Prompt) => {
                "holds a prompt definition, not a tool. Render it with `mcpstore fs render`."
            }
            Some(_) => "is published data, not a tool. Read it as a file.",
            None if self.manifest.paths.contains_key(&self.path) => {
                "is the search entry of its directory. Run it with a query."
            }
            None => {
                "is not an entry its directory published. Run the directory's search entry to \
                 list what it published."
            }
        };
        format!("{}: this file {reason}\n", entry.display())
    }

    /// Why the entry is not rendered as a prompt.
    fn not_renderable(&self, entry: &Path) -> String {
        let reason = match self.held().map(|item| item.kind) {
            Some(FsKind::Tool) => "is a tool entry, not a prompt definition.",
            Some(_) => "is published data, not a prompt definition.",
            None if self.manifest.paths.contains_key(&self.path) => {
                "is the search entry of its directory, not a prompt definition."
            }
            None => "is not an entry its directory published.",
        };
        format!("{}: this file {reason}\n{RENDER_ADVICE}\n", entry.display())
    }

    /// A client of the mount the directory was published from, asserting the
    /// directory's surface on every request.
    fn mount(&self) -> Result<Mount, String> {
        let mut mount = Mount::new(
            &self.registration.url(),
            self.registration.token_env.as_deref(),
        )?;
        mount
            .assert(&self.registration.binding)
            .map_err(|cause| cause.to_string())?;
        Ok(mount)
    }
}

/// The registration whose published directory holds `entry`, and the entry's
/// path in it. The deepest registered directory wins, so a directory
/// published inside another is found as its own.
fn located(entry: &Path, registry: &Registry) -> Result<Option<(Binding, String)>, String> {
    let mut found: Option<(Binding, String)> = None;
    for registration in registry.read()? {
        let Ok(path) = resolve_entry(&registration.root, entry) else {
            continue;
        };
        let deeper = |found: &(Binding, String)| {
            found.0.root.components().count() < registration.root.components().count()
        };
        if found.as_ref().is_none_or(deeper) {
            found = Some((registration, path));
        }
    }
    Ok(found)
}

/// The manifest path of the file `entry` names inside the directory
/// published at `root`, `/`-separated. The entry's directory is resolved to
/// its real path, so a link to a published directory leads into it, and the
/// file name is the one the directory spells: Windows and macOS answer any
/// case. The entry itself is not followed, and anything outside `root` is an
/// error.
fn resolve_entry(root: &Path, entry: &Path) -> io::Result<String> {
    let name = entry
        .file_name()
        .ok_or_else(|| io::Error::other("the entry is not a file"))?;
    let parent = entry
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = fs::canonicalize(parent)?;
    let root = fs::canonicalize(root)?;
    let mut path = directory
        .strip_prefix(&root)
        .map_err(|_| io::Error::other("the entry is outside the published directory"))?
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if !path.is_empty() {
        path.push('/');
    }
    path.push_str(&spelled(&directory, name)?.to_string_lossy());
    Ok(path)
}

/// `name` as its directory spells it, when something on disk answers to it:
/// the file must exist as written, and the manifest lists it as spelled.
fn spelled(directory: &Path, name: &OsStr) -> io::Result<OsString> {
    fs::symlink_metadata(directory.join(name))?;
    let wanted = name.to_string_lossy();
    let mut folded = None;
    for entry in fs::read_dir(directory)? {
        let spelled = entry?.file_name();
        if spelled == name {
            return Ok(spelled);
        }
        if folded.is_none() && spelled.to_string_lossy().eq_ignore_ascii_case(&wanted) {
            folded = Some(spelled);
        }
    }
    Ok(folded.unwrap_or_else(|| name.to_owned()))
}

/// What one entry was given: its manual, or the arguments of one call and
/// whether their result is indented.
enum Call {
    Help,
    Arguments { pretty: bool, bytes: Vec<u8> },
}

/// Decode what an entry was given. A Bash entry separated its arguments
/// itself and hands the result over; a Windows entry's words, and a direct
/// `mcpstore fs invoke ENTRY -- ...`, are separated here by the rules of
/// `tool.sh`. Standard input is read only once the arguments call for it.
fn call(
    words: &[OsString],
    piped: &mut Piped,
    item: &Item,
    entry_separated: bool,
) -> Result<Call, String> {
    let separated = separate(words, &tool::hints(&item.descriptor), entry_separated)?;
    let Separated::Call { pretty, words } = separated else {
        return Ok(Call::Help);
    };
    let words = if words.is_empty() {
        given_nothing(piped.console(), tool::default_stdin(&item.descriptor))?
    } else {
        words
    };
    let bytes = match piped {
        Piped::Process => tool::input(&words),
        Piped::Pipeline(piped) => tool::input_from(&words, &mut piped.as_slice()),
    }
    .map_err(|cause| cause.to_string())?;
    Ok(Call::Arguments { pretty, bytes })
}

/// Where the standard input an entry reads comes from.
#[derive(Debug, PartialEq, Eq)]
enum Piped {
    /// This process's own, inherited from the entry: a Bash entry's, a direct
    /// call's, or a Windows entry's run outside a pipeline. It is read here,
    /// only once the arguments call for it.
    Process,
    /// What a PowerShell pipeline sent into a Windows entry, as bytes.
    Pipeline(Vec<u8>),
}

impl Piped {
    /// Whether a person, not a byte stream, is behind the standard input:
    /// `tool.sh`'s `[[ -t 0 ]]`. A pipeline is never a person.
    fn console(&self) -> bool {
        matches!(self, Self::Process) && io::stdin().is_terminal()
    }
}

/// What an entry that was given no arguments reads, the last lines of
/// `tool.sh`: standard input, unless a console is behind it. A tool that
/// declares no parameters then sends `{}`.
fn given_nothing(console: bool, default_stdin: &str) -> Result<Vec<OsString>, String> {
    if !console {
        return Ok(vec![default_stdin.into()]);
    }
    if default_stdin != "-" {
        return Ok(vec!["{}".into()]);
    }
    eprintln!(
        "Expected a JSON object on stdin. Enter it and press {}, or use {{}} for a call with no \
         arguments.",
        if cfg!(windows) {
            "Ctrl-Z and Enter on a line of its own"
        } else {
            "Ctrl-D"
        }
    );
    Ok(vec!["-".into()])
}

enum Separated {
    Help,
    /// The words the Bash entry hands the driver, without `--pretty`.
    Call {
        pretty: bool,
        words: Vec<OsString>,
    },
}

/// The argument rules of `tool.sh`, for the words of a Windows entry or of a
/// direct `mcpstore fs invoke`: what the Bash entry hands the driver, in its
/// order (`tool.rs::input` decodes it). A wrong use is reported with the Bash
/// entry's words. The words of the Bash entry itself (`--entry`) were
/// separated by `tool.sh` already and are handed over as they are, `--pretty`
/// taken off the front.
fn separate(
    given: &[OsString],
    hints: &Hints<'_>,
    entry_separated: bool,
) -> Result<Separated, String> {
    if entry_separated {
        let (pretty, words) = match given {
            [word, rest @ ..] if word == "--pretty" => (true, rest),
            _ => (false, given),
        };
        return Ok(Separated::Call {
            pretty,
            words: words.to_vec(),
        });
    }
    let mut fields = Vec::new();
    let mut raw = Vec::new();
    let mut pretty = None;
    let mut local_options = true;
    let mut index = 0;
    while let Some(word) = given.get(index) {
        let argument = match word.to_str() {
            Some(argument) => argument,
            None => return Err("an argument is not UTF-8; pass one JSON object".into()),
        };
        index += 1;
        if local_options {
            match argument {
                "--help" => return Ok(Separated::Help),
                "--" => {
                    local_options = false;
                    continue;
                }
                _ if argument.starts_with("--help=") => return Err("--help takes no value.".into()),
                _ => {}
            }
        }
        if !argument.starts_with("--") {
            if !fields.is_empty() {
                return Err("Expected an option of the form --name VALUE or --name=VALUE.".into());
            }
            if !raw.is_empty() {
                return Err("Pass one JSON object, or use --name VALUE options.".into());
            }
            raw.push(word.clone());
            continue;
        }
        let option = &argument[2..];
        let (name, equals) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (option, None),
        };
        if name.is_empty() {
            return Err("Expected a name after --.".into());
        }
        if local_options && name == "pretty" {
            if pretty.is_some() {
                return Err("Duplicate option --pretty.".into());
            }
            let mut value = "true";
            if let Some(given) = equals {
                value = given;
            } else if let Some(next) = given.get(index).and_then(|next| next.to_str()) {
                if next == "true" || next == "false" {
                    value = next;
                    index += 1;
                }
            }
            if value != "true" && value != "false" {
                return Err("--pretty expects true or false.".into());
            }
            pretty = Some(value == "true");
            continue;
        }
        if !raw.is_empty() {
            return Err("Pass one JSON object, or use --name VALUE options.".into());
        }
        let value_type = hints
            .fields
            .get(name)
            .map_or(hints.fallback.as_str(), String::as_str);
        if value_type == "json-only" {
            return Err(format!(
                "Cannot infer the type of --{name}. Pass a JSON object on stdin or as a positional \
                 argument."
            ));
        }
        let next = given.get(index);
        let dashes = next.is_some_and(|next| next.as_encoded_bytes().starts_with(b"--"));
        let value = match equals {
            Some(value) => OsString::from(value),
            None if value_type.split('|').any(|kind| kind == "boolean")
                && (next.is_none() || dashes) =>
            {
                "true".into()
            }
            None => {
                if next.filter(|_| !dashes).is_none() {
                    return Err(format!(
                        "--{name} needs a value. Use --{name}=VALUE for a value starting with --."
                    ));
                }
                index += 1;
                next.cloned().unwrap()
            }
        };
        fields.extend([OsString::from(name), OsString::from(value_type), value]);
    }
    let words = if !fields.is_empty() {
        let mut words = vec![OsString::from("--fields")];
        words.extend(fields);
        words
    } else if let [object] = raw.as_slice() {
        vec![object.clone()]
    } else {
        Vec::new()
    };
    Ok(Separated::Call {
        pretty: pretty.unwrap_or(false),
        words,
    })
}

/// The entry's manual for `--help`: the comment block after its first line,
/// as the entry itself prints it.
fn manual(entry: &Path) -> io::Result<Vec<u8>> {
    let text = fs::read_to_string(entry)?;
    let mut out = Vec::new();
    for line in text.split_inclusive('\n').skip(1) {
        let line = line.strip_suffix('\n').unwrap_or(line);
        if let Some(text) = line.strip_prefix("# ") {
            out.extend_from_slice(text.as_bytes());
            out.push(b'\n');
        } else if line == "#" {
            out.push(b'\n');
        } else {
            break;
        }
    }
    Ok(out)
}

/// What a Windows entry wrote to the pipe it named in place of an argv it
/// cannot rebuild byte for byte: its words, each NUL-terminated, and what a
/// pipeline sent into it, both base64. No pipeline is `null`: the entry's
/// standard input is then this process's own.
#[derive(Deserialize)]
struct Envelope {
    args: String,
    stdin: Option<String>,
}

/// Most of an envelope: the piped input is bounded by `MAX_TOOL_INPUT`, and
/// its base64 stays below this.
const ENVELOPE_LIMIT: usize = CALL_LIMIT;

/// A search entry's words, from the envelope a Windows entry wrote to the
/// pipe it named. A search reads no piped input.
pub(super) fn words_on(pipe: u64) -> Result<Vec<OsString>, String> {
    Ok(read_envelope(pipe)?.0)
}

/// The envelope a Windows entry wrote to the pipe it named with `--pipe`.
fn read_envelope(pipe: u64) -> Result<(Vec<OsString>, Piped), String> {
    let (args, piped) = envelope(
        &mut super::platform::inherited_pipe(pipe)
            .map_err(|cause| format!("the entry's pipe {pipe}: {cause}"))?,
    )?;
    Ok((args, piped.map_or(Piped::Process, Piped::Pipeline)))
}

/// The envelope on `input`.
fn envelope(input: &mut impl Read) -> Result<(Vec<OsString>, Option<Vec<u8>>), String> {
    let mut text = String::new();
    input
        .take(ENVELOPE_LIMIT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|cause| format!("reading the entry's envelope on its pipe: {cause}"))?;
    if text.len() > ENVELOPE_LIMIT {
        return Err(format!(
            "the entry's envelope on its pipe is over {ENVELOPE_LIMIT} bytes"
        ));
    }
    let envelope = serde_json::from_str::<Envelope>(&text)
        .map_err(|cause| format!("the entry's envelope on its pipe is not one: {cause}"))?;

    let decode = |field: &str, encoded: &str| {
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|cause| format!("the entry's {field} in its envelope are not base64: {cause}"))
    };
    let bytes = decode("arguments", &envelope.args)?;
    if !bytes.is_empty() && bytes.last() != Some(&0) {
        return Err("the entry's arguments in its envelope are not each NUL-terminated".into());
    }
    let args = bytes
        .split_inclusive(|&byte| byte == 0)
        .map(|word| {
            let word = &word[..word.len() - 1];
            String::from_utf8(word.to_vec())
                .map(OsString::from)
                .map_err(|cause| {
                    format!("the entry's arguments in its envelope are not UTF-8: {cause}")
                })
        })
        .collect::<Result<Vec<OsString>, String>>()?;
    let piped = envelope
        .stdin
        .as_deref()
        .map(|encoded| decode("piped input", encoded))
        .transpose()?;
    Ok((args, piped))
}

/// The arguments a prompt is rendered with: none, or the JSON object a file
/// or standard input holds.
fn prompt_arguments(source: Option<&str>) -> Result<Option<Vec<u8>>, String> {
    let Some(source) = source else {
        return Ok(None);
    };
    let input: Box<dyn Read> = if source == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(File::open(source).map_err(|cause| format!("--args-file {source}: {cause}"))?)
    };
    let mut bytes = Vec::new();
    input
        .take(MAX_TOOL_INPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|cause| format!("--args-file {source}: {cause}"))?;
    if bytes.len() > MAX_TOOL_INPUT {
        return Err(format!(
            "--args-file {source} is over the 8 MiB limit of prompt arguments"
        ));
    }
    serde_json::from_slice::<Map<String, Value>>(&bytes)
        .map_err(|cause| format!("--args-file {source} is not a JSON object: {cause}"))?;
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests;
