//! The Web UI's feature switches (ADR 0069): `GET /api/features` lists the
//! distribution's features and `PUT /api/features/{name} {enabled}` turns one
//! on or off at once, through the `admin` service, then keeps the choice in
//! the configuration file (`persist`, ADR 0067). A feature that does not
//! start changes nothing in the file.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use rah_api::{
    admin::ConfigChange,
    tools::{Invocation, ToolInvoker},
};
use rah_protocol::{PermissionLevel, SessionId, ToolCall, ToolCallId, ToolInput, ToolName};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, ApiResult, AppState, manage::admin, settings};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BlenderDiagnostic {
    Doctor,
    Capture,
    Bridge,
}

/// Runs the three Blender settings actions without a model turn. These are
/// fixed read tools, and still pass through the normal policy hooks.
pub(crate) async fn blender_diagnostic(
    State(shared): State<AppState>,
    Path(action): Path<BlenderDiagnostic>,
) -> ApiResult {
    let (name, input) = match action {
        BlenderDiagnostic::Doctor => ("blender.doctor", json!({})),
        BlenderDiagnostic::Capture => ("blender.capture_viewport", json!({"max_size": 768})),
        BlenderDiagnostic::Bridge => ("blender.bridge_source", json!({})),
    };
    let invoker = ToolInvoker::new(shared.kernel.clone());
    let name = ToolName::new(name);
    if !invoker
        .definitions()
        .iter()
        .any(|tool| tool.name == name && tool.permission == PermissionLevel::Read)
    {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Enable Blender in Settings → Features and use the current Blender plugin.".into(),
        ));
    }
    let cancel = shared.stop.child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let invocation = Invocation {
        session: SessionId::new(),
        call: ToolCall {
            id: ToolCallId::new(),
            name,
            input: ToolInput(input),
        },
        cancel,
    };
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(50),
        invoker.invoke(invocation, || {}),
    )
    .await
    .map_err(|_| {
        ApiError(
            StatusCode::GATEWAY_TIMEOUT,
            "Blender did not respond in time.".into(),
        )
    })?;
    Ok(Json(json!(outcome.output)))
}

/// `GET /api/features`.
pub(crate) async fn list(State(shared): State<AppState>) -> ApiResult {
    let admin = admin(&shared)?;
    let features: Vec<Value> = admin
        .features()
        .into_iter()
        .map(|feature| {
            json!({
                "name": feature.name,
                "summary": feature.summary,
                "enabled": feature.enabled,
            })
        })
        .collect();
    Ok(Json(json!(features)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Switch {
    enabled: bool,
}

/// `PUT /api/features/{name}`.
pub(crate) async fn set(
    State(shared): State<AppState>,
    Path(name): Path<String>,
    Json(switch): Json<Switch>,
) -> ApiResult {
    let admin = admin(&shared)?;
    admin.set_feature(&name, switch.enabled).await?;
    let mut reply = json!({ "name": name, "enabled": switch.enabled });
    let change = ConfigChange::Feature {
        name,
        enabled: switch.enabled,
    };
    settings::remembered(
        &mut reply,
        settings::persist(admin.as_ref(), vec![change]).await,
    );
    Ok(Json(reply))
}
