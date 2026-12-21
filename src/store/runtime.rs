use crate::config::{AppConfig, ServiceLifecycleDefaults};
use crate::health::state_machine::SupervisorPolicy;
use crate::store::{CoreDiagnosticsOptions, MCPStore};

#[derive(Clone, Debug)]
pub(crate) struct StoreRuntimeConfig {
    pub(crate) connect_timeout_secs: i64,
    pub(crate) connect_timeout_stdio_secs: i64,
    pub(crate) connect_hard_timeout_secs: i64,
    pub(crate) retry_backoff_base_secs: i64,
    pub(crate) retry_backoff_max_secs: i64,
    pub(crate) reconnect_hard_timeout_secs: i64,
    pub(crate) backoff_jitter_ratio: f64,
    pub(crate) liveness_interval_secs: f64,
    pub(crate) ping_timeout_http_secs: f64,
    pub(crate) ping_timeout_stdio_secs: f64,
    pub(crate) supervisor_policy: SupervisorPolicy,
    pub(crate) service_lifecycle_defaults: ServiceLifecycleDefaults,
    pub(crate) diagnostics: CoreDiagnosticsOptions,
    pub(crate) tool_execution: crate::store::CoreToolExecutionOptions,
}

impl StoreRuntimeConfig {
    pub(crate) fn ping_timeout_for_transport(&self, transport: &str) -> f64 {
        match transport {
            "stdio" => self.ping_timeout_stdio_secs,
            _ => self.ping_timeout_http_secs,
        }
    }

    /// stdio gets the hard startup budget: first launch of an npx/uvx server
    /// may download its package before the handshake can even start. HTTP
    /// remotes have no such warmup and keep the tighter timeout.
    pub(crate) fn connect_timeout_for_transport(&self, transport: &str) -> i64 {
        match transport {
            "stdio" => self.connect_timeout_stdio_secs,
            _ => self.connect_timeout_secs,
        }
    }

    pub(crate) fn from_app_config(
        config: &AppConfig,
        diagnostics_override: Option<CoreDiagnosticsOptions>,
    ) -> Self {
        let health = &config.health_check;
        let supervisor_policy = SupervisorPolicy {
            startup_interval_secs: health.startup_interval.max(0.1),
            startup_timeout_secs: health.startup_timeout.max(0.1),
            startup_hard_timeout_secs: health.startup_hard_timeout.max(1.0),
            window_secs: health.window_size.max(1) as f64,
            window_max_samples: health.window_size.max(1) as usize,
            window_min_calls: health.window_min_calls.max(1) as usize,
            error_rate_threshold: health.error_rate_threshold.clamp(0.0, 1.0),
            latency_p95_warn_ms: health.latency_p95_warn.max(0.01) * 1000.0,
            latency_p99_critical_ms: health.latency_p99_critical.max(0.01) * 1000.0,
            liveness_failure_threshold: health.liveness_failure_threshold.max(1) as usize,
            half_open_max_calls: health.half_open_max_calls.max(1) as usize,
            half_open_success_rate_threshold: health
                .half_open_success_rate_threshold
                .clamp(0.0, 1.0),
        };
        Self {
            connect_timeout_secs: ceil_seconds(health.startup_timeout, 1),
            connect_timeout_stdio_secs: ceil_seconds(health.startup_hard_timeout, 1),
            connect_hard_timeout_secs: ceil_seconds(health.connect_hard_timeout, 1),
            retry_backoff_base_secs: ceil_seconds(health.backoff_base, 1),
            retry_backoff_max_secs: ceil_seconds(health.backoff_max, 1),
            reconnect_hard_timeout_secs: ceil_seconds(health.reconnect_hard_timeout, 1),
            backoff_jitter_ratio: health.backoff_jitter.max(0.0),
            liveness_interval_secs: health.liveness_interval.max(0.1),
            ping_timeout_http_secs: health.ping_timeout_http.max(0.1),
            ping_timeout_stdio_secs: health.ping_timeout_stdio.max(0.1),
            supervisor_policy,
            service_lifecycle_defaults: config.service_defaults.lifecycle.clone(),
            diagnostics: diagnostics_override
                .unwrap_or_else(|| CoreDiagnosticsOptions::from(&config.diagnostics)),
            tool_execution: crate::store::CoreToolExecutionOptions {
                max_in_flight: config.tool_execution.max_in_flight.max(1),
                max_waiting_calls: config.tool_execution.max_waiting_calls,
            },
        }
    }
}

fn ceil_seconds(value: f64, minimum: i64) -> i64 {
    let rounded = value.ceil() as i64;
    rounded.max(minimum)
}

impl MCPStore {
    pub(crate) fn now_timestamp() -> i64 {
        chrono::Utc::now().timestamp()
    }

    pub(crate) fn now_timestamp_f64() -> f64 {
        Self::now_timestamp() as f64
    }
}
