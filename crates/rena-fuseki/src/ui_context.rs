//! Authenticated capability discovery. Static-console access grants no data permission.
use crate::auth::{Op, VerifiedUser};
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use rena_storage::Dataset;
use serde_json::json;
use std::collections::HashMap;

pub(crate) async fn context<D>(
    State(state): State<AppState<D>>,
    identity: Option<Extension<VerifiedUser>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let cursor = params.get("cursor").cloned().unwrap_or_default();
    let limit = params
        .get("limit")
        .map(|x| x.parse::<usize>())
        .transpose()
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid context page size".into()))?
        .unwrap_or(200);
    if limit == 0 || limit > 200 || cursor.len() > 256 {
        return Err((
            StatusCode::BAD_REQUEST,
            "context pagination limit exceeded".into(),
        ));
    }
    let user = identity.map(|x| x.0);
    crate::routes::run_blocking(move || {
        let mut names = {
            let registry = state.datasets.read().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "dataset registry unavailable".to_string(),
                )
            })?;
            if registry.len() > 10_000 {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "console dataset discovery exceeds its 10000-name budget".into(),
                ));
            }
            registry.keys().cloned().collect::<Vec<_>>()
        };
        names.sort();
        let allowed = |ds: &str, op| match (&state.acl, &user) {
            (Some(acl), Some(user)) => acl.authorize(&user.tenant, &user.user, ds, op),
            (Some(_), None) => false,
            (None, _) => true,
        };
        let mut items = Vec::new();
        let mut more = false;
        for name in names {
            if name <= cursor || !allowed(&name, Op::Read) {
                continue;
            }
            if items.len() == limit {
                more = true;
                break;
            }
            items.push(json!({
                "canRead":true, "canWrite":allowed(&name, Op::Write),
                "canAdmin":allowed(&name, Op::Admin), "name":name,
            }));
        }
        let next = if more {
            items.last().and_then(|x| x.get("name")).cloned()
        } else {
            None
        };
        Ok((
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::VARY, "Authorization"),
            ],
            Json(json!({
                "identity":user.as_ref().map(|u| json!({"tenant":u.tenant,"user":u.user})),
                "authEnabled":state.auth.is_some(),
                "globalAdmin":allowed("*", Op::Admin),
                "datasets":items, "nextCursor":next,
                "version":env!("CARGO_PKG_VERSION"),
            })),
        )
            .into_response())
    })
    .await
}
