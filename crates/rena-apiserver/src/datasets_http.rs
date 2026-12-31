//! Native platform `/v1/datasets` HTTP handlers decoupled from `rena-fuseki` (DEC-021).

use crate::auth::ApiCallerIdentity;
use crate::http::{error_into_response, plugin_error_response, GatewayRouterState};
use axum::extract::{Path, Request, State};
use axum::response::Response;
use rena_plugin_spi::{ApiOp, BackupDatasetRequest, CreateDatasetRequest, PluginResponse};
use serde_json::json;

fn admin_unavailable() -> Response {
    error_into_response(PluginResponse::error(
        503,
        "SERVICE_UNAVAILABLE",
        "native dataset control plane is not wired",
        None,
    ))
}

async fn run_blocking<T, F>(task: F) -> Response
where
    T: serde::Serialize + Send + 'static,
    F: FnOnce() -> rena_plugin_spi::PluginResult<(u16, T)> + Send + 'static,
{
    match tokio::task::spawn_blocking(task).await {
        Ok(Ok((status, payload))) => {
            let body = serde_json::to_value(payload).unwrap_or(serde_json::Value::Null);
            error_into_response(PluginResponse {
                status,
                headers: Default::default(),
                body,
            })
        }
        Ok(Err(err)) => error_into_response(plugin_error_response(&err)),
        Err(join_err) => error_into_response(PluginResponse::error(
            500,
            "INTERNAL_ERROR",
            format!("dataset admin task aborted: {join_err}"),
            None,
        )),
    }
}

pub(crate) async fn list_datasets(State(ctx): State<GatewayRouterState>, req: Request) -> Response {
    let Some(admin) = ctx.api.dataset_admin().cloned() else {
        return admin_unavailable();
    };
    let caller = req.extensions().get::<ApiCallerIdentity>().cloned();
    let acl = ctx.api.authorizer().cloned();
    match tokio::task::spawn_blocking(move || admin.list()).await {
        Ok(Ok(records)) => {
            let visible: Vec<_> = match (acl, caller) {
                (Some(authz), Some(id)) => records
                    .into_iter()
                    .filter(|r| authz.authorize(&id.tenant, &id.user, &r.name, ApiOp::Read))
                    .collect(),
                (Some(_), None) => Vec::new(),
                (None, _) => records,
            };
            error_into_response(PluginResponse::ok(json!({ "datasets": visible })))
        }
        Ok(Err(err)) => error_into_response(plugin_error_response(&err)),
        Err(join_err) => error_into_response(PluginResponse::error(
            500,
            "INTERNAL_ERROR",
            format!("dataset list task aborted: {join_err}"),
            None,
        )),
    }
}

pub(crate) async fn create_dataset(
    State(ctx): State<GatewayRouterState>,
    req: Request,
) -> Response {
    let Some(admin) = ctx.api.dataset_admin().cloned() else {
        return admin_unavailable();
    };
    let bytes = match axum::body::to_bytes(req.into_body(), ctx.api.config().max_body_bytes).await {
        Ok(b) => b,
        Err(err) => {
            return error_into_response(PluginResponse::error(
                413,
                "PAYLOAD_TOO_LARGE",
                format!("failed to read request body: {err}"),
                None,
            ));
        }
    };
    let parsed: CreateDatasetRequest = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(err) => {
            return error_into_response(PluginResponse::error(
                400,
                "INVALID_JSON",
                format!("invalid CreateDatasetRequest JSON: {err}"),
                None,
            ));
        }
    };
    run_blocking(move || admin.create(parsed).map(|rec| (201, rec))).await
}

pub(crate) async fn get_dataset(
    State(ctx): State<GatewayRouterState>,
    Path(dataset): Path<String>,
) -> Response {
    let Some(admin) = ctx.api.dataset_admin().cloned() else {
        return admin_unavailable();
    };
    run_blocking(move || admin.get(&dataset).map(|rec| (200, rec))).await
}

pub(crate) async fn delete_dataset(
    State(ctx): State<GatewayRouterState>,
    Path(dataset): Path<String>,
) -> Response {
    let Some(admin) = ctx.api.dataset_admin().cloned() else {
        return admin_unavailable();
    };
    run_blocking(move || admin.delete(&dataset).map(|receipt| (200, receipt))).await
}

pub(crate) async fn compact_dataset(
    State(ctx): State<GatewayRouterState>,
    Path(dataset): Path<String>,
) -> Response {
    let Some(admin) = ctx.api.dataset_admin().cloned() else {
        return admin_unavailable();
    };
    run_blocking(move || admin.compact(&dataset).map(|receipt| (200, receipt))).await
}

pub(crate) async fn backup_dataset(
    State(ctx): State<GatewayRouterState>,
    Path(dataset): Path<String>,
    req: Request,
) -> Response {
    let Some(admin) = ctx.api.dataset_admin().cloned() else {
        return admin_unavailable();
    };
    let bytes = match axum::body::to_bytes(req.into_body(), ctx.api.config().max_body_bytes).await {
        Ok(b) => b,
        Err(err) => {
            return error_into_response(PluginResponse::error(
                413,
                "PAYLOAD_TOO_LARGE",
                format!("failed to read request body: {err}"),
                None,
            ));
        }
    };
    let payload: BackupDatasetRequest = if bytes.is_empty() {
        BackupDatasetRequest::default()
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(err) => {
                return error_into_response(PluginResponse::error(
                    400,
                    "INVALID_JSON",
                    format!("invalid BackupDatasetRequest JSON: {err}"),
                    None,
                ));
            }
        }
    };
    run_blocking(move || {
        admin
            .backup(&dataset, payload)
            .map(|receipt| (200, receipt))
    })
    .await
}
