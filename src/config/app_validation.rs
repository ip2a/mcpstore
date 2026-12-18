use super::{
    api_web_validation::{validate_api_settings, validate_web_settings},
    field_validation::validate_allowed,
    health_validation::validate_health_check_config,
    server_validation::validate_server_settings,
    AppConfig, ConfigError, Result, ToolExecutionConfig,
};

pub fn validate_app_config(config: &AppConfig) -> Result<()> {
    let mut errors = Vec::new();

    validate_api_settings(&config.api, &mut errors);
    validate_web_settings(&config.web, &mut errors);
    validate_server_settings(&config.server, &mut errors);
    validate_gateway_config(config, &mut errors);
    validate_health_check_config(&config.health_check, &mut errors);
    validate_diagnostics_config(config, &mut errors);
    validate_tool_execution_config(&config.tool_execution, &mut errors);
    validate_plugins_config(config, &mut errors);

    if !errors.is_empty() {
        return Err(ConfigError::Invalid(errors.join("; ")));
    }
    Ok(())
}

fn validate_tool_execution_config(config: &ToolExecutionConfig, errors: &mut Vec<String>) {
    if config.max_in_flight < 1 || config.max_in_flight > 1024 {
        errors.push(format!(
            "tool_execution.max_in_flight={} out of range [1, 1024]",
            config.max_in_flight
        ));
    }
    if config.max_waiting_calls > 10_000 {
        errors.push(format!(
            "tool_execution.max_waiting_calls={} out of range [0, 10000]",
            config.max_waiting_calls
        ));
    }
}

fn validate_plugins_config(config: &AppConfig, errors: &mut Vec<String>) {
    if config.plugins.market_urls.is_empty() {
        errors.push("plugins.market_urls must not be empty".to_string());
    }
    for (index, market_url) in config.plugins.market_urls.iter().enumerate() {
        let market_url = market_url.trim();
        if market_url.is_empty() {
            errors.push(format!("plugins.market_urls[{index}] must not be empty"));
        } else if let Err(reason) = validate_http_url(market_url) {
            errors.push(format!("plugins.market_urls[{index}] is invalid: {reason}"));
        }
    }

    if let Some(proxy) = config
        .plugins
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if let Err(reason) = validate_plugin_market_proxy_url(proxy) {
            errors.push(format!("plugins.proxy is invalid: {reason}"));
        }
    }
}

fn validate_http_url(value: &str) -> std::result::Result<(), String> {
    let parsed = url::Url::parse(value).map_err(|error| error.to_string())?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("unsupported scheme `{other}`")),
    }
    if parsed.host_str().is_none() {
        return Err("missing host".to_string());
    }
    Ok(())
}

/// Schemes accepted for `[plugins].proxy`. Kept in sync with market HTTP client.
fn validate_plugin_market_proxy_url(proxy: &str) -> std::result::Result<(), String> {
    let parsed = url::Url::parse(proxy).map_err(|error| error.to_string())?;
    match parsed.scheme() {
        "http" | "https" | "socks5" | "socks5h" | "socks4" | "socks4a" => {}
        other => return Err(format!("unsupported scheme `{other}`")),
    }
    if parsed.host_str().is_none() {
        return Err("missing host".to_string());
    }
    Ok(())
}

fn validate_gateway_config(config: &AppConfig, errors: &mut Vec<String>) {
    if config.gateway.port == 0 {
        errors.push("gateway.port must be greater than 0".to_string());
    }
}

fn validate_diagnostics_config(config: &AppConfig, errors: &mut Vec<String>) {
    let diagnostics = &config.diagnostics;
    if diagnostics.runtime_log.max_size_bytes == 0 {
        errors.push("diagnostics.runtime_log.max_size_bytes must be greater than 0".to_string());
    }
    validate_allowed(
        "diagnostics.runtime_log.level",
        &diagnostics.runtime_log.level,
        &["trace", "debug", "info", "warn", "error"],
        errors,
    );
    for (name, value) in [
        (
            "diagnostics.runtime_log.retention_days",
            diagnostics.runtime_log.retention_days,
        ),
        (
            "diagnostics.requests.retention_days",
            diagnostics.requests.retention_days,
        ),
        (
            "diagnostics.requests.max_records",
            diagnostics.requests.max_records,
        ),
        (
            "diagnostics.gateway_calls.retention_days",
            diagnostics.gateway_calls.retention_days,
        ),
        (
            "diagnostics.gateway_calls.max_calls",
            diagnostics.gateway_calls.max_calls,
        ),
        (
            "diagnostics.frames.retention_days",
            diagnostics.frames.retention_days,
        ),
        (
            "diagnostics.frames.max_records",
            diagnostics.frames.max_records,
        ),
    ] {
        if value == Some(0) {
            errors.push(format!("{name} must be greater than 0"));
        }
    }
    for (name, value) in [
        (
            "diagnostics.requests.max_payload_bytes",
            diagnostics.requests.max_payload_bytes,
        ),
        (
            "diagnostics.frames.max_payload_bytes",
            diagnostics.frames.max_payload_bytes,
        ),
        (
            "diagnostics.gateway_calls.memory_capacity",
            diagnostics.gateway_calls.memory_capacity,
        ),
        (
            "diagnostics.event_history.capacity",
            diagnostics.event_history.capacity,
        ),
    ] {
        if value == 0 {
            errors.push(format!("{name} must be greater than 0"));
        }
    }
}
