use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use mcpstore::ScopeRef;
use serde_json::{json, Value};

use super::super::{binding, PublishArgs, ScopeArg};
use super::*;
use crate::gateway::{
    catalog_digest, encode_fs_binding, FsBinding, FsCatalog, FsItem, FS_BINDING_HEADER,
};

/// One request the mount served: its method, its params, the surface it
/// asserted and the raw body its arguments came in as.
type Request = (String, Value, Option<String>, Vec<u8>);

fn store() -> FsBinding {
    FsBinding {
        scope: ScopeRef::Store,
        client_id: None,
    }
}

/// The name a tool entry has on disk: a PowerShell script on Windows.
fn tool(path: &str) -> String {
    format!("{path}{}", publish::TOOL_SUFFIX)
}

fn search() -> &'static str {
    publish::SEARCH
}

fn words(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// The arguments of `greet`, as a mount advertises them.
fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string", "description": "Who to greet." },
            "times": { "type": "integer" },
            "on": { "type": "boolean" },
            "nested": { "type": "object" }
        },
        "required": [],
        "additionalProperties": false
    })
}

/// `alpha` serves a tool with parameters, a tool without any, a readme and a
/// prompt. Catalog order: by kind, then key.
fn catalog(binding: FsBinding) -> FsCatalog {
    let items = vec![
        FsItem {
            kind: FsKind::Tool,
            key: "greet".into(),
            display_services: vec!["alpha".into()],
            layout_key: "greet".into(),
            descriptor: json!({
                "name": "greet",
                "description": "Greet a caller.\nBy name.",
                "inputSchema": schema(),
            }),
        },
        FsItem {
            kind: FsKind::Tool,
            key: "ping".into(),
            display_services: vec!["alpha".into()],
            layout_key: "ping".into(),
            descriptor: json!({
                "name": "ping",
                "description": "Answer with a hello.",
                "inputSchema": { "type": "object", "properties": {} },
            }),
        },
        FsItem {
            kind: FsKind::Resource,
            key: "docs://readme".into(),
            display_services: vec!["alpha".into()],
            layout_key: "docs://readme".into(),
            descriptor: json!({
                "uri": "docs://readme",
                "name": "readme",
                "description": "Read me.",
                "mimeType": "text/plain",
            }),
        },
        FsItem {
            kind: FsKind::Prompt,
            key: "explain".into(),
            display_services: vec!["alpha".into()],
            layout_key: "explain".into(),
            descriptor: json!({
                "name": "explain",
                "description": "Explain a topic",
                "arguments": [{ "name": "topic", "description": "The topic" }],
            }),
        },
    ];
    let services = vec!["alpha".to_owned()];
    FsCatalog {
        digest: catalog_digest(&binding, &services, &items).unwrap(),
        binding,
        services,
        items,
        degraded: Vec::new(),
    }
}

#[derive(Clone)]
struct Serve {
    /// The surface the mount serves now; a test may move it.
    served: Arc<Mutex<FsBinding>>,
    requests: Arc<Mutex<Vec<Request>>>,
}

/// The gateway's binding guard, then the answer to one request.
async fn mount(State(serve): State<Serve>, headers: HeaderMap, body: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&body).unwrap();
    let method = request["method"].as_str().unwrap().to_owned();
    let asserted = headers
        .get(FS_BINDING_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    serve.requests.lock().unwrap().push((
        method.clone(),
        request["params"].clone(),
        asserted.clone(),
        body.to_vec(),
    ));
    let served = encode_fs_binding(&serve.served.lock().unwrap()).unwrap();
    if asserted.as_deref() != Some(served.as_str()) {
        return (
            StatusCode::PRECONDITION_FAILED,
            Json(json!({ "error": {
                "code": "fs_binding_mismatch",
                "message": "this request is bound to another surface",
            } })),
        )
            .into_response();
    }
    let result = match method.as_str() {
        "tools/call" => {
            let arguments = &request["params"]["arguments"];
            if arguments.get("fail").is_some() {
                json!({ "content": [{ "type": "text", "text": "boom" }], "isError": true })
            } else if arguments.get("pending").is_some() {
                // The gateway's own envelope for a call it stopped waiting for.
                json!({ "content": [{
                    "type": "text",
                    "text": serde_json::to_string(&json!({
                        "code": "call_timed_out",
                        "message": "gateway tool-call budget expired while the upstream call was pending",
                        "retryable": false,
                        "hint": "the upstream call did not finish; retrying may help",
                    })).unwrap(),
                }], "isError": true })
            } else if let Some(structured) = arguments.get("structured") {
                json!({ "content": [], "structuredContent": structured })
            } else if let Some(Value::String(text)) = arguments.get("text") {
                json!({ "content": [{ "type": "text", "text": text }] })
            } else if let Some(parts) = arguments.get("parts") {
                json!({ "content": parts })
            } else {
                json!({ "content": [{
                    "type": "text",
                    "text": format!("Hello, {}!", arguments["name"].as_str().unwrap_or("")),
                }] })
            }
        }
        "prompts/get" => json!({
            "description": "Explain a topic",
            "messages": [{
                "role": "user",
                "content": {
                    "type": "text",
                    "text": format!(
                        "Explain {}.",
                        request["params"]["arguments"]["topic"]
                            .as_str()
                            .unwrap_or("anything")
                    ),
                },
            }],
        }),
        "resources/read" => json!({
            "contents": [{
                "uri": request["params"]["uri"],
                "mimeType": "text/plain",
                "text": "Read me.",
            }],
        }),
        other => panic!("the entry called {other}"),
    };
    Json(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })).into_response()
}

async fn catalog_route(State(serve): State<Serve>) -> Json<FsCatalog> {
    Json(catalog(serve.served.lock().unwrap().clone()))
}

/// A directory published from a mount this process serves.
struct Fixture {
    registry: Registry,
    /// The published directory, as the registry spells it.
    root: PathBuf,
    scratch: PathBuf,
    served: Arc<Mutex<FsBinding>>,
    log: Arc<Mutex<Vec<Request>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    /// Run an entry with nothing behind its words but an empty pipeline, as
    /// tests need it. This process's own standard input is never read here: an
    /// entry that reads one is run through the real binary.
    async fn run(&self, path: &str, args: &[&str]) -> Result<Outcome, String> {
        self.piped(path, args, &[]).await
    }

    /// Run an entry with what a pipeline sent into it behind its words.
    async fn piped(&self, path: &str, args: &[&str], stdin: &[u8]) -> Result<Outcome, String> {
        invoke_in(
            &self.registry,
            self.entry(path),
            Piped::Pipeline(stdin.to_vec()),
            words(args),
            false,
        )
        .await
    }

    /// An entry of the published directory.
    fn entry(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    /// The registration that published the directory.
    fn registration(&self) -> Binding {
        self.registry.read().unwrap().remove(0)
    }

    /// A registry of this machine that holds the published directory under
    /// another registration.
    fn registry_holding(&self, registration: Binding) -> Registry {
        let registry = Registry::at(&self.scratch.join(binding::new_id())).unwrap();
        registry.write(&[registration]).unwrap();
        registry
    }

    /// The requests the mount served so far.
    fn requests(&self) -> Vec<Request> {
        self.log.lock().unwrap().clone()
    }

    /// The last request the mount served.
    fn last(&self) -> Request {
        self.requests().pop().expect("the mount was called")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = fs::remove_dir_all(&self.scratch);
    }
}

async fn published() -> Fixture {
    let serve = Serve {
        served: Arc::new(Mutex::new(store())),
        requests: Arc::default(),
    };
    let router = Router::new()
        .route("/mcp/fs-catalog", post(catalog_route))
        .route("/mcp", post(mount))
        .with_state(serve.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let scratch = std::env::temp_dir().join(format!(
        "mcpstore-fs-driver-{}-{}",
        std::process::id(),
        binding::new_id()
    ));
    let registry = Registry::at(&scratch.join("registry")).unwrap();
    let out = scratch.join("scope-fs");
    publish::publish(
        PublishArgs {
            scope: ScopeArg::Store,
            agent: None,
            mount: format!("{url}/mcp"),
            out: Some(out),
            resources: Vec::new(),
            max_resource_bytes: None,
            max_total_bytes: None,
            token_env: None,
        },
        &registry,
    )
    .await
    .unwrap();
    let root = registry.read().unwrap().remove(0).root;
    // Publishing read the resources; what follows is the entries' traffic.
    serve.requests.lock().unwrap().clear();
    Fixture {
        registry,
        root,
        scratch,
        served: serve.served,
        log: serve.requests,
        server,
    }
}

/// Call `greet` with one JSON object, behind `flags`.
async fn json_call(fixture: &Fixture, flags: &[&str], arguments: Value) -> Result<Outcome, String> {
    let object = arguments.to_string();
    let mut form = flags.to_vec();
    form.push(object.as_str());
    fixture.run(&tool("tools/greet"), &form).await
}

#[tokio::test]
async fn an_entry_calls_the_public_tool_of_its_mount() {
    let fixture = published().await;
    let asserted = encode_fs_binding(&store()).unwrap();
    let expected = json!({"name": "greet", "arguments": {"name": "Ann", "times": 2, "on": true}});

    // Every form of one call, as a Windows entry and a direct `fs invoke`
    // hand it over.
    for form in [
        vec!["--name=Ann", "--times", "2", "--on"],
        vec!["--name", "Ann", "--times=2", "--on=true"],
        vec!["--on", "--pretty=false", "--times", "2", "--name=Ann"],
        vec!["{\"name\":\"Ann\",\"times\":2,\"on\":true}"],
        vec!["--", "{\"name\":\"Ann\",\"times\":2,\"on\":true}"],
    ] {
        assert_eq!(
            fixture.run(&tool("tools/greet"), &form).await.unwrap(),
            Outcome::Done(b"Hello, Ann!".to_vec()),
            "{form:?}"
        );
        let (method, params, binding, _) = fixture.last();
        assert_eq!(
            (method.as_str(), binding.as_deref()),
            ("tools/call", Some(asserted.as_str())),
            "{form:?}"
        );
        assert_eq!(params, expected, "{form:?}");
    }

    // What the Bash entry hands over, and a JSON object read from what a
    // pipeline sent into a Windows entry.
    for (form, stdin) in [
        (
            vec![
                "--fields", "name", "string", "Ann", "times", "integer", "2", "on", "boolean",
                "true",
            ],
            None,
        ),
        (vec!["{\"name\":\"Ann\",\"times\":2,\"on\":true}"], None),
        (
            vec!["-"],
            Some(b"{\"name\":\"Ann\",\"times\":2,\"on\":true}".to_vec()),
        ),
    ] {
        let outcome = match stdin {
            None => {
                invoke_in(
                    &fixture.registry,
                    fixture.entry(&tool("tools/greet")),
                    Piped::Process,
                    words(&form),
                    true,
                )
                .await
            }
            Some(stdin) => fixture.piped(&tool("tools/greet"), &form, &stdin).await,
        }
        .unwrap();
        assert_eq!(outcome, Outcome::Done(b"Hello, Ann!".to_vec()), "{form:?}");
        assert_eq!(fixture.last().1, expected, "{form:?}");
    }

    // The service's own entry is the same public tool.
    assert_eq!(
        fixture
            .run(&tool("alpha/tools/greet"), &["--name=Ann"])
            .await
            .unwrap(),
        Outcome::Done(b"Hello, Ann!".to_vec())
    );
    assert_eq!(
        fixture.last().1,
        json!({"name": "greet", "arguments": {"name": "Ann"}})
    );

    // Arguments reach the mount as the bytes they were written as.
    let (_, _, _, body) = fixture.last();
    assert!(String::from_utf8(body)
        .unwrap()
        .contains(r#""arguments":{"name":"Ann"}"#),);
    assert_eq!(
        json_call(
            &fixture,
            &[],
            json!({"name": "Ann", "times": 123456789012345678u64})
        )
        .await
        .unwrap(),
        Outcome::Done(b"Hello, Ann!".to_vec())
    );
    let (_, params, _, body) = fixture.last();
    assert_eq!(params["arguments"]["times"], 123456789012345678u64);
    assert!(String::from_utf8(body)
        .unwrap()
        .contains(r#""arguments":{"name":"Ann","times":123456789012345678}"#),);

    // A tool that declares no parameters is called with `{}` when it is
    // given nothing.
    assert_eq!(
        fixture.run(&tool("tools/ping"), &[]).await.unwrap(),
        Outcome::Done(b"Hello, !".to_vec())
    );
    assert_eq!(fixture.last().1, json!({"name": "ping", "arguments": {}}));

    // Standard input is the arguments.
    assert_eq!(
        fixture
            .piped(&tool("tools/ping"), &[], b"{\"name\":\"Bea\"}\n")
            .await
            .unwrap(),
        Outcome::Done(b"Hello, Bea!".to_vec())
    );
    assert_eq!(
        fixture
            .piped(&tool("tools/greet"), &[], b"{\"name\":\"Cy\"}\n")
            .await
            .unwrap(),
        Outcome::Done(b"Hello, Cy!".to_vec())
    );
    // Empty standard input is `{}` only for a tool that declares no
    // parameters.
    assert_eq!(
        fixture.piped(&tool("tools/ping"), &[], b"").await.unwrap(),
        Outcome::Done(b"Hello, !".to_vec())
    );
    for form in [vec![], vec!["-"]] {
        assert_eq!(
            fixture
                .piped(&tool("tools/greet"), &form, b" \n")
                .await
                .unwrap(),
            Outcome::Misused(format!(
                "expected a JSON object on stdin; use {{}} for a call with no arguments\n{ADVICE}\n"
            )),
            "{form:?}"
        );
    }
    assert!(fixture
        .requests()
        .iter()
        .all(|(method, _, _, _)| method == "tools/call"));
}

#[tokio::test]
async fn the_result_is_what_the_wire_states() {
    let fixture = published().await;

    // One unannotated text block is its text, verbatim.
    let text =
        "line 1\nline 2 \"quotes\" 'apostrophes' \\ backslash\ttab\n中文 \u{1F600} \u{7} bell\n";
    assert_eq!(
        json_call(&fixture, &[], json!({"name": "x", "text": text}))
            .await
            .unwrap(),
        Outcome::Done(text.as_bytes().to_vec())
    );
    // Any other content is the array, as one compact JSON line.
    let parts = json!([
        { "type": "text", "text": "a" },
        { "type": "image", "data": "AA==", "mimeType": "image/png" }
    ]);
    assert_eq!(
        json_call(&fixture, &[], json!({"name": "x", "parts": parts}))
            .await
            .unwrap(),
        Outcome::Done(json_line(&parts, false).unwrap())
    );
    let annotated =
        json!([{ "type": "text", "text": "a", "annotations": { "audience": ["user"] } }]);
    assert_eq!(
        json_call(&fixture, &[], json!({"name": "x", "parts": annotated}))
            .await
            .unwrap(),
        Outcome::Done(json_line(&annotated, false).unwrap())
    );
    // `structuredContent` is its value, an explicit null included.
    assert_eq!(
        json_call(
            &fixture,
            &[],
            json!({"name": "x", "structured": {"nested": [1, "two"]}})
        )
        .await
        .unwrap(),
        Outcome::Done(b"{\"nested\":[1,\"two\"]}\n".to_vec())
    );
    assert_eq!(
        json_call(&fixture, &[], json!({"name": "x", "structured": null}))
            .await
            .unwrap(),
        Outcome::Done(b"null\n".to_vec())
    );
    // `--pretty` indents JSON and leaves text alone.
    assert_eq!(
        json_call(
            &fixture,
            &["--pretty"],
            json!({"name": "x", "structured": {"n": 12}})
        )
        .await
        .unwrap(),
        Outcome::Done(b"{\n  \"n\": 12\n}\n".to_vec())
    );
    assert_eq!(
        json_call(
            &fixture,
            &["--pretty"],
            json!({"name": "x", "text": "plain"})
        )
        .await
        .unwrap(),
        Outcome::Done(b"plain".to_vec())
    );
}

#[tokio::test]
async fn a_call_that_did_not_come_back_is_not_made_twice() {
    let fixture = published().await;

    // A tool that reports an error: its whole result on stdout, exit 1.
    let refused = json!({ "content": [{ "type": "text", "text": "boom" }], "isError": true });
    assert_eq!(
        json_call(&fixture, &[], json!({"fail": true}))
            .await
            .unwrap(),
        Outcome::ToolFailed {
            bytes: json_line(&refused, false).unwrap(),
            pending: None,
        }
    );
    assert_eq!(fixture.requests().len(), 1);

    // The gateway stopped waiting while the tool was running: the result on
    // stdout as it came, and stderr says the tool may have run.
    let left = json_call(&fixture, &[], json!({"pending": true}))
        .await
        .unwrap();
    let Outcome::ToolFailed { bytes, pending } = &left else {
        panic!("a call the gateway gave up on is a failed tool: {left:?}");
    };
    assert_eq!(
        serde_json::from_slice::<Value>(bytes).unwrap()["content"][0]["text"]
            .as_str()
            .unwrap(),
        "{\"code\":\"call_timed_out\",\"message\":\"gateway tool-call budget expired while the \
         upstream call was pending\",\"retryable\":false,\"hint\":\"the upstream call did not \
         finish; retrying may help\"}"
    );
    assert_eq!(
        pending.as_deref(),
        Some(
            format!(
                "{}: the tool may already have run: check its effect before calling it again",
                fixture.entry(&tool("tools/greet")).display()
            )
            .as_str()
        )
    );
    assert_eq!(fixture.requests().len(), 2);

    // The mount gone: exit 1, one attempt.
    let registration = fixture.registration();
    let offline = fixture.registry_holding(Binding {
        origin: "http://127.0.0.1:9".into(),
        ..registration.clone()
    });
    let entry = fixture.entry(&tool("tools/greet"));
    let error = invoke_in(
        &offline,
        entry.clone(),
        Piped::Process,
        words(&["--name=Ann"]),
        false,
    )
    .await
    .unwrap_err();
    assert!(
        error.starts_with(&format!(
            "{}: the mount could not be reached: ",
            entry.display()
        )),
        "{error}"
    );
    assert_eq!(fixture.requests().len(), 2);

    // The mount re-pointed at another surface after the directory was
    // published: refused before the tool is reached.
    *fixture.served.lock().unwrap() = FsBinding {
        scope: ScopeRef::Agent {
            agent_id: "research".into(),
        },
        client_id: None,
    };
    let error = fixture
        .run(&tool("tools/greet"), &["--name=Ann"])
        .await
        .unwrap_err();
    assert_eq!(
        error,
        format!(
            "{}: the mount refused the request (fs_binding_mismatch, HTTP 412): this request is \
             bound to another surface",
            entry.display()
        )
    );
    assert_eq!(fixture.requests().len(), 3);

    // A timeout leaves open whether the call was carried out.
    assert_eq!(
        failed(Path::new("tools/greet"), MountError::TimedOut, "tool"),
        format!(
            "tools/greet: {}; the tool may already have run: check its effect before calling it \
             again",
            MountError::TimedOut
        )
    );
}

#[tokio::test]
async fn what_is_not_a_tool_of_a_registered_directory_does_not_run() {
    let fixture = published().await;
    let entry = fixture.entry(&tool("tools/greet"));

    // Outside every published directory.
    let elsewhere = fixture.scratch.join("elsewhere/tools/greet");
    let mut refused = vec![(
        invoke_in(
            &fixture.registry,
            elsewhere.clone(),
            Piped::Process,
            words(&["--name=Ann"]),
            false,
        )
        .await
        .unwrap(),
        format!("{}: {NOT_PUBLISHED}\n", elsewhere.display()),
    )];
    // A prompt, published data, the search entry and a service directory.
    for (path, reason) in [
        (
            "prompts/explain.json",
            "holds a prompt definition, not a tool. Render it with `mcpstore fs render`.",
        ),
        (
            "resources/docs/readme",
            "is published data, not a tool. Read it as a file.",
        ),
        (
            search(),
            "is the search entry of its directory. Run it with a query.",
        ),
        (
            "tools",
            "is not an entry its directory published. Run the directory's search entry to list \
             what it published.",
        ),
    ] {
        refused.push((
            fixture.run(path, &["--name=Ann"]).await.unwrap(),
            format!("{}: this file {reason}\n", fixture.entry(path).display()),
        ));
    }
    for (outcome, expected) in refused.drain(..) {
        assert_eq!(outcome, Outcome::Misused(expected));
    }
    assert!(fixture.requests().is_empty());

    // The same files held by another registration are not this machine's
    // directory, nor are they when the registration moved to another surface.
    let registration = fixture.registration();
    let copied = fixture.registry_holding(Binding {
        id: "another".into(),
        ..registration.clone()
    });
    let error = invoke_in(
        &copied,
        entry.clone(),
        Piped::Process,
        words(&["--name=Ann"]),
        false,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error,
        format!(
            "{} holds a directory of registration {}, not of the one this machine holds for it \
             (another); publish the directory again",
            fixture.root.display(),
            registration.id
        )
    );
    let moved = fixture.registry_holding(Binding {
        binding: FsBinding {
            scope: ScopeRef::Agent {
                agent_id: "research".into(),
            },
            client_id: None,
        },
        ..registration
    });
    let error = invoke_in(&moved, entry, Piped::Process, words(&["--name=Ann"]), false)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        format!(
            "{} was published for the store scope, not for the agent:research scope the registry \
             holds; publish the directory again",
            fixture.root.display()
        )
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn an_entry_of_a_registered_directory_that_is_not_on_disk_names_the_refresh() {
    let fixture = published().await;
    // A refresh stopped between its two renames: the registration names the
    // directory, and nothing is on disk there.
    fs::rename(&fixture.root, fixture.scratch.join("set-aside")).unwrap();
    let said = |entry: &Path| {
        format!(
            "{}: is inside {}, which this machine published and which is not on disk now. Run \
             `mcpstore fs refresh --root {}`: it finishes a refresh that stopped between its two \
             renames\n",
            entry.display(),
            fixture.root.display(),
            fixture.root.display()
        )
    };
    let entry = fixture.entry(&tool("tools/greet"));
    assert_eq!(
        fixture
            .run(&tool("tools/greet"), &["--name=Ann"])
            .await
            .unwrap(),
        Outcome::Misused(said(&entry))
    );
    // The same directory, spelled as its unresolved parent spells it.
    let unresolved = fixture.scratch.join("scope-fs/tools/greet");
    assert_eq!(
        invoke_in(
            &fixture.registry,
            unresolved.clone(),
            Piped::Process,
            words(&["--name=Ann"]),
            false
        )
        .await
        .unwrap(),
        Outcome::Misused(said(&unresolved))
    );
    let prompt = fixture.entry("prompts/explain.json");
    assert_eq!(
        render_in(&fixture.registry, prompt.clone(), false, None)
            .await
            .unwrap(),
        Outcome::Misused(said(&prompt))
    );
    // Anywhere else, the directory it is in was never published here.
    let elsewhere = fixture.scratch.join("elsewhere/tools/greet");
    assert_eq!(
        invoke_in(
            &fixture.registry,
            elsewhere.clone(),
            Piped::Process,
            words(&["--name=Ann"]),
            false
        )
        .await
        .unwrap(),
        Outcome::Misused(format!("{}: {NOT_PUBLISHED}\n", elsewhere.display()))
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn an_entry_that_is_not_on_disk_inside_a_published_directory_names_the_search_entry() {
    let fixture = published().await;
    let said = |entry: &Path| {
        format!(
            "{}: no such entry in {}. Run the directory's search entry to list what it \
             published\n",
            entry.display(),
            fixture.root.display()
        )
    };
    // Misspelt, below a directory that is not there, and by the unresolved
    // spelling of its parent. On Windows a tool named without `.ps1` is among
    // these.
    for path in [
        fixture.entry(&tool("tools/gret")),
        fixture.entry(&tool("tools/nope/greet")),
        fixture.scratch.join("scope-fs").join(tool("tools/gret")),
    ] {
        assert_eq!(
            invoke_in(
                &fixture.registry,
                path.clone(),
                Piped::Process,
                words(&["--name=Ann"]),
                false
            )
            .await
            .unwrap(),
            Outcome::Misused(said(&path)),
            "{}",
            path.display()
        );
    }
    // A prompt that is not there is said the same way.
    let prompt = fixture.entry("prompts/nope.json");
    assert_eq!(
        render_in(&fixture.registry, prompt.clone(), false, None)
            .await
            .unwrap(),
        Outcome::Misused(said(&prompt))
    );

    // Of two published directories, one inside the other, the inner one is
    // what a path under it is in; its directory not being on disk is said,
    // not that the outer one holds no such entry.
    let registration = fixture.registration();
    let inner = fixture.root.join("inner");
    let nested = Registry::at(&fixture.scratch.join(binding::new_id())).unwrap();
    nested
        .write(&[
            registration.clone(),
            Binding {
                root: inner.clone(),
                ..registration
            },
        ])
        .unwrap();
    let path = inner.join(tool("tools/gret"));
    assert_eq!(
        invoke_in(
            &nested,
            path.clone(),
            Piped::Process,
            words(&["--name=Ann"]),
            false
        )
        .await
        .unwrap(),
        Outcome::Misused(format!(
            "{}: is inside {}, which this machine published and which is not on disk now. Run \
             `mcpstore fs refresh --root {}`: it finishes a refresh that stopped between its two \
             renames\n",
            path.display(),
            inner.display(),
            inner.display()
        ))
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn a_prompt_is_rendered_by_its_mount() {
    let fixture = published().await;
    let entry = fixture.entry("prompts/explain.json");
    let rendered = |topic: &str| {
        json!({
            "description": "Explain a topic",
            "messages": [{
                "role": "user",
                "content": { "type": "text", "text": format!("Explain {topic}.") },
            }],
        })
    };
    let args = fixture.scratch.join("args.json");
    fs::write(&args, "{\"topic\":\"fs\"}\n").unwrap();
    let source = args.to_str().unwrap();

    assert_eq!(
        render_in(&fixture.registry, entry.clone(), false, Some(source))
            .await
            .unwrap(),
        Outcome::Done(json_line(&rendered("fs"), false).unwrap())
    );
    let (method, params, binding, _) = fixture.last();
    assert_eq!(
        (method.as_str(), binding.as_deref()),
        (
            "prompts/get",
            Some(encode_fs_binding(&store()).unwrap().as_str())
        )
    );
    assert_eq!(
        params,
        json!({"name": "explain", "arguments": {"topic": "fs"}})
    );

    // Without an arguments file the prompt is asked for without any; the
    // service's own entry is the same prompt.
    assert_eq!(
        render_in(&fixture.registry, entry.clone(), true, None)
            .await
            .unwrap(),
        Outcome::Done(json_line(&rendered("anything"), true).unwrap())
    );
    assert_eq!(fixture.last().1, json!({"name": "explain"}));
    render_in(
        &fixture.registry,
        fixture.entry("alpha/prompts/explain.json"),
        false,
        Some(source),
    )
    .await
    .unwrap();
    assert_eq!(
        fixture.last().1,
        json!({"name": "explain", "arguments": {"topic": "fs"}})
    );

    // Arguments that are not a JSON object are a wrong use; the mount is not
    // asked.
    async fn asked(registry: &binding::Registry, entry: &Path, source: &Path) -> String {
        let outcome = render_in(registry, entry.to_path_buf(), false, source.to_str())
            .await
            .unwrap();
        let Outcome::Misused(text) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(text.ends_with(&format!("\n{RENDER_ADVICE}\n")), "{text}");
        text
    }
    let missing = fixture.scratch.join("missing.json");
    let text = asked(&fixture.registry, &entry, &missing).await;
    // The reason is the operating system's own, for the file that is not there.
    assert_eq!(
        text,
        format!(
            "--args-file {}: {}\n{RENDER_ADVICE}\n",
            missing.display(),
            fs::File::open(&missing).unwrap_err()
        )
    );
    let list = fixture.scratch.join("list.json");
    fs::write(&list, "[1]").unwrap();
    let text = asked(&fixture.registry, &entry, &list).await;
    assert!(
        text.starts_with(&format!(
            "--args-file {} is not a JSON object: invalid type: sequence, expected a map",
            list.display()
        )),
        "{text}"
    );
    assert_eq!(
        render_in(
            &fixture.registry,
            fixture.entry(&tool("tools/greet")),
            false,
            None
        )
        .await
        .unwrap(),
        Outcome::Misused(format!(
            "{}: this file is a tool entry, not a prompt definition.\n{RENDER_ADVICE}\n",
            fixture.entry(&tool("tools/greet")).display()
        ))
    );
    assert_eq!(fixture.requests().len(), 3);
    assert!(fixture
        .requests()
        .iter()
        .all(|(method, _, _, _)| method == "prompts/get"));
}

#[tokio::test]
async fn help_is_the_entrys_own_manual_and_needs_no_mount() {
    let fixture = published().await;
    let manual = manual(&fixture.entry(&tool("tools/greet"))).unwrap();
    let text = String::from_utf8(manual.clone()).unwrap();
    assert!(text.starts_with("NAME\n  greet\n"), "{text}");
    assert!(
        text.contains("\nDESCRIPTION\n  Greet a caller.\n  By name.\n"),
        "{text}"
    );

    assert_eq!(
        fixture
            .run(&tool("tools/greet"), &["--help"])
            .await
            .unwrap(),
        Outcome::Done(manual)
    );
    // Behind `--`, `--help` is the tool's own option: one it does not declare.
    assert_eq!(
        fixture
            .run(&tool("tools/greet"), &["--", "--help=x"])
            .await
            .unwrap(),
        Outcome::Misused(format!("unknown option --help\n{ADVICE}\n"))
    );
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn a_wrong_use_says_what_the_bash_entry_says() {
    let fixture = published().await;
    // An option whose name is not the `name` of the advice's wording, so that
    // the advice is checked to repeat the option it was given.
    let needs = "--times needs a value. Use --times=VALUE for a value starting with --.";
    for (form, message) in [
        (vec!["--help=1"], "--help takes no value."),
        (vec!["--pretty=1"], "--pretty expects true or false."),
        (
            vec!["--pretty", "--pretty", "--times=1"],
            "Duplicate option --pretty.",
        ),
        (vec!["--times"], needs),
        (vec!["--times", "--value"], needs),
        (vec!["--times", "--"], needs),
        (
            vec!["--name"],
            "--name needs a value. Use --name=VALUE for a value starting with --.",
        ),
        (vec!["--nope=1"], "unknown option --nope"),
        (vec!["--Name=Ann"], "unknown option --Name"),
        (vec!["--", "--pretty", "1"], "unknown option --pretty"),
        (
            vec!["--times=1.5"],
            "--times expects a JSON value of type integer",
        ),
        (
            vec!["--on=yes"],
            "--on expects a JSON value of type boolean",
        ),
        (vec!["--name=Ann", "--name=Bea"], "duplicate option --name"),
        (
            vec!["Ann", "Bea"],
            "Pass one JSON object, or use --name VALUE options.",
        ),
        (
            vec!["Ann", "--name=Bea"],
            "Pass one JSON object, or use --name VALUE options.",
        ),
        (
            vec!["--name=Ann", "Bea"],
            "Expected an option of the form --name VALUE or --name=VALUE.",
        ),
        (vec!["--=x"], "Expected a name after --."),
        (vec!["--", "--"], "Expected a name after --."),
        // A word after `--pretty` that is neither true nor false is the
        // tool's own, as in Bash.
        (
            vec!["--pretty", "maybe"],
            "expected a JSON object: expected value at line 1 column 1",
        ),
        (
            vec!["Ann"],
            "expected a JSON object: expected value at line 1 column 1",
        ),
    ] {
        let outcome = fixture.run(&tool("tools/greet"), &form).await.unwrap();
        assert_eq!(
            outcome,
            Outcome::Misused(format!("{message}\n{ADVICE}\n")),
            "{form:?}"
        );
    }
    assert!(fixture.requests().is_empty());
}

/// `separate` on a descriptor: the words the Bash entry hands the driver.
fn separated(input: Value, args: &[&str]) -> Result<(bool, Vec<String>), String> {
    let separated = separate(
        &words(args),
        &tool::hints(&json!({ "inputSchema": input })),
        false,
    )?;
    Ok(match separated {
        Separated::Help => (false, vec!["<help>".to_owned()]),
        Separated::Call { pretty, words } => (
            pretty,
            words
                .iter()
                .map(|word| word.to_string_lossy().into_owned())
                .collect(),
        ),
    })
}

/// `separate` on a descriptor gives these words, with the result indented or
/// not.
fn hands_over(input: Value, args: &[&str], pretty: bool, expected: &[&str]) {
    let (found, words) = separated(input, args).unwrap();
    assert_eq!(found, pretty, "{args:?}");
    assert_eq!(words, expected, "{args:?}");
}

#[test]
fn the_rules_of_the_bash_entry_apply_here() {
    // What an entry was given, whether its result is indented, and the words
    // its Bash version hands the driver.
    let vectors: &[(&[&str], bool, &[&str])] = &[
        (
            &["--name=--value", "--times", "03"],
            false,
            &[
                "--fields", "name", "string", "--value", "times", "integer", "03",
            ],
        ),
        (&["--on"], false, &["--fields", "on", "boolean", "true"]),
        (
            &["--on", "false"],
            false,
            &["--fields", "on", "boolean", "false"],
        ),
        (
            &["--on", "--name=Ann"],
            false,
            &["--fields", "on", "boolean", "true", "name", "string", "Ann"],
        ),
        (&["--name="], false, &["--fields", "name", "string", ""]),
        (&["--on=yes"], false, &["--fields", "on", "boolean", "yes"]),
        (
            &["--name=Ann", "--pretty"],
            true,
            &["--fields", "name", "string", "Ann"],
        ),
        (
            &["--pretty", "--times", "3"],
            true,
            &["--fields", "times", "integer", "3"],
        ),
        (
            &["--pretty", "false", "--times=2"],
            false,
            &["--fields", "times", "integer", "2"],
        ),
        (
            &["--pretty=false", "--times=2"],
            false,
            &["--fields", "times", "integer", "2"],
        ),
        (&["--pretty"], true, &[]),
        (&["--pretty", "false"], false, &[]),
        (&[], false, &[]),
        (&["--"], false, &[]),
        (&["-"], false, &["-"]),
        (&["{}"], false, &["{}"]),
        (&["--", "-"], false, &["-"]),
        (&["--help"], false, &["<help>"]),
    ];
    for (form, pretty, expected) in vectors {
        hands_over(schema(), form, *pretty, expected);
    }

    // A tool's own option that is spelled like a word of the entry's protocol
    // is the tool's: the Bash entry says with `--entry` that its words are
    // its own, so nothing here is guessed from their shape.
    let own = json!({ "type": "object", "properties": {
        "fields": { "type": "string" }, "stdin-or-empty": { "type": "string" }
    } });
    hands_over(
        own.clone(),
        &["--fields", "name"],
        false,
        &["--fields", "fields", "string", "name"],
    );
    hands_over(
        own,
        &["--stdin-or-empty=x"],
        false,
        &["--fields", "stdin-or-empty", "string", "x"],
    );

    // Types the option table states: a union that holds a boolean takes the
    // short form; a name the table cannot type is read by what it looks like.
    let union = json!({ "type": "object", "properties": { "on": { "type": ["boolean", "null"] }, "free": {} } });
    hands_over(
        union.clone(),
        &["--on"],
        false,
        &["--fields", "on", "boolean|null", "true"],
    );
    hands_over(
        union,
        &["--free=1"],
        false,
        &["--fields", "free", "auto", "1"],
    );
    // A composed schema keeps its typed fields and refuses the others.
    let composed =
        json!({ "type": "object", "properties": { "name": { "type": "string" } }, "anyOf": [{}] });
    hands_over(
        composed.clone(),
        &["--name=Ann"],
        false,
        &["--fields", "name", "string", "Ann"],
    );
    assert_eq!(
        separated(composed, &["--other=1"]),
        Err("Cannot infer the type of --other. Pass a JSON object on stdin or as a positional argument.".to_owned())
    );
    // An option table too large to advertise is not used.
    let mut wide = json!({ "type": "object", "properties": {} });
    for index in 0..2000 {
        wide["properties"][format!("option{index}")] = json!({ "type": "string" });
    }
    assert!(separated(wide, &["--option0=x"])
        .unwrap_err()
        .starts_with("Cannot infer the type of --option0."));
}

#[test]
fn an_envelope_is_the_words_and_the_piped_bytes_of_an_entry() {
    use base64::Engine as _;

    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let written = |args: &[&str], stdin: Option<&[u8]>| {
        // Each word ends in a NUL, so one empty word is not no word at all.
        let args = encode(
            args.iter()
                .map(|word| format!("{word}\0"))
                .collect::<String>()
                .as_bytes(),
        );
        format!(
            "{{\"args\":\"{args}\",\"stdin\":{}}}",
            stdin.map_or("null".to_owned(), |stdin| format!("\"{}\"", encode(stdin)))
        )
    };
    let read = |text: &str| envelope(&mut text.as_bytes());
    assert_eq!(
        read(&written(&["--name=Ann", "--times", "2"], None)).unwrap(),
        (words(&["--name=Ann", "--times", "2"]), None)
    );
    assert_eq!(read(&written(&[], None)).unwrap(), (Vec::new(), None));
    assert_eq!(read(&written(&[""], None)).unwrap(), (words(&[""]), None));
    assert_eq!(
        read(&written(&["-"], Some(b"{\"name\":\"Ann\"}\n"))).unwrap(),
        (words(&["-"]), Some(b"{\"name\":\"Ann\"}\n".to_vec()))
    );
    // Piped input that is empty is still input, not a console.
    assert_eq!(
        read(&written(&[], Some(b""))).unwrap(),
        (Vec::new(), Some(Vec::new()))
    );
    assert_eq!(
        read(&format!(
            "{{\"args\":\"{}\",\"stdin\":null}}",
            encode(b"--name=\xff\0")
        ))
        .unwrap_err()
        .starts_with("the entry's arguments in its envelope are not UTF-8: "),
        true
    );
    assert_eq!(
        read(&format!(
            "{{\"args\":\"{}\",\"stdin\":null}}",
            encode(b"--name=Ann")
        ))
        .unwrap_err(),
        "the entry's arguments in its envelope are not each NUL-terminated"
    );
    assert_eq!(
        read(r#"{"args":"--not-base64","stdin":null}"#)
            .unwrap_err()
            .starts_with("the entry's arguments in its envelope are not base64: "),
        true
    );
    assert_eq!(
        read("not an envelope")
            .unwrap_err()
            .starts_with("the entry's envelope on its pipe is not one: "),
        true
    );
    assert_eq!(
        envelope(&mut io::Cursor::new(vec![b'x'; ENVELOPE_LIMIT + 1])).unwrap_err(),
        format!("the entry's envelope on its pipe is over {ENVELOPE_LIMIT} bytes")
    );
}

/// The pipe a Windows entry names carries its envelope; no pipeline on it
/// leaves the entry's standard input to this process.
#[cfg(unix)]
#[test]
fn an_envelope_is_read_from_the_pipe_the_entry_named() {
    use base64::Engine as _;
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;

    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let over_a_pipe = |stdin: &str| {
        let (reader, mut writer) = io::pipe().unwrap();
        write!(
            writer,
            r#"{{"args":"{}","stdin":{stdin}}}"#,
            encode(b"--name=Ann\0")
        )
        .unwrap();
        drop(writer);
        read_envelope(u64::try_from(reader.as_raw_fd()).unwrap())
    };
    assert_eq!(
        over_a_pipe(&format!("\"{}\"", encode(b"{\"a\":1}\n"))).unwrap(),
        (
            words(&["--name=Ann"]),
            Piped::Pipeline(b"{\"a\":1}\n".to_vec())
        )
    );
    assert_eq!(
        over_a_pipe(&format!("\"{}\"", encode(b""))).unwrap(),
        (words(&["--name=Ann"]), Piped::Pipeline(Vec::new()))
    );
    assert_eq!(
        over_a_pipe("null").unwrap(),
        (words(&["--name=Ann"]), Piped::Process)
    );
    // A number that is no pipe of this process is said, not read.
    assert!(read_envelope(i32::MAX as u64)
        .unwrap_err()
        .starts_with("the entry's pipe 2147483647: "),);
    assert_eq!(
        read_envelope(u64::MAX).unwrap_err(),
        "the entry's pipe 18446744073709551615: not a file descriptor"
    );
}

#[test]
fn an_entry_given_nothing_reads_standard_input_unless_a_console_is_behind_it() {
    // The last lines of `tool.sh`.
    assert_eq!(given_nothing(false, "-").unwrap(), words(&["-"]));
    assert_eq!(
        given_nothing(false, "--stdin-or-empty").unwrap(),
        words(&["--stdin-or-empty"])
    );
    // Behind a console, a tool that declares no parameters sends `{}`.
    assert_eq!(given_nothing(true, "-").unwrap(), words(&["-"]));
    assert_eq!(
        given_nothing(true, "--stdin-or-empty").unwrap(),
        words(&["{}"])
    );
}

#[test]
fn an_entry_is_found_by_the_name_its_directory_spells() {
    let scratch = std::env::temp_dir().join(format!("mcpstore-fs-driver-{}", binding::new_id()));
    fs::create_dir_all(scratch.join("resources/docs")).unwrap();
    fs::write(scratch.join("resources/docs/readme"), "Read me.\n").unwrap();
    let entry = scratch.join("resources/docs/readme");
    assert_eq!(
        resolve_entry(&scratch, &entry).unwrap(),
        "resources/docs/readme"
    );
    assert_eq!(
        resolve_entry(&scratch, &scratch.join("resources/docs/nope"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    let outside = scratch.with_file_name(binding::new_id());
    assert_eq!(
        resolve_entry(&scratch, &outside).unwrap_err().to_string(),
        "the entry is outside the published directory"
    );
    assert_eq!(
        resolve_entry(&scratch, &scratch.join(".."))
            .unwrap_err()
            .to_string(),
        "the entry is not a file"
    );
    fs::remove_dir_all(&scratch).unwrap();
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn an_entry_answers_to_any_case_on_a_directory_that_does() {
    let scratch = std::env::temp_dir().join(format!("mcpstore-fs-driver-{}", binding::new_id()));
    fs::create_dir_all(scratch.join("Tools")).unwrap();
    fs::write(scratch.join("Tools/Greet"), "#!/bin/bash\n").unwrap();
    assert_eq!(
        resolve_entry(&scratch, &scratch.join("tools/greet")).unwrap(),
        "Tools/Greet"
    );
    assert_eq!(
        resolve_entry(&scratch, &scratch.join("tools/nope"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    fs::remove_dir_all(&scratch).unwrap();
}
