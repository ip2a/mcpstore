//! Async PyO3 wrappers for the MCPStore Rust runtime surface.
//!
//! Mirrors the sync classes in `core_store.rs` but returns Python awaitables
//! instead of blocking on the Tokio runtime. Every method that performs I/O
//! is exposed via `pyo3_async_runtimes::tokio::future_into_py`.

use mcpstore::core::store::{MCPStore, StoreOptions};
use mcpstore::{
    CreateSessionRequest, Prompt, PromptRoutePatch, Resource, ResourceRoutePatch, ResourceTemplate,
    ResourceTemplateRoutePatch, ScopeContext, Service, SessionRetryPolicy, Tool, ToolRoutePatch,
};

use pyo3::prelude::*;
use std::sync::Arc;

use crate::core_store::{
    duration_from_seconds, facade_service_target, map_store_err, parse_openapi_import_options,
    parse_session_scope, py_to_add_service_config, py_to_server_config, serializable_to_py,
};
use pyo3_async_runtimes::tokio::future_into_py;

#[pyclass(name = "AsyncMCPStore")]
pub struct PyAsyncMCPStore {
    inner: Arc<MCPStore>,
}

#[pyclass(name = "AsyncScopeContext")]
pub struct PyAsyncScopeContext {
    inner: ScopeContext,
}

#[pyclass(name = "AsyncService")]
pub struct PyAsyncService {
    inner: Service,
}

#[pyclass(name = "AsyncTool")]
pub struct PyAsyncTool {
    inner: Tool,
}

#[pyclass(name = "AsyncPrompt")]
pub struct PyAsyncPrompt {
    inner: Prompt,
}

#[pyclass(name = "AsyncResource")]
pub struct PyAsyncResource {
    inner: Resource,
}

#[pyclass(name = "AsyncResourceTemplate")]
pub struct PyAsyncResourceTemplate {
    inner: ResourceTemplate,
}

impl PyAsyncMCPStore {
    pub(crate) fn from_store(store: Arc<MCPStore>) -> Self {
        Self { inner: store }
    }
}

fn parse_instance_id(value: &str) -> PyResult<mcpstore::InstanceId> {
    value
        .parse()
        .map_err(|e| pyo3::exceptions::PyValueError::new_err(format!("{e:?}")))
}

#[pymethods]
impl PyAsyncMCPStore {
    #[staticmethod]
    #[pyo3(signature = (config_path=None))]
    fn setup(config_path: Option<String>) -> PyResult<Self> {
        let inner = MCPStore::setup(config_path.as_deref()).map_err(map_store_err)?;
        Ok(Self::from_store(inner))
    }

    #[staticmethod]
    #[pyo3(signature = (config_path=None, store=None, store_config=None, namespace=None, panel=None))]
    fn setup_with_options(
        config_path: Option<String>,
        store: Option<String>,
        store_config: Option<String>,
        namespace: Option<String>,
        panel: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let panel_role = panel
            .map(crate::panels::parse_panel_role)
            .transpose()?
            .unwrap_or_default();
        let inner = MCPStore::setup_with_options(StoreOptions {
            config_path,
            panel: panel_role,
            store: store
                .map(|name| {
                    let config = store_config
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|error| {
                            pyo3::exceptions::PyValueError::new_err(error.to_string())
                        })?
                        .unwrap_or_else(|| serde_json::json!({}));
                    Ok::<mcpstore::JsonStoreConfig, PyErr>(mcpstore::JsonStoreConfig::new(
                        name, config,
                    ))
                })
                .transpose()?,
            namespace,
            diagnostics: None,
        })
        .map_err(map_store_err)?;
        Ok(Self::from_store(inner))
    }

    fn for_store(&self) -> PyAsyncScopeContext {
        PyAsyncScopeContext {
            inner: self.inner.for_store(),
        }
    }

    fn for_agent(&self, agent_id: &str) -> PyAsyncScopeContext {
        PyAsyncScopeContext {
            inner: self.inner.for_agent(agent_id),
        }
    }

    fn add_service<'a>(
        &self,
        py: Python<'a>,
        service_name: &str,
        config: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let config = py_to_server_config(config, "Service config")?;
        let inner = self.inner.clone();
        let service_name = service_name.to_string();
        future_into_py(py, async move {
            inner
                .add_service(&service_name, config)
                .await
                .map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    fn remove_service<'a>(&self, py: Python<'a>, service_name: &str) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let service_name = service_name.to_string();
        future_into_py(py, async move {
            inner
                .remove_service(&service_name)
                .await
                .map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    fn begin_authorization<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let id = parse_instance_id(instance_id)?;
        let store = self.inner.clone();
        future_into_py(py, async move {
            let start = store.begin_authorization(id).await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &start, "authorization"))
        })
    }

    fn complete_authorization<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        callback_url: String,
    ) -> PyResult<Bound<'a, PyAny>> {
        let id = parse_instance_id(instance_id)?;
        let store = self.inner.clone();
        future_into_py(py, async move {
            store
                .complete_authorization(id, &callback_url)
                .await
                .map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    fn restart_service<'a>(&self, py: Python<'a>, instance_id: &str) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        future_into_py(py, async move {
            inner
                .restart_service(instance_id)
                .await
                .map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    fn show_config<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let config = inner.show_config().await.map_err(map_store_err)?;
            Python::with_gil(|py| crate::py_value::serde_value_to_py(py, config))
        })
    }

    fn reset_config<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            inner.reset_config().await.map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    #[pyo3(signature = (session_id, scope=None, agent_id=None, lease_seconds=None, metadata=None))]
    fn create_session<'a>(
        &self,
        py: Python<'a>,
        session_id: &str,
        scope: Option<String>,
        agent_id: Option<String>,
        lease_seconds: Option<i64>,
        metadata: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let request = CreateSessionRequest {
            session_id: session_id.to_string(),
            scope: parse_session_scope(scope.as_deref())?,
            agent_id,
            lease_seconds,
            metadata: match metadata {
                Some(value) => crate::py_value::py_to_serde_value(value, "Session metadata")?,
                None => serde_json::json!({}),
            },
        };
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let session = inner.create_session(request).await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &session, "session_entity"))
        })
    }

    fn get_session<'a>(&self, py: Python<'a>, session_key: &str) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            let session = inner
                .get_session(&session_key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| match session {
                Some(session) => serializable_to_py(py, &session, "session_entity"),
                None => Ok(py.None()),
            })
        })
    }

    #[pyo3(signature = (session_key, reason=None))]
    fn close_session<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        reason: Option<String>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            let status = inner
                .close_session(&session_key, reason)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &status, "session_status"))
        })
    }

    fn bind_service_to_session<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        instance_id: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            inner
                .bind_service_to_session(&session_key, instance_id)
                .await
                .map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    fn unbind_service_from_session<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        instance_id: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            inner
                .unbind_service_from_session(&session_key, instance_id)
                .await
                .map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    fn list_session_services<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            let services = inner
                .list_session_services(&session_key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serde_list(py, &services))
        })
    }

    fn list_tools_in_session<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            let tools = inner
                .list_tools_in_session(&session_key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serde_list(py, &tools))
        })
    }

    #[pyo3(signature = (session_key, instance_id, tool_name, args=None))]
    fn call_tool_in_session<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        instance_id: &str,
        tool_name: &str,
        args: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let args = args
            .map(|value| crate::py_value::py_to_serde_value(value, "Tool arguments"))
            .transpose()?
            .unwrap_or_else(|| serde_json::json!({}));
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        let tool_name = tool_name.to_string();
        future_into_py(py, async move {
            let result = inner
                .call_tool_in_session(&session_key, instance_id, &tool_name, args)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &result, "tool_call_result"))
        })
    }

    #[pyo3(signature = (session_id, scope=None, agent_id=None))]
    fn find_session<'a>(
        &self,
        py: Python<'a>,
        session_id: &str,
        scope: Option<String>,
        agent_id: Option<String>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let scope = parse_session_scope(scope.as_deref())?;
        let session_id = session_id.to_string();
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let session = inner
                .find_session(scope, agent_id.as_deref(), &session_id)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| match session {
                Some(session) => serializable_to_py(py, &session, "session_entity"),
                None => Ok(py.None()),
            })
        })
    }

    #[pyo3(signature = (scope=None, agent_id=None))]
    fn list_sessions<'a>(
        &self,
        py: Python<'a>,
        scope: Option<String>,
        agent_id: Option<String>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let scope = match scope {
            Some(value) => Some(parse_session_scope(Some(value.as_str()))?),
            None => None,
        };
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let sessions = inner
                .list_sessions(scope, agent_id.as_deref())
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serde_list(py, &sessions))
        })
    }

    fn get_session_status<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            let status = inner
                .get_session_status(&session_key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| match status {
                Some(status) => serializable_to_py(py, &status, "session_status"),
                None => Ok(py.None()),
            })
        })
    }

    fn get_session_state_value<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        key: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        let key = key.to_string();
        future_into_py(py, async move {
            let value = inner
                .get_session_state_value(&session_key, &key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| {
                crate::py_value::serde_value_to_py(py, value.unwrap_or(serde_json::Value::Null))
            })
        })
    }

    fn list_session_state<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            let state = inner
                .list_session_state(&session_key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &state, "session_state"))
        })
    }

    fn set_session_state<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        key: &str,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let value = crate::py_value::py_to_serde_value(value, "Session state value")?;
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        let key = key.to_string();
        future_into_py(py, async move {
            let state = inner
                .set_session_state(&session_key, &key, value)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &state, "session_state"))
        })
    }

    #[pyo3(signature = (session_key, key, value, max_attempts=3, delay_millis=0))]
    fn set_session_state_with_retry<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        key: &str,
        value: &Bound<'_, PyAny>,
        max_attempts: usize,
        delay_millis: u64,
    ) -> PyResult<Bound<'a, PyAny>> {
        let value = crate::py_value::py_to_serde_value(value, "Session state value")?;
        let policy = SessionRetryPolicy::new(max_attempts).delay_millis(delay_millis);
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        let key = key.to_string();
        future_into_py(py, async move {
            let state = inner
                .set_session_state_with_retry(&session_key, &key, value, policy)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &state, "session_state"))
        })
    }

    fn delete_session_state<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        key: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        let key = key.to_string();
        future_into_py(py, async move {
            let state = inner
                .delete_session_state(&session_key, &key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &state, "session_state"))
        })
    }

    #[pyo3(signature = (session_key, key, max_attempts=3, delay_millis=0))]
    fn delete_session_state_with_retry<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        key: &str,
        max_attempts: usize,
        delay_millis: u64,
    ) -> PyResult<Bound<'a, PyAny>> {
        let policy = SessionRetryPolicy::new(max_attempts).delay_millis(delay_millis);
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        let key = key.to_string();
        future_into_py(py, async move {
            let state = inner
                .delete_session_state_with_retry(&session_key, &key, policy)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &state, "session_state"))
        })
    }

    fn clear_session_state<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            let state = inner
                .clear_session_state(&session_key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &state, "session_state"))
        })
    }

    fn update_session_metadata<'a>(
        &self,
        py: Python<'a>,
        session_key: &str,
        metadata: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let metadata = crate::py_value::py_to_serde_value(metadata, "Session metadata")?;
        let inner = self.inner.clone();
        let session_key = session_key.to_string();
        future_into_py(py, async move {
            let session = inner
                .update_session_metadata(&session_key, metadata)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &session, "session_entity"))
        })
    }

    #[pyo3(signature = (scope=None, agent_id=None, reason=None))]
    fn close_sessions<'a>(
        &self,
        py: Python<'a>,
        scope: Option<String>,
        agent_id: Option<String>,
        reason: Option<String>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let scope = match scope {
            Some(value) => Some(parse_session_scope(Some(value.as_str()))?),
            None => None,
        };
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let statuses = inner
                .close_sessions(scope, agent_id.as_deref(), reason)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serde_list(py, &statuses))
        })
    }

    fn set_tool_route<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
        transform: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let value = crate::py_value::py_to_serde_value(transform, "Tool transform")?;
        let patch: ToolRoutePatch = serde_json::from_value(value).map_err(|err| {
            pyo3::exceptions::PyValueError::new_err(format!(
                "Tool transform conversion failed: {err}"
            ))
        })?;
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        future_into_py(py, async move {
            let rule = inner
                .set_tool_route(instance_id, &tool_name, patch)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &rule, "tool_route_rule"))
        })
    }

    fn get_tool_route<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        future_into_py(py, async move {
            let rule = inner
                .get_tool_route(instance_id, &tool_name)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| match rule {
                Some(rule) => serializable_to_py(py, &rule, "tool_route_rule"),
                None => Ok(py.None()),
            })
        })
    }

    fn remove_tool_route<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        future_into_py(py, async move {
            inner
                .remove_tool_route(instance_id, &tool_name)
                .await
                .map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    #[pyo3(signature = (instance_id, tool_name, friendly_name=None, description=None, hide_technical_params=true, add_safety_policy=true))]
    fn create_llm_friendly_tool_route<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
        friendly_name: Option<&str>,
        description: Option<&str>,
        hide_technical_params: bool,
        add_safety_policy: bool,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        let friendly_name = friendly_name.map(str::to_string);
        let description = description.map(str::to_string);
        future_into_py(py, async move {
            let rule = inner
                .create_llm_friendly_tool_route(
                    instance_id,
                    &tool_name,
                    friendly_name.as_deref(),
                    description.as_deref(),
                    hide_technical_params,
                    add_safety_policy,
                )
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &rule, "tool_route_rule"))
        })
    }

    #[pyo3(signature = (instance_id, tool_name, parameter_mapping, new_tool_name=None))]
    fn create_parameter_renamed_tool_route<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
        parameter_mapping: &Bound<'_, PyAny>,
        new_tool_name: Option<&str>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let value = crate::py_value::py_to_serde_value(parameter_mapping, "Parameter mapping")?;
        let mapping = value.as_object().ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err("Parameter mapping must be a dictionary")
        })?;
        let mut pairs = Vec::with_capacity(mapping.len());
        for (original, renamed) in mapping {
            let Some(renamed) = renamed.as_str() else {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "Parameter mapping values must be strings",
                ));
            };
            pairs.push((original.clone(), renamed.to_string()));
        }
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        let new_tool_name = new_tool_name.map(str::to_string);
        future_into_py(py, async move {
            let pair_refs: Vec<(&str, &str)> = pairs
                .iter()
                .map(|(original, renamed)| (original.as_str(), renamed.as_str()))
                .collect();
            let rule = inner
                .create_parameter_renamed_tool_route(
                    instance_id,
                    &tool_name,
                    new_tool_name.as_deref(),
                    &pair_refs,
                )
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &rule, "tool_route_rule"))
        })
    }

    #[pyo3(signature = (instance_id, tool_name, validation_rules, new_tool_name=None))]
    fn create_validated_tool_route<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
        validation_rules: &Bound<'_, PyAny>,
        new_tool_name: Option<&str>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let value = crate::py_value::py_to_serde_value(validation_rules, "Validation rules")?;
        let rules = value.as_object().ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err("Validation rules must be a dictionary")
        })?;
        let pairs: Vec<(String, serde_json::Value)> = rules
            .iter()
            .map(|(param, schema)| (param.clone(), schema.clone()))
            .collect();
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        let new_tool_name = new_tool_name.map(str::to_string);
        future_into_py(py, async move {
            let pair_refs: Vec<(&str, serde_json::Value)> = pairs
                .iter()
                .map(|(param, schema)| (param.as_str(), schema.clone()))
                .collect();
            let rule = inner
                .create_validated_tool_route(
                    instance_id,
                    &tool_name,
                    new_tool_name.as_deref(),
                    &pair_refs,
                )
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &rule, "tool_route_rule"))
        })
    }

    fn get_tool_preferences<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        future_into_py(py, async move {
            let state = inner
                .get_tool_preferences(instance_id, &tool_name)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| match state {
                Some(state) => serializable_to_py(py, &state, "tool_preference_state"),
                None => Ok(py.None()),
            })
        })
    }

    #[pyo3(signature = (instance_id, tool_name, key, default_value=None))]
    fn get_tool_preference<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
        key: &str,
        default_value: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let default_value = default_value.map(|value| value.clone().unbind());
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        let key = key.to_string();
        future_into_py(py, async move {
            let value = inner
                .get_tool_preference(instance_id, &tool_name, &key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| match value {
                Some(value) => crate::py_value::serde_value_to_py(py, value),
                None => match default_value {
                    Some(value) => Ok(value),
                    None => Ok(py.None()),
                },
            })
        })
    }

    #[pyo3(signature = (instance_id, tool_name, key, value))]
    fn set_tool_preference<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
        key: &str,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let value = crate::py_value::py_to_serde_value(value, "Tool preference value")?;
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        let key = key.to_string();
        future_into_py(py, async move {
            let state = inner
                .set_tool_preference(instance_id, &tool_name, &key, value)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &state, "tool_preference_state"))
        })
    }

    #[pyo3(signature = (instance_id, tool_name, key))]
    fn clear_tool_preference<'a>(
        &self,
        py: Python<'a>,
        instance_id: &str,
        tool_name: &str,
        key: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let instance_id = parse_instance_id(instance_id)?;
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        let key = key.to_string();
        future_into_py(py, async move {
            let state = inner
                .clear_tool_preference(instance_id, &tool_name, &key)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| match state {
                Some(state) => serializable_to_py(py, &state, "tool_preference_state"),
                None => Ok(py.None()),
            })
        })
    }

    #[pyo3(signature = (name, spec_url, options=None))]
    fn import_openapi_service<'a>(
        &self,
        py: Python<'a>,
        name: &str,
        spec_url: &str,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let options = parse_openapi_import_options(options)?;
        let inner = self.inner.clone();
        let name = name.to_string();
        let spec_url = spec_url.to_string();
        future_into_py(py, async move {
            let result = inner
                .import_openapi_service_with_options(&name, &spec_url, options)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| {
                crate::py_value::serde_value_to_py(
                    py,
                    serde_json::to_value(result).map_err(|err| {
                        PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
                            "OpenAPI import result conversion failed: {err}"
                        ))
                    })?,
                )
            })
        })
    }

    #[pyo3(signature = (name, spec_url, spec, options=None))]
    fn import_openapi_service_from_spec<'a>(
        &self,
        py: Python<'a>,
        name: &str,
        spec_url: &str,
        spec: &Bound<'_, PyAny>,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let spec = crate::py_value::py_to_serde_value(spec, "OpenAPI spec")?;
        let options = parse_openapi_import_options(options)?;
        let inner = self.inner.clone();
        let name = name.to_string();
        let spec_url = spec_url.to_string();
        future_into_py(py, async move {
            let result = inner
                .import_openapi_service_from_spec_with_options(&name, &spec_url, spec, options)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| {
                crate::py_value::serde_value_to_py(
                    py,
                    serde_json::to_value(result).map_err(|err| {
                        PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
                            "OpenAPI import result conversion failed: {err}"
                        ))
                    })?,
                )
            })
        })
    }

    #[pyo3(signature = (name, spec_url, spec_text, options=None))]
    fn import_openapi_service_from_spec_text<'a>(
        &self,
        py: Python<'a>,
        name: &str,
        spec_url: &str,
        spec_text: &str,
        options: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let options = parse_openapi_import_options(options)?;
        let inner = self.inner.clone();
        let name = name.to_string();
        let spec_url = spec_url.to_string();
        let spec_text = spec_text.to_string();
        future_into_py(py, async move {
            let result = inner
                .import_openapi_service_from_spec_text_with_options(
                    &name, &spec_url, &spec_text, options,
                )
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| {
                crate::py_value::serde_value_to_py(
                    py,
                    serde_json::to_value(result).map_err(|err| {
                        PyErr::new::<pyo3::exceptions::PyRuntimeError, _>(format!(
                            "OpenAPI import result conversion failed: {err}"
                        ))
                    })?,
                )
            })
        })
    }
}

fn serde_list<T: serde::Serialize>(py: Python<'_>, items: &[T]) -> PyResult<Py<PyAny>> {
    let list = pyo3::types::PyList::new(
        py,
        items.iter().map(|item| {
            serde_json::to_value(item)
                .ok()
                .and_then(|v| crate::py_value::serde_value_to_py(py, v).ok())
                .unwrap_or_else(|| py.None())
        }),
    )?;
    Ok(list.into_any().unbind())
}

#[pymethods]
impl PyAsyncScopeContext {
    fn scope<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        crate::py_value::serde_value_to_py(
            py,
            serde_json::to_value(self.inner.scope())
                .map_err(|e| pyo3::exceptions::PyRuntimeError::new_err(e.to_string()))?,
        )
        .map(|v| v.into_bound(py))
    }

    fn show_config<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let config = inner.show_config().await.map_err(map_store_err)?;
            Python::with_gil(|py| crate::py_value::serde_value_to_py(py, config))
        })
    }

    fn reset_config<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let result = inner.reset_config().await.map_err(map_store_err)?;
            Ok::<bool, PyErr>(result)
        })
    }

    fn add_service_config<'a>(
        &self,
        py: Python<'a>,
        service_name: &str,
        config: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let config = py_to_server_config(config, "Service config")?;
        let inner = self.inner.clone();
        let service_name = service_name.to_string();
        future_into_py(py, async move {
            let new_inner = inner
                .add_service_config(&service_name, config)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncScopeContext { inner: new_inner }))
        })
    }

    fn add_service<'a>(
        &self,
        py: Python<'a>,
        config: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let config = py_to_add_service_config(config)?;
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let new_inner = inner.add_service(config).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncScopeContext { inner: new_inner }))
        })
    }

    #[pyo3(signature = (*, service_name=None, instance_id=None, timeout=10.0))]
    fn wait_service<'a>(
        &self,
        py: Python<'a>,
        service_name: Option<&str>,
        instance_id: Option<&str>,
        timeout: f64,
    ) -> PyResult<Bound<'a, PyAny>> {
        let service_name = service_name.map(str::to_string);
        let instance_id = instance_id.map(str::to_string);
        let duration = duration_from_seconds(timeout)?;
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let target = facade_service_target(service_name.as_deref(), instance_id.as_deref())?;
            let new_inner = inner
                .wait_service(target, duration)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncScopeContext { inner: new_inner }))
        })
    }

    fn list_services<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let services = inner.list_services().await.map_err(map_store_err)?;
            Python::with_gil(|py| {
                let list = pyo3::types::PyList::new(
                    py,
                    services
                        .into_iter()
                        .map(|s| Py::new(py, PyAsyncService { inner: s }).unwrap().into_any()),
                )?;
                Ok::<Py<PyAny>, PyErr>(list.into_any().unbind())
            })
        })
    }

    #[pyo3(signature = (*, service_name=None, instance_id=None))]
    fn find_service<'a>(
        &self,
        py: Python<'a>,
        service_name: Option<&str>,
        instance_id: Option<&str>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let service_name = service_name.map(str::to_string);
        let instance_id = instance_id.map(str::to_string);
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let target = facade_service_target(service_name.as_deref(), instance_id.as_deref())?;
            let service = inner.find_service(target).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncService { inner: service }))
        })
    }

    #[pyo3(signature = (*, service_name=None, instance_id=None, updates))]
    fn patch_service<'a>(
        &self,
        py: Python<'a>,
        service_name: Option<&str>,
        instance_id: Option<&str>,
        updates: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let updates = crate::py_value::py_to_serde_value(updates, "Service base config patch")?;
        let service_name = service_name.map(str::to_string);
        let instance_id = instance_id.map(str::to_string);
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let target = facade_service_target(service_name.as_deref(), instance_id.as_deref())?;
            let new_inner = inner
                .patch_service(target, updates)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncScopeContext { inner: new_inner }))
        })
    }

    #[pyo3(signature = (*, service_name=None, instance_id=None, config))]
    fn update_service<'a>(
        &self,
        py: Python<'a>,
        service_name: Option<&str>,
        instance_id: Option<&str>,
        config: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let config = py_to_server_config(config, "Service base config update")?;
        let service_name = service_name.map(str::to_string);
        let instance_id = instance_id.map(str::to_string);
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let target = facade_service_target(service_name.as_deref(), instance_id.as_deref())?;
            let new_inner = inner
                .update_service(target, config)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncScopeContext { inner: new_inner }))
        })
    }

    #[pyo3(signature = (*, service_name=None, instance_id=None))]
    fn remove_service<'a>(
        &self,
        py: Python<'a>,
        service_name: Option<&str>,
        instance_id: Option<&str>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let service_name = service_name.map(str::to_string);
        let instance_id = instance_id.map(str::to_string);
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let target = facade_service_target(service_name.as_deref(), instance_id.as_deref())?;
            let result = inner.remove_service(target).await.map_err(map_store_err)?;
            Ok::<bool, PyErr>(result)
        })
    }

    #[pyo3(signature = (*, service_name=None, instance_id=None))]
    fn disconnect_service<'a>(
        &self,
        py: Python<'a>,
        service_name: Option<&str>,
        instance_id: Option<&str>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let service_name = service_name.map(str::to_string);
        let instance_id = instance_id.map(str::to_string);
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let target = facade_service_target(service_name.as_deref(), instance_id.as_deref())?;
            let new_inner = inner
                .disconnect_service(target)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncScopeContext { inner: new_inner }))
        })
    }

    #[pyo3(signature = (*, service_name=None, instance_id=None))]
    fn restart_service<'a>(
        &self,
        py: Python<'a>,
        service_name: Option<&str>,
        instance_id: Option<&str>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let service_name = service_name.map(str::to_string);
        let instance_id = instance_id.map(str::to_string);
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let target = facade_service_target(service_name.as_deref(), instance_id.as_deref())?;
            let new_inner = inner.restart_service(target).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncScopeContext { inner: new_inner }))
        })
    }

    fn list_resources<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let resources = inner.list_resources().await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &resources, "Resources"))
        })
    }

    fn list_resource_templates<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let templates = inner
                .list_resource_templates()
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &templates, "Resource templates"))
        })
    }

    fn list_prompts<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let prompts = inner.list_prompts().await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &prompts, "Prompts"))
        })
    }

    fn list_tools<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let tools = inner.list_tools().await.map_err(map_store_err)?;
            Python::with_gil(|py| {
                let list = pyo3::types::PyList::new(
                    py,
                    tools
                        .into_iter()
                        .map(|t| Py::new(py, PyAsyncTool { inner: t }).unwrap().into_any()),
                )?;
                Ok::<Py<PyAny>, PyErr>(list.into_any().unbind())
            })
        })
    }

    fn find_tool<'a>(&self, py: Python<'a>, tool_name: &str) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        future_into_py(py, async move {
            let tool = inner.find_tool(&tool_name).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncTool { inner: tool }))
        })
    }

    #[pyo3(signature = (tool_name, args=None))]
    fn call_tool<'a>(
        &self,
        py: Python<'a>,
        tool_name: &str,
        args: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let args = args
            .map(|value| crate::py_value::py_to_serde_value(value, "Tool arguments"))
            .transpose()?
            .unwrap_or_else(|| serde_json::json!({}));
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        future_into_py(py, async move {
            let result = inner
                .call_tool(&tool_name, args)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &result, "tool_call_result"))
        })
    }
}

#[pymethods]
impl PyAsyncService {
    fn info<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let info = inner.info().await.map_err(map_store_err)?;
            Python::with_gil(|py| {
                let value = serde_json::to_value(&info).unwrap_or_default();
                crate::py_value::serde_value_to_py(py, value)
            })
        })
    }

    fn state<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let state = inner.state().await.map_err(map_store_err)?;
            Python::with_gil(|py| {
                let value = serde_json::to_value(&state).unwrap_or_default();
                crate::py_value::serde_value_to_py(py, value)
            })
        })
    }

    fn config<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let config = inner.config().await.map_err(map_store_err)?;
            Python::with_gil(|py| crate::py_value::serde_value_to_py(py, config))
        })
    }

    #[pyo3(signature = (timeout=10.0))]
    fn wait_service<'a>(&self, py: Python<'a>, timeout: f64) -> PyResult<Bound<'a, PyAny>> {
        let duration = duration_from_seconds(timeout)?;
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let new_inner = inner.wait_service(duration).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncService { inner: new_inner }))
        })
    }

    fn disconnect_service<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let new_inner = inner.disconnect_service().await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncService { inner: new_inner }))
        })
    }

    fn restart_service<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let new_inner = inner.restart_service().await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncService { inner: new_inner }))
        })
    }

    fn patch_service<'a>(
        &self,
        py: Python<'a>,
        updates: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let updates = crate::py_value::py_to_serde_value(updates, "Service base config patch")?;
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let new_inner = inner.patch_service(updates).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncService { inner: new_inner }))
        })
    }

    fn update_service<'a>(
        &self,
        py: Python<'a>,
        config: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let config = py_to_server_config(config, "Service base config update")?;
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let new_inner = inner.update_service(config).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncService { inner: new_inner }))
        })
    }

    fn remove_service<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let result = inner.remove_service().await.map_err(map_store_err)?;
            Ok::<bool, PyErr>(result)
        })
    }

    fn list_resources<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let resources = inner.list_resources().await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &resources, "Resources"))
        })
    }

    fn list_resource_templates<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let templates = inner
                .list_resource_templates()
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &templates, "Resource templates"))
        })
    }

    fn read_resource<'a>(&self, py: Python<'a>, uri: &str) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let uri = uri.to_string();
        future_into_py(py, async move {
            let resource = inner.read_resource(&uri).await.map_err(map_store_err)?;
            Python::with_gil(|py| crate::py_value::serde_value_to_py(py, resource))
        })
    }

    fn list_prompts<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let prompts = inner.list_prompts().await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &prompts, "Prompts"))
        })
    }

    #[pyo3(signature = (prompt_name, arguments=None))]
    fn get_prompt<'a>(
        &self,
        py: Python<'a>,
        prompt_name: &str,
        arguments: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let arguments = arguments
            .map(|value| crate::py_value::py_to_serde_value(value, "Prompt arguments"))
            .transpose()?
            .unwrap_or_else(|| serde_json::json!({}));
        let inner = self.inner.clone();
        let prompt_name = prompt_name.to_string();
        future_into_py(py, async move {
            let prompt = inner
                .get_prompt(&prompt_name, arguments)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| crate::py_value::serde_value_to_py(py, prompt))
        })
    }

    fn list_tools<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let tools = inner.list_tools().await.map_err(map_store_err)?;
            Python::with_gil(|py| {
                let list = pyo3::types::PyList::new(
                    py,
                    tools
                        .into_iter()
                        .map(|t| Py::new(py, PyAsyncTool { inner: t }).unwrap().into_any()),
                )?;
                Ok::<Py<PyAny>, PyErr>(list.into_any().unbind())
            })
        })
    }

    fn find_tool<'a>(&self, py: Python<'a>, tool_name: &str) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let tool_name = tool_name.to_string();
        future_into_py(py, async move {
            let tool = inner.find_tool(&tool_name).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncTool { inner: tool }))
        })
    }

    fn find_prompt<'a>(&self, py: Python<'a>, prompt_name: &str) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let prompt_name = prompt_name.to_string();
        future_into_py(py, async move {
            let prompt = inner
                .find_prompt(&prompt_name)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncPrompt { inner: prompt }))
        })
    }
    fn find_resource<'a>(&self, py: Python<'a>, uri: &str) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let uri = uri.to_string();
        future_into_py(py, async move {
            let resource = inner.find_resource(&uri).await.map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncResource { inner: resource }))
        })
    }
    fn find_resource_template<'a>(
        &self,
        py: Python<'a>,
        uri_template: &str,
    ) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        let uri_template = uri_template.to_string();
        future_into_py(py, async move {
            let template = inner
                .find_resource_template(&uri_template)
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| Py::new(py, PyAsyncResourceTemplate { inner: template }))
        })
    }
    fn list_tool_routes<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let values = inner.list_tool_routes().await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &values, "Tool routes"))
        })
    }
    fn list_prompt_routes<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let values = inner.list_prompt_routes().await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &values, "Prompt routes"))
        })
    }
    fn list_resource_routes<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let values = inner.list_resource_routes().await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &values, "Resource routes"))
        })
    }
    fn list_resource_template_routes<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let values = inner
                .list_resource_template_routes()
                .await
                .map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &values, "Resource template overrides"))
        })
    }
}

#[pymethods]
impl PyAsyncTool {
    fn info<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let info = inner.info().await.map_err(map_store_err)?;
            Python::with_gil(|py| {
                let value = serde_json::to_value(&info).unwrap_or_default();
                crate::py_value::serde_value_to_py(py, value)
            })
        })
    }

    #[pyo3(signature = (args=None))]
    fn call<'a>(
        &self,
        py: Python<'a>,
        args: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let args = args
            .map(|value| crate::py_value::py_to_serde_value(value, "Tool arguments"))
            .transpose()?
            .unwrap_or_else(|| serde_json::json!({}));
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let result = inner.call(args).await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &result, "tool_call_result"))
        })
    }

    fn set_override<'a>(
        &self,
        py: Python<'a>,
        patch: &Bound<'_, PyAny>,
    ) -> PyResult<Bound<'a, PyAny>> {
        let patch = crate::py_value::py_to_serde_value(patch, "Tool route patch")?;
        let patch = serde_json::from_value::<ToolRoutePatch>(patch).map_err(|error| {
            pyo3::exceptions::PyValueError::new_err(format!("invalid patch: {error}"))
        })?;
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let rule = inner.set_override(patch).await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &rule, "Tool route rule"))
        })
    }

    fn get_override<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let rule = inner.get_override().await.map_err(map_store_err)?;
            Python::with_gil(|py| serializable_to_py(py, &rule, "Tool route rule"))
        })
    }

    fn delete_override<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            inner.delete_override().await.map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    fn enable<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            inner.enable().await.map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }

    fn disable<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            inner.disable().await.map_err(map_store_err)?;
            Ok(Python::with_gil(|py| py.None()))
        })
    }
}

macro_rules! async_override_methods {
    ($ty:ident, $patch:ty, $label:literal, $extra:item) => {
        #[pymethods]
        impl $ty {
            fn info<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
                let inner = self.inner.clone();
                future_into_py(py, async move {
                    let value = inner.info().await.map_err(map_store_err)?;
                    Python::with_gil(|py| crate::py_value::serde_value_to_py(py, value))
                })
            }

            fn set_override<'a>(&self, py: Python<'a>, patch: &Bound<'_, PyAny>) -> PyResult<Bound<'a, PyAny>> {
                let patch = crate::py_value::py_to_serde_value(patch, concat!($label, " override patch"))?;
                let patch = serde_json::from_value::<$patch>(patch).map_err(|error| pyo3::exceptions::PyValueError::new_err(format!("invalid patch: {error}")))?;
                let inner = self.inner.clone();
                future_into_py(py, async move {
                    let rule = inner.set_override(patch).await.map_err(map_store_err)?;
                    Python::with_gil(|py| serializable_to_py(py, &rule, concat!($label, " route rule")))
                })
            }

            fn get_override<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
                let inner = self.inner.clone();
                future_into_py(py, async move {
                    let rule = inner.get_override().await.map_err(map_store_err)?;
                    Python::with_gil(|py| serializable_to_py(py, &rule, concat!($label, " route rule")))
                })
            }

            fn delete_override<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
                let inner = self.inner.clone();
                future_into_py(py, async move { inner.delete_override().await.map_err(map_store_err)?; Ok(Python::with_gil(|py| py.None())) })
            }
            fn enable<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
                let inner = self.inner.clone();
                future_into_py(py, async move { inner.enable().await.map_err(map_store_err)?; Ok(Python::with_gil(|py| py.None())) })
            }
            fn disable<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
                let inner = self.inner.clone();
                future_into_py(py, async move { inner.disable().await.map_err(map_store_err)?; Ok(Python::with_gil(|py| py.None())) })
            }
            $extra
        }
    };
}

async_override_methods!(
    PyAsyncPrompt,
    PromptRoutePatch,
    "Prompt",
    fn get<'a>(&self, py: Python<'a>, args: &Bound<'_, PyAny>) -> PyResult<Bound<'a, PyAny>> {
        let args = crate::py_value::py_to_serde_value(args, "Prompt arguments")?;
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let value = inner.get(args).await.map_err(map_store_err)?;
            Python::with_gil(|py| crate::py_value::serde_value_to_py(py, value))
        })
    }
);

async_override_methods!(
    PyAsyncResource,
    ResourceRoutePatch,
    "Resource",
    fn read<'a>(&self, py: Python<'a>) -> PyResult<Bound<'a, PyAny>> {
        let inner = self.inner.clone();
        future_into_py(py, async move {
            let value = inner.read().await.map_err(map_store_err)?;
            Python::with_gil(|py| crate::py_value::serde_value_to_py(py, value))
        })
    }
);

async_override_methods!(
    PyAsyncResourceTemplate,
    ResourceTemplateRoutePatch,
    "Resource template",
    fn no_extra<'a>(&self, _py: Python<'a>) -> PyResult<()> {
        Ok(())
    }
);
