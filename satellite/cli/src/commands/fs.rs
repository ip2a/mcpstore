//! `mcpstore fs`: publish one scope of a gateway mount as a real directory
//! whose tools are executable scripts and whose resources, skills and prompts
//! are files.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use mcpstore::ScopeRef;

use crate::BoxErr;

mod binding;
mod driver;
mod mount;
mod platform;
mod publish;
pub(crate) use publish::{manage_scope, management_status, snapshot_listing};
mod upstream;

/// What `mcpstore fs --help` prints after its options. The lines run inside a
/// published directory are the ones the acceptance runs execute word for
/// word, in Bash and in PowerShell.
pub(crate) const EXAMPLES: &str = r#"Examples:
  Publish the store's mount as a directory, and later replace it with what the mount serves now:
    mcpstore fs publish --scope store --mount http://127.0.0.1:1830/mcp --out ./store-fs
    mcpstore fs refresh --root ./store-fs
  One agent's mount; without --out, a scope publishes to ~/.mcpstore/mcpfs/<scope>:
    mcpstore fs publish --scope agent --agent research --mount http://127.0.0.1:1830/mcp/research --out ./research-fs

  Bash, inside the directory (a tool's result is the next command's input):
    ./search lookup
    ./tools/alpha_lookup --help
    echo '{"city": "Oslo"}' | ./tools/alpha_lookup
    ./tools/alpha_lookup --city Paris | tr a-z A-Z
    ./tools/alpha_shapes --shape structured | python3 -c 'import json, sys; print(json.load(sys.stdin)["flag"])'
    mcpstore fs invoke ./tools/alpha_lookup -- --city Paris

  Windows PowerShell, inside the directory (the same tools, as .ps1 files):
    ./search.ps1 lookup
    ./tools/alpha_lookup.ps1 --help
    '{"city": "Oslo"}' | ./tools/alpha_lookup.ps1
    Get-Content ../args.json -Raw | ./tools/alpha_lookup.ps1
    ./tools/alpha_lookup.ps1 --city Paris | ForEach-Object { $_.ToUpper() }
    mcpstore fs invoke ./tools/alpha_lookup.ps1 -- --city Paris

  A prompt with its arguments, in either shell (args.json and prompt-args.json
  are JSON objects kept beside the directory):
    mcpstore fs render ./prompts/alpha_summary.json --args-file ../prompt-args.json
"#;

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
    /// Run the tool a published entry holds, as its own entry does
    Invoke {
        /// A tool entry of a published directory
        #[arg(value_name = "ENTRY")]
        entry: PathBuf,
        /// Read the entry's words, and what a pipeline sent into it, as one envelope from the pipe a Windows entry made inheritable, by its number
        #[arg(long, value_name = "NUMBER", value_parser = clap::value_parser!(u64), conflicts_with = "args")]
        pipe: Option<u64>,
        /// The words are the Bash entry's own, which separated them by its rules already; a direct call gives the words as they were written, after `--`
        #[arg(long = "entry", conflicts_with = "pipe")]
        bash_entry: bool,
        /// The entry's arguments, exactly as it receives them, after this command line's `--`; one that begins with `-` needs it, and a `--` of the entry's own follows it
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
    /// Render the prompt a published entry holds: the `prompts/get` result as JSON
    Render {
        /// A prompt entry of a published directory
        #[arg(value_name = "ENTRY")]
        entry: PathBuf,
        /// Indent the JSON
        #[arg(long)]
        pretty: bool,
        /// JSON object of the prompt's arguments, read from a file or `-` for standard input; without it the prompt is asked for without arguments
        #[arg(long, value_name = "FILE")]
        args_file: Option<String>,
    },
    /// Search what a published directory lists; its `search` entry runs this
    Search {
        /// The published `search` entry, which carries the index
        script: PathBuf,
        /// Read the entry's words as one envelope from the pipe a Windows entry made inheritable, by its number
        #[arg(long, value_name = "NUMBER", value_parser = clap::value_parser!(u64), conflicts_with = "args")]
        pipe: Option<u64>,
        /// `[--tools] [--resources] [--skills] [--prompts] [--] QUERY`, after this command line's `--`; a query that begins with `-` takes the entry's own `--` before it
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
    /// Directory to create; it must not exist yet. Defaults to ~/.mcpstore/mcpfs/<scope>, one directory per scope
    #[arg(long)]
    out: Option<PathBuf>,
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
        FsAction::Invoke {
            entry,
            pipe,
            bash_entry,
            args,
        } => driver::finish(driver::invoke(entry, pipe, bash_entry, args).await),
        FsAction::Render {
            entry,
            pretty,
            args_file,
        } => driver::finish(driver::render(entry, pretty, args_file).await),
        FsAction::Search { script, pipe, args } => {
            // A Windows entry's envelope holds no input that a search reads.
            let args = match pipe {
                Some(pipe) => driver::words_on(pipe)?,
                None => args,
            };
            upstream::search::run(&script, &args)
                .map(|_| ())
                .map_err(Into::into)
        }
    }
}
