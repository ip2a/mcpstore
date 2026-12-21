use crate::config::{
    DEFAULT_API_URL_PREFIX, DEFAULT_RUNTIME_LOG_LEVEL, DEFAULT_SERVER_LOG_LEVEL,
    DEFAULT_SERVER_URL_PREFIX,
};

pub(in crate::config) fn default_log_max_size_bytes() -> u64 {
    5 * 1024 * 1024
}

pub(in crate::config) fn default_true() -> bool {
    true
}

pub(in crate::config) fn default_api_host() -> String {
    "127.0.0.1".to_string()
}

pub(in crate::config) fn default_server_host() -> String {
    "127.0.0.1".to_string()
}

pub(in crate::config) fn default_api_port() -> u16 {
    1820
}

pub(in crate::config) fn default_server_port() -> u16 {
    1820
}

pub(in crate::config) fn default_web_host() -> String {
    "127.0.0.1".to_string()
}

pub(in crate::config) fn default_web_port() -> u16 {
    1828
}

pub(in crate::config) fn default_gateway_port() -> u16 {
    1830
}

pub(in crate::config) fn default_gateway_host() -> String {
    "127.0.0.1".to_string()
}

/// Per-instance in-flight tool-call capacity. Sized from the healthy-baseline
/// probe (20 concurrent calls to one instance all completed inside ~1.2s) plus
/// headroom for parallel HTTP upstreams — never from stress-run error
/// throughput.
pub(in crate::config) fn default_tool_max_in_flight() -> usize {
    8
}

/// Per-instance bounded wait queue in front of the in-flight window. Three
/// times the window: a healthy baseline burst (20 calls) still passes without
/// a busy result, while a saturated instance sheds load early enough to keep
/// caller budgets meaningful.
pub(in crate::config) fn default_tool_max_waiting_calls() -> usize {
    24
}

pub(in crate::config) fn default_runtime_log_level() -> String {
    DEFAULT_RUNTIME_LOG_LEVEL.to_string()
}

pub(in crate::config) fn default_api_url_prefix() -> String {
    DEFAULT_API_URL_PREFIX.to_string()
}

pub(in crate::config) fn default_server_log_level_value() -> String {
    DEFAULT_SERVER_LOG_LEVEL.to_string()
}

pub(in crate::config) fn default_server_url_prefix_value() -> String {
    DEFAULT_SERVER_URL_PREFIX.to_string()
}

pub(in crate::config) fn default_hosts_active() -> String {
    "local".to_string()
}

pub(in crate::config) fn default_host_url() -> String {
    // Local core daemon's real address (not app glue layer path "/api").
    // Derives from default_server_port to stay in sync when port changes.
    format!("http://127.0.0.1:{}", default_server_port())
}
