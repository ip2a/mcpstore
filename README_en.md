<h4 align="right">
  <strong>English</strong> | <a href="README_zh.md">简体中文</a>
</h4>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/brand/mark-dark.svg">
    <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/brand/mark.svg" width="128" height="128" alt="mcpstore logo">
  </picture>
</p>

<h1 align="center">mcpstore</h1>

<p align="center">
  <strong>MCP management, built with Rust</strong><br>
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

## Why mcpstore

mcpstore is built with Rust and independently manages the full lifecycle of MCP services. It supports cross-device deployment, scope-based grouping, and multi-agent sharing. Without changing upstream services, you can fine-tune tool visibility and redefine tool names, descriptions, and parameter docs. Built-in mcpfs maps MCP tools and resources to executable scripts and files, so you can compose native Shell pipelines and reuse workflows while reducing model context overhead.

## Quick Start

```bash
npm install -g ip2a@mcpstore
```

or

```bash
curl -fsSL https://raw.githubusercontent.com/ip2a/mcpstore/main/install.sh | bash
```

Prefer code integration? → [Use the SDK](#sdk-usage)



## CLI Usage

Manage MCP services and runtime state from the CLI.

Add, connect, restart, or remove services:

```bash
mcpstore add wiki https://example.com/mcp
mcpstore list
```

Or open the Web UI:

```bash
mcpstore web
```

## Desktop App (Beta)


Hand MCP services over to mcpstore. Even after you quit the Agent, the services keep running.

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/img/home-app.png" width="100%" alt="mcpstore home dashboard showing call trends and active hours">
</p>

Configure a service once, then assign it to different scopes by Agent or work context. For example, Codex and a development environment both share Context7; Codex also gets Cloudflare Docs, while Development gets Git.

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/demo/scope-sharing.gif" width="100%" alt="Switch between Codex and Development scopes to compare two service sets">
</p>

Without changing upstream services, you can hide tools, rename them, edit parameter docs, and put team conventions into tool descriptions—for example, “when no timezone is specified, use London time.”

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/demo/tool-edit.gif" width="100%" alt="Edit and save the get_current_time tool description, telling the Agent to use Europe/London when no timezone is specified">
</p>

After a rename, the gateway maps the new name the Agent calls back to the upstream original. Open call history to see both names, the result, and response latency.

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/demo/gateway-calls.gif" width="100%" alt="View the time tool description in the Claude scope, and the find_library to resolve-library-id name mapping in the Codex scope">
</p>

With [mcpfs](docs/mcpstore-fs.md), tools become executable scripts and resources become files. Agents can chain tools with Shell pipelines so intermediate results pass between commands, and only the data you need returns to the context.

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/img/mcpfs-published-directory.png" width="100%" alt="mcpfs published scope directory and resource files">
</p>


## SDK Usage

Integrate mcpstore into your app with the Python SDK or the Rust library.

<details>
<summary><strong>Python</strong></summary>

### Install

```bash
pip install mcpstore
```

### Quick start

Initialize `store`:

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

Use `for_agent(agent_id)` to create an independent scope for each Agent:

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

### Quick start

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

## Star History

<div align="center">

[![Star History Chart](https://api.star-history.com/svg?repos=ip2a/mcpstore&type=Date)](https://star-history.com/#ip2a/mcpstore&Date)

</div>

---

Issues and suggestions are welcome via GitHub Issues.
