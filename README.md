<h4 align="right">
  <strong>English</strong> | <a href="README_zh.md">简体中文</a>
</h4>

<p align="center">
  <img src="docs/assets/images/logo.png" width="128" alt="mcpstore logo">
</p>

<h1 align="center">mcpstore</h1>

<p align="center">
  <strong>Your MCP servers, independent of any agent — installed once, shared everywhere, presented your way.</strong><br>
  <sub>MCP management built with Rust</sub>
</p>

<p align="center">
  <a href="https://github.com/ip2a/mcpstore/releases/latest"><img src="https://img.shields.io/github/v/release/ip2a/mcpstore?color=222222" alt="GitHub Release"></a>
  <a href="https://github.com/ip2a/mcpstore/stargazers"><img src="https://img.shields.io/github/stars/ip2a/mcpstore?color=222222" alt="GitHub stars"></a>
  <a href="https://github.com/ip2a/mcpstore/network/members"><img src="https://img.shields.io/github/forks/ip2a/mcpstore?color=222222" alt="GitHub forks"></a>
  <img src="https://img.shields.io/badge/built_with-Rust-dea584?logo=rust&logoColor=white" alt="Rust">
</p>

<p align="center">
  <a href="https://github.com/ip2a/mcpstore/releases/latest">
    <img src="https://img.shields.io/badge/download-macOS-222222?style=for-the-badge&logo=apple&logoColor=white" alt="Download for macOS">
  </a>
  <a href="https://github.com/ip2a/mcpstore/releases/latest">
    <img src="https://img.shields.io/badge/download-Windows-0078d7?style=for-the-badge&logo=windows&logoColor=white" alt="Download for Windows">
  </a>
  <a href="https://github.com/ip2a/mcpstore/releases/latest">
    <img src="https://img.shields.io/badge/download-Linux-fcc624?style=for-the-badge&logo=linux&logoColor=black" alt="Download for Linux">
  </a>
</p>

<p align="center">
  <img src="./docs/assets/images/overview-home.png" width="100%" alt="mcpstore control plane: services, scopes, agents, gateway, and usage insights">
</p>

## Why mcpstore

Typical MCP setups couple everything to each client: every agent configures its own copy of every server, a server lives and dies with the process that launched it, and whatever the server names or describes its tools is exactly what your agent sees.

mcpstore is a Rust control plane that breaks those couplings:

- **Services outlive agents.** Install a service once into the daemon. Start, crash, or swap agents freely — connections, health checks, failure isolation, and recovery stay managed in one place.
- **One install, every client.** The desktop app, CLI, and Python/Rust SDKs all talk to the same store. Per-agent scopes draw the isolation boundaries you need.
- **Present tools your way.** Rename a tool, rewrite its description, or switch it off — edits project across every entry point, so the catalog your agent sees is the one you curated.
- **Shell-native pipelines.** `mcpstore fs` publishes a scope as a directory of executable tools: `./search` to find one, `--help` to read its manual, pipes to compose calls.

Under the hood it keeps a Kubernetes-style control plane / data plane split, so a resource-constrained host can attach only the data plane and call already-shared MCP services with zero local maintenance.

## See it in action

**Curate what your agent sees.** This tool arrived from an MCP server as `deleteMethod` with a paragraph-long description (left). Rename it, rewrite the description, or switch it off — from then on it answers to whatever you call it (right):

<p align="center">
  <img src="docs/assets/images/tool-edit-before.png" width="49%" alt="a tool exactly as the MCP server shipped it">
  <img src="docs/assets/images/tool-edit-renamed.png" width="49%" alt="the same tool after being renamed and rewritten">
</p>

Call it by the name you gave it — the gateway maps your name back to the real tool at every entry point, and every call is traced end to end:

<p align="center">
  <img src="docs/assets/images/gateway-name-mapping.png" width="100%" alt="gateway trace showing an agent calling a renamed tool and the name being mapped back to the real one">
</p>

**Publish a scope as plain files.** One command turns a scope into a browsable directory of executable tools for scripts and agents:

<p align="center">
  <img src="docs/assets/images/mcpfs-published-directory.png" width="100%" alt="a scope published as a browsable directory of executable tools">
</p>

## Quick Start

```bash
npm install -g ip2a@mcpstore
```

or

```bash
curl -fsSL https://raw.githubusercontent.com/ip2a/mcpstore/main/install.sh | bash
```

Prefer code integration? → [Use via SDK](#sdk-usage)



## CLI Usage

Manage MCP services and runtime state from the CLI. See Quick Start above for installation.

Add, connect, restart, or remove a service:

```bash
mcpstore add wiki https://example.com/mcp
mcpstore list
mcpstore connect wiki
mcpstore remove wiki
```

Inspect local config, or open the Web UI:

```bash
mcpstore config show
mcpstore web
```

Expose an HTTP API:

```bash
mcpstore api --host 127.0.0.1 --port 1820
```

Start a gateway mount, then publish a scope as a directory of executable tools for an agent to run with pipes:

```bash
curl -X POST 'http://127.0.0.1:1820/gateway/start?port=1830&path=/mcp'
mcpstore fs publish --scope store --mount http://127.0.0.1:1830/mcp --out ./store-fs
```

Inside it, `./search` finds a tool, `./tools/<tool> --help` prints its manual and `./tools/<tool> --name value` runs it. `mcpstore fs --help` lists examples for Bash and for Windows PowerShell. See [docs/mcpstore-fs.md](docs/mcpstore-fs.md).

## Desktop App (Beta)

The GUI is the control plane: manage MCP services and tools, inspect parameters, and try invocations. Currently in Beta — download from [GitHub Releases](https://github.com/ip2a/mcpstore/releases/latest).

The desktop app attaches to the local daemon and web panel or starts bundled copies when needed.

**Desktop updates:** In builds with separate update controls, open **Settings → About** or **App updates** in the tray. A manual check never downloads a package. In update details, retry an interrupted download or skip this version. Closing the dialog does not skip it. Downloads continue while the window is hidden, but quitting discards the package. Save work before confirming installation: local connections may be interrupted. If an independently started daemon or panel blocks installation, stop it from its own terminal or service manager, then reopen the app. For manual updates, use the same installer format from Releases.

**Windows 2.3.3:** Save work before checking for updates. This older client may start installation and exit immediately.

## SDK Usage

Integrate mcpstore into your application via the Python SDK or Rust Lib.

<details>
<summary><strong>Python</strong></summary>

### Install

```bash
pip install mcpstore
```

### Quick Start

Initialize a `store`:

```python
from mcpstore import MCPStore

store = MCPStore.setup_store()
```

Use `store.for_store()` to manage MCP services and tools in the global scope.

#### Add your first service

```python
store.for_store().add_service({
    "mcpServers": {
        "mcpstore_wiki": {
            "url": "https://example.com/mcp"
        }
    }
})
store.for_store().wait_service("mcpstore_wiki")
```


#### Convert to LangChain tools and use them

```python
from langchain.agents import create_agent
from langchain_openai import ChatOpenAI

tools = store.for_store().for_langchain().list_tools()

llm = ChatOpenAI(
    temperature=0,
    model="your-model",
    api_key="sk-*****",
    base_url="https://api.xxx.com",
)
agent = create_agent(model=llm, tools=tools, system_prompt="You are an assistant")
events = agent.invoke({
    "messages": [{"role": "user", "content": "How do I add a service in mcpstore?"}]
})
print(events)
```

| Framework | Get tools |
| --- | --- |
| LangChain | `tools = store.for_store().for_langchain().list_tools()` |
| LangGraph | `tools = store.for_store().for_langgraph().list_tools()` |
| OpenAI | `tools = store.for_store().for_openai().list_tools()` |
| AutoGen | `tools = store.for_store().for_autogen().list_tools()` |
| CrewAI | `tools = store.for_store().for_crewai().list_tools()` |
| LlamaIndex | `tools = store.for_store().for_llamaindex().list_tools()` |


#### Group by Agent

Use `for_agent(agent_id)` to create an independent scope per Agent:

```python
store.for_agent("agent1").add_service({
    "name": "mcpstore_wiki",
    "url": "https://example.com/mcp",
})

store.for_agent("agent2").add_service({
    "name": "github",
    "command": "npx",
    "args": ["-y", "@modelcontextprotocol/server-github"]
    },
})

agent1_tools = store.for_agent("agent1").list_tools()
agent2_tools = store.for_agent("agent2").list_tools()
```

</details>

<details>
<summary><strong>Rust</strong></summary>

### Install

```bash
cargo add mcpstore
```

### Quick Start

```rust
use std::time::Duration;

use mcpstore::{McpConfig, MCPStore, Result, ServiceTarget};

#[tokio::main]
async fn main() -> Result<()> {
    let store = MCPStore::setup(None)?;

    store
        .for_store()
        .add_service(McpConfig::from_json_str(
            r#"{"name":"mcpstore_wiki","url":"https://example.com/mcp"}"#,
        )?)
        .await?;

    store
        .for_store()
        .wait_service(
            ServiceTarget::ServiceName("mcpstore_wiki"),
            Duration::from_secs(30),
        )
        .await?;

    let tools = store.for_store().list_tools().await?;
    println!("loaded tools: {}", tools.len());
    Ok(())
}
```


</details>

<details>
<summary><strong>Common APIs</strong></summary>

| Action | Example |
| --- | --- |
| Add service | `store.for_store().add_service(config)` |
| Get service info | `store.for_store().find_service("service_name").info()` |
| Update service | `store.for_store().update_service("service_name", new_config)` |
| Restart service | `store.for_store().restart_service("service_name")` |
| Disconnect service | `store.for_store().disconnect_service("service_name")` |
| Remove service | `store.for_store().remove_service(service_name="service_name")` |
| List services | `store.for_store().list_services()` |
| List tools | `store.for_store().list_tools()` |
| List prompts in current scope | `store.for_store().list_prompts()` |
| Show config | `store.for_store().show_config()` |
| List agents | `store.list_agents()` |

</details>

## Star History

<div align="center">

[![Star History Chart](https://api.star-history.com/svg?repos=ip2a/mcpstore&type=Date)](https://star-history.com/#ip2a/mcpstore&Date)

</div>

---

Issues and suggestions are welcome via GitHub Issues.
