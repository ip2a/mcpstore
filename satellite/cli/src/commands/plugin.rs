use clap::Subcommand;

/// Plugin management over the daemon socket: list, catalog, detect,
/// install/update/uninstall, enable/disable. Every operation hot-applies in
/// the running daemon; the CLI never touches plugin files directly.
#[derive(Subcommand)]
pub enum PluginAction {
    /// Installed plugins with status.
    List,
    /// The cached plugin catalog: versions, install/update state. Reads the
    /// daemon's cache and never fetches.
    Market,
    /// Fetch, validate, and cache the catalog from the configured market.
    Refresh,
    /// Detect uninstalled clients on this machine (catalog discovery rules).
    Detect,
    /// Install a plugin from the cached catalog (lands disabled).
    Install { id: String },
    /// Update an installed plugin to the catalog's newer version, keeping
    /// its enablement (refused while wired).
    Update { id: String },
    /// Remove a plugin folder and its traces (refused while wired).
    Uninstall { id: String },
    /// Enable an installed plugin.
    Enable { id: String },
    /// Disable a plugin (refused while wired).
    Disable { id: String },
}

pub async fn run(action: PluginAction) -> std::result::Result<(), Box<dyn std::error::Error>> {
    if !crate::daemon::protocol::is_daemon_running() {
        return Err("daemon is not running; plugin operations must go through the daemon. Run mcpstore start first".into());
    }
    let mut client = crate::daemon::client::connect_admin(None).await?;
    let result = match action {
        PluginAction::List => client.plugin_list().await?,
        PluginAction::Market => client.plugin_market().await?,
        PluginAction::Refresh => client.plugin_refresh().await?,
        PluginAction::Detect => client.plugin_detect().await?,
        PluginAction::Install { id } => client.plugin_install(&id).await?,
        PluginAction::Update { id } => client.plugin_update(&id).await?,
        PluginAction::Uninstall { id } => client.plugin_uninstall(&id).await?,
        PluginAction::Enable { id } => client.plugin_enable(&id).await?,
        PluginAction::Disable { id } => client.plugin_disable(&id).await?,
    };
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
