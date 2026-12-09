//! `mcpstore fs`: publish one scope of a gateway mount as a real directory
//! whose tools are executable scripts and whose resources, skills and prompts
//! are files.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use mcpstore::ScopeRef;

use crate::BoxErr;

mod binding;
mod mount;
mod platform;
mod publish;
mod upstream;

#[derive(Args, Debug)]
pub struct FsArgs {
    #[command(subcommand)]
    pub action: FsAction,
}

#[derive(Subcommand, Debug)]
pub enum FsAction {
    /// Publish a mount's whole surface as a new directory
    Publish(PublishArgs),
    /// Replace a published directory with what its mount serves now
    Refresh {
        /// Published directory to refresh
        #[arg(long)]
        root: PathBuf,
    },
    /// Search what a published directory lists; its `search` entry runs this
    Search {
        /// The published `search` entry, which carries the index
        script: PathBuf,
        /// `[--tools] [--resources] [--skills] [--prompts] [--] QUERY`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
}

#[derive(Args, Debug)]
pub struct PublishArgs {
    /// Scope the mount serves: the whole store or one agent
    #[arg(long, value_enum)]
    scope: ScopeArg,
    /// Agent that owns the scope; required with --scope agent
    #[arg(long)]
    agent: Option<String>,
    /// Gateway mount to publish, such as http://127.0.0.1:1830/mcp
    #[arg(long)]
    mount: String,
    /// Directory to create; it must not exist yet
    #[arg(long)]
    out: PathBuf,
    /// Concrete URI of a listed resource template to publish as a file; repeatable
    #[arg(long = "resource")]
    resources: Vec<String>,
    /// Largest resource published, in bytes
    #[arg(long)]
    max_resource_bytes: Option<usize>,
    /// Largest generation published, in bytes
    #[arg(long)]
    max_total_bytes: Option<usize>,
    /// Environment variable holding the mount's bearer token; read when a request is made
    #[arg(long)]
    token_env: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ScopeArg {
    Store,
    Agent,
}

impl PublishArgs {
    /// The scope named by `--scope` and `--agent`.
    fn scope(&self) -> Result<ScopeRef, BoxErr> {
        match (self.scope, &self.agent) {
            (ScopeArg::Store, None) => Ok(ScopeRef::Store),
            (ScopeArg::Store, Some(_)) => Err("--agent is only for --scope agent".into()),
            (ScopeArg::Agent, Some(agent_id)) => Ok(ScopeRef::Agent {
                agent_id: agent_id.clone(),
            }),
            (ScopeArg::Agent, None) => Err("--scope agent needs --agent ID".into()),
        }
    }
}

pub async fn run(args: FsArgs) -> Result<(), BoxErr> {
    match args.action {
        FsAction::Publish(args) => publish::publish(args, &binding::Registry::open()?).await,
        FsAction::Refresh { root } => publish::refresh(&root, &binding::Registry::open()?).await,
        FsAction::Search { script, args } => upstream::search::run(&script, &args)
            .map(|_| ())
            .map_err(Into::into),
    }
}
