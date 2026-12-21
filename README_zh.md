<h4 align="right">
  <a href="README.md">English</a> | <strong>简体中文</strong>
</h4>

<p align="center">
  <img src="docs/assets/images/logo.png" width="128" alt="mcpstore logo">
</p>

<h1 align="center">mcpstore</h1>

<p align="center">
  <strong>你的 MCP 服务，不必依附任何 agent——装一次、处处共享、按你的方式呈现。</strong><br>
  <sub>基于 Rust 构建的 MCP 管理</sub>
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
  <img src="./docs/assets/images/overview-home.png" width="100%" alt="mcpstore 控制面：服务、作用域、agent、网关与用量洞察">
</p>

## 为什么使用 mcpstore

常见的 MCP 用法把一切都绑在单个客户端上：每个 agent 各配一遍服务；服务跟着拉起它的进程生灭；服务器把工具叫什么名字、写什么描述，你的 agent 就只能看到什么。

mcpstore 用 Rust 做了一个控制面，把这三层耦合拆开：

- **服务比 agent 活得久。** 服务装进 daemon 一次；agent 随便启动、崩溃、更换——连接、健康检查、故障隔离与恢复始终在一处被管理。
- **一次安装，处处可用。** 桌面应用、CLI、Python/Rust SDK 调的都是同一个 store；需要隔离时按 agent 作用域画边界。
- **工具按你的方式呈现。** 改名、改描述、直接关闭——改动在所有入口对称生效，你的 agent 看到的目录就是你策展过的那份。
- **脚本原生管线。** `mcpstore fs` 把 scope 发布成可执行工具的目录：`./search` 查找、`--help` 读手册、管道组合调用。

底层保持 Kubernetes 风格的控制面 / 数据面分离，资源受限的机器可以只挂数据面，免维护调用已共享的 MCP。

## 看看实际效果

**策展你的 agent 看到的世界。** 这个工具刚从 MCP 服务器到达时叫 `deleteMethod`，还附一段长篇说明（左图）。在应用里改名、改描述、或者直接关掉——从这以后它只认你给的名字（右图）：

<p align="center">
  <img src="docs/assets/images/tool-edit-before.png" width="49%" alt="MCP 服务器给的工具原样">
  <img src="docs/assets/images/tool-edit-renamed.png" width="49%" alt="改名改写后的同一个工具">
</p>

然后用你起的名字调用它——网关在所有入口把你的名字映射回真实工具，每次调用都有端到端轨迹：

<p align="center">
  <img src="docs/assets/images/gateway-name-mapping.png" width="100%" alt="网关轨迹：agent 用改名后的工具调用，名字被映射回真实工具">
</p>

**把 scope 发布成普通文件。** 一条命令把作用域变成可浏览的可执行工具目录，供脚本和 agent 使用：

<p align="center">
  <img src="docs/assets/images/mcpfs-published-directory.png" width="100%" alt="scope 发布成的可执行工具目录">
</p>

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

通过 CLI 管理 MCP 服务与运行状态。安装见上方「快速开始」。

添加、连接、重启或删除服务：

```bash
mcpstore add wiki https://example.com/mcp
mcpstore list
mcpstore connect wiki
mcpstore remove wiki
```

查看本地配置，或打开 Web UI：

```bash
mcpstore config show
mcpstore web
```

对外暴露 HTTP API：

```bash
mcpstore api --host 127.0.0.1 --port 1820
```

先启动一个网关挂载，再把一个 scope 发布成可执行工具的目录，供 Agent 用管道组合调用：

```bash
curl -X POST 'http://127.0.0.1:1820/gateway/start?port=1830&path=/mcp'
mcpstore fs publish --scope store --mount http://127.0.0.1:1830/mcp --out ./store-fs
```

进入目录后，`./search` 查找工具，`./tools/<tool> --help` 打印工具手册，`./tools/<tool> --name value` 运行工具。`mcpstore fs --help` 给出 Bash 与 Windows PowerShell 各一组例子。详见 [docs/mcpstore-fs.md](docs/mcpstore-fs.md)。

## 桌面应用（Beta）

图形界面即控制面：管理 MCP 服务与工具，可查看参数、试跑调用。当前为 Beta，可从 [GitHub Releases](https://github.com/ip2a/mcpstore/releases/latest) 下载。

桌面应用会连接本机已运行的后台服务和 Web 面板，缺少时使用内置程序启动。

**桌面更新：** 在已分开检查、下载和安装的版本中，打开「设置 → 关于」或托盘的「应用更新」。手动检查不会下载。下载中断后可在更新详情中重试。关闭弹窗不会跳过版本，选择「跳过此版本」才会停止提醒。隐藏窗口后下载继续，完全退出后需重新下载。确认安装前请保存工作，重启可能中断本地连接。如果独立启动的后台服务或面板阻止更新，请从原终端或服务管理器停止它们，再重新打开桌面应用。手动更新请选择与现有安装格式相同的官方安装包。

**Windows 2.3.3 用户注意：** 请先保存工作再点「检查更新」，旧版可能会直接安装并退出。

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

<details>
<summary><strong>常用接口</strong></summary>

| 动作 | 示例 |
| --- | --- |
| 添加服务 | `store.for_store().add_service(config)` |
| 查看服务信息 | `store.for_store().find_service("service_name").info()` |
| 更新服务 | `store.for_store().update_service("service_name", new_config)` |
| 重启服务 | `store.for_store().restart_service("service_name")` |
| 断开服务 | `store.for_store().disconnect_service("service_name")` |
| 删除服务 | `store.for_store().remove_service(service_name="service_name")` |
| 列出服务 | `store.for_store().list_services()` |
| 列出工具 | `store.for_store().list_tools()` |
| 列出当前作用域 Prompts | `store.for_store().list_prompts()` |
| 查看配置 | `store.for_store().show_config()` |
| 列出 Agent | `store.list_agents()` |

</details>

## Star History

<div align="center">

[![Star History Chart](https://api.star-history.com/svg?repos=ip2a/mcpstore&type=Date)](https://star-history.com/#ip2a/mcpstore&Date)

</div>

---

欢迎通过 Issues 提交问题与建议。
