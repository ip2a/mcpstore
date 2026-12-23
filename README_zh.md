<h4 align="right">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</h4>

<p align="center">
  <img src="docs/assets/images/logo.png" width="128" alt="mcpstore logo">
</p>

<h1 align="center">mcpstore</h1>

<p align="center">
  <strong>基于 Rust 构建的 MCP 管理</strong><br>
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

## 为什么使用 mcpstore

mcpstore 采用 Rust 构建，独立管理 MCP 服务的完整生命周期，支持跨设备部署、按作用域分组及多 Agent 共享。无需改动上游服务，即可精细控制工具的可见性，重定义工具名称、描述与参数说明。内置 mcpfs，将 MCP 工具与资源映射为可执行脚本和文件，支持原生 Shell 管道编排与流程复用，降低模型上下文开销。

## 快速开始

```bash
npm install -g ip2a@mcpstore
```

or

```bash
curl -fsSL https://raw.githubusercontent.com/ip2a/mcpstore/main/install.sh | bash
```

想用代码集成？→ [通过 SDK 使用](#sdk-使用)



## CLI 使用

通过 CLI 管理 MCP 服务与运行状态。

添加、连接、重启或删除服务：

```bash
mcpstore add wiki https://example.com/mcp
mcpstore list
```

或打开 Web UI：

```bash
mcpstore web
```

## 桌面应用（Beta）

[下载桌面应用](https://github.com/ip2a/mcpstore/releases/latest)（macOS、Windows、Linux）

mcpstore 独立管理 MCP 服务的启动与重启。你可以把资源占用较高的服务部署在工作站上，关掉笔记本上的 Agent，服务仍能继续运行。

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/img/service-config-options.png" width="100%" alt="MCP 服务的启动策略与重启策略">
</p>

服务只需配置一次，就能按用途分到不同的作用域。

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/img/scope-detail.png" width="100%" alt="作用域详情与已分配的 MCP 服务">
</p>

无需改动上游服务，就能隐藏不需要的工具，改写工具名称、描述和参数说明。

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/img/tool-edit-editing.png" width="100%" alt="Apifox 的 deleteMethod 工具说明编辑入口与参数列表">
</p>

通过 [mcpfs](docs/mcpstore-fs.md)，工具变成可执行脚本，资源变成文件。Agent 可以用 Shell 管道串联工具，让中间结果直接在命令间传递，只把需要的数据带回上下文。

<p align="center">
  <img src="https://raw.githubusercontent.com/wiki/ip2a/mcpstore/img/mcpfs-published-directory.png" width="100%" alt="mcpfs 发布的作用域目录与资源文件">
</p>


## SDK 使用

通过 Python SDK 或 Rust Lib 将 mcpstore 集成到自己的应用中。

<details>
<summary><strong>Python</strong></summary>

### 安装

```bash
pip install mcpstore
```

### 快速上手

初始化 `store`：

```python
from mcpstore import MCPStore

store = MCPStore.setup_store()
```

通过 `store.for_store()` 管理全局作用域内的 MCP 服务和工具。

#### 添加第一个服务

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


#### 转换为 LangChain 工具并使用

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
agent = create_agent(model=llm, tools=tools, system_prompt="你是一个助手")
events = agent.invoke({
    "messages": [{"role": "user", "content": "mcpstore 怎么添加服务？"}]
})
print(events)
```

| 框架 | 获取工具 |
| --- | --- |
| LangChain | `tools = store.for_store().for_langchain().list_tools()` |
| LangGraph | `tools = store.for_store().for_langgraph().list_tools()` |
| OpenAI | `tools = store.for_store().for_openai().list_tools()` |
| AutoGen | `tools = store.for_store().for_autogen().list_tools()` |
| CrewAI | `tools = store.for_store().for_crewai().list_tools()` |
| LlamaIndex | `tools = store.for_store().for_llamaindex().list_tools()` |


#### 为 Agent 分组

使用 `for_agent(agent_id)` 为不同 Agent 建立独立作用域：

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

### 安装

```bash
cargo add mcpstore
```

### 快速上手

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

欢迎通过 Issues 提交问题与建议。
