use mcpstore::identity::{ScopeRef, ServiceInstanceKey};
use mcpstore::state::{
    AuthState, DesiredState, ServiceState, ServiceStateError, ServiceStateEvent,
};

/// The public apply contract: callers tail-return its result as
/// `Result<(), ServiceStateError>`. Whether the state moved is internal to
/// the crate (`apply_tracked`); a duplicate event reaches callers as a
/// plain `Ok(())`, never as a type change or an error.
#[test]
fn public_apply_returns_the_plain_result_contract() -> Result<(), ServiceStateError> {
    let scope = ScopeRef::Store;
    let mut state = ServiceState::new(
        ServiceInstanceKey::new("dashi-apply", scope.clone()).instance_id(),
        "dashi-apply".to_string(),
        scope,
        DesiredState::Stopped,
        AuthState::NotRequired,
        1,
    );
    // A tail-returned apply must type-check as the plain result contract.
    state.apply(ServiceStateEvent::StartRequested, 123)?;
    state.apply(ServiceStateEvent::StartRequested, 124)?;
    Ok(())
}
