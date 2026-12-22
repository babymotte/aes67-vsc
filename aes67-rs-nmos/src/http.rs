/*
 *  Copyright (C) 2026 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

//! The IS-04 Node API and the IS-05 Connection API.

use crate::{
    connection::{ReceiverSetup, SenderSetup},
    core::{ApiError, Core, Endpoint},
    model::{self, CONNECTION_API_VERSION, Kind, NODE_API_VERSION},
};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{MethodRouter, any, get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};
use uuid::Uuid;

type Shared = State<Arc<Core>>;
type ApiResult<T> = Result<T, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({
            "code": self.status.as_u16(),
            "error": self.message,
            "debug": null,
        });
        (self.status, Json(body)).into_response()
    }
}

/// Paths are served with and without a trailing slash. Other methods are answered with an error in
/// the APIs' format.
fn route(
    router: Router<Arc<Core>>,
    path: &str,
    method: MethodRouter<Arc<Core>>,
) -> Router<Arc<Core>> {
    let method = method.fallback(method_not_allowed);
    router
        .route(path, method.clone())
        .route(&format!("{path}/"), method)
}

pub(crate) fn router(core: Arc<Core>) -> Router {
    let node = format!("/x-nmos/node/{NODE_API_VERSION}");
    let conn = format!("/x-nmos/connection/{CONNECTION_API_VERSION}");
    let mut router = Router::new();
    router = route(router, "/x-nmos", get(root));
    router = route(router, "/x-nmos/node", get(node_versions));
    router = route(router, &node, get(node_index));
    router = route(router, &format!("{node}/self"), get(node_self));
    router = route(router, &format!("{node}/{{kind}}"), get(node_list));
    router = route(router, &format!("{node}/{{kind}}/{{id}}"), get(node_get));
    router = route(
        router,
        &format!("{node}/receivers/{{id}}/target"),
        put(target),
    );

    router = route(router, "/x-nmos/connection", get(connection_versions));
    router = route(
        router,
        &conn,
        get(|s: Shared| index(s, &["bulk/", "single/"])),
    );
    router = route(
        router,
        &format!("{conn}/bulk"),
        get(|s: Shared| index(s, &["senders/", "receivers/"])),
    );
    router = route(
        router,
        &format!("{conn}/bulk/senders"),
        post(bulk::<SenderSetup>),
    );
    router = route(
        router,
        &format!("{conn}/bulk/receivers"),
        post(bulk::<ReceiverSetup>),
    );
    router = route(
        router,
        &format!("{conn}/single"),
        get(|s: Shared| index(s, &["senders/", "receivers/"])),
    );
    router = route(
        router,
        &format!("{conn}/single/senders"),
        get(list::<SenderSetup>),
    );
    router = route(
        router,
        &format!("{conn}/single/receivers"),
        get(list::<ReceiverSetup>),
    );
    router = route(
        router,
        &format!("{conn}/single/senders/{{id}}"),
        get(|s: Shared, p: Path<String>| {
            single_index::<SenderSetup>(
                s,
                p,
                &[
                    "constraints/",
                    "staged/",
                    "active/",
                    "transportfile/",
                    "transporttype/",
                ],
            )
        }),
    );
    router = route(
        router,
        &format!("{conn}/single/receivers/{{id}}"),
        get(|s: Shared, p: Path<String>| {
            single_index::<ReceiverSetup>(
                s,
                p,
                &["constraints/", "staged/", "active/", "transporttype/"],
            )
        }),
    );
    router = route(
        router,
        &format!("{conn}/single/senders/{{id}}/constraints"),
        get(sender_constraints),
    );
    router = route(
        router,
        &format!("{conn}/single/receivers/{{id}}/constraints"),
        get(receiver_constraints),
    );
    router = route(
        router,
        &format!("{conn}/single/senders/{{id}}/staged"),
        get(staged::<SenderSetup>).patch(patch::<SenderSetup>),
    );
    router = route(
        router,
        &format!("{conn}/single/receivers/{{id}}/staged"),
        get(staged::<ReceiverSetup>).patch(patch::<ReceiverSetup>),
    );
    router = route(
        router,
        &format!("{conn}/single/senders/{{id}}/active"),
        get(active::<SenderSetup>),
    );
    router = route(
        router,
        &format!("{conn}/single/receivers/{{id}}/active"),
        get(active::<ReceiverSetup>),
    );
    router = route(
        router,
        &format!("{conn}/single/senders/{{id}}/transportfile"),
        get(transport_file),
    );
    router = route(
        router,
        &format!("{conn}/single/senders/{{id}}/transporttype"),
        get(sender_transport_type),
    );
    router = route(
        router,
        &format!("{conn}/single/receivers/{{id}}/transporttype"),
        get(receiver_transport_type),
    );

    // unknown paths below /x-nmos, rather than the web UI that serves every other path
    router = router.route("/x-nmos/{*rest}", any(not_found));

    router.layer(cors()).with_state(core)
}

async fn method_not_allowed() -> ApiError {
    ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed")
}

async fn not_found() -> ApiError {
    ApiError::not_found()
}

/// Any origin may use the APIs. Allowed headers and methods are named rather than given as `*`, which
/// clients such as the AMWA test suite don't take for the names they ask for.
fn cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::any())
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::PUT,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(AllowHeaders::mirror_request())
        .max_age(Duration::from_secs(3600))
}

fn parse_id(id: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(id).map_err(|_| ApiError::not_found())
}

async fn index(State(core): Shared, entries: &[&str]) -> ApiResult<Json<Value>> {
    core.read(|_, _| ())?;
    Ok(Json(json!(entries)))
}

async fn root(core: Shared) -> ApiResult<Json<Value>> {
    index(core, &["node/", "connection/"]).await
}

async fn node_versions(core: Shared) -> ApiResult<Json<Value>> {
    index(core, &[&format!("{NODE_API_VERSION}/")]).await
}

async fn connection_versions(core: Shared) -> ApiResult<Json<Value>> {
    index(core, &[&format!("{CONNECTION_API_VERSION}/")]).await
}

async fn node_index(core: Shared) -> ApiResult<Json<Value>> {
    index(
        core,
        &[
            "self/",
            "sources/",
            "flows/",
            "devices/",
            "senders/",
            "receivers/",
        ],
    )
    .await
}

fn kind(path: &str) -> ApiResult<Kind> {
    Kind::ALL
        .into_iter()
        .find(|k| *k != Kind::Node && k.path() == path)
        .ok_or_else(ApiError::not_found)
}

async fn node_self(State(core): Shared) -> ApiResult<Json<Value>> {
    core.read(|_, registry| registry.node())?
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

async fn node_list(State(core): Shared, Path(path): Path<String>) -> ApiResult<Json<Value>> {
    let kind = kind(&path)?;
    Ok(Json(Value::Array(
        core.read(|_, registry| registry.list(kind))?,
    )))
}

async fn node_get(
    State(core): Shared,
    Path((path, id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let kind = kind(&path)?;
    let id = parse_id(&id)?;
    core.read(|_, registry| registry.get(kind, &id))?
        .map(Json)
        .ok_or_else(ApiError::not_found)
}

async fn target(State(core): Shared) -> ApiResult<()> {
    core.read(|_, _| ())?;
    Err(ApiError::new(
        StatusCode::NOT_IMPLEMENTED,
        "Connections are made through the IS-05 Connection API",
    ))
}

async fn list<E: Endpoint>(State(core): Shared) -> ApiResult<Json<Value>> {
    let ids = core.ids::<E>().await?;
    Ok(Json(json!(
        ids.iter().map(|id| format!("{id}/")).collect::<Vec<_>>()
    )))
}

async fn single_index<E: Endpoint>(
    State(core): Shared,
    Path(id): Path<String>,
    entries: &[&str],
) -> ApiResult<Json<Value>> {
    core.key::<E>(&parse_id(&id)?).await?;
    Ok(Json(json!(entries)))
}

async fn sender_constraints(State(core): Shared, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    core.key::<SenderSetup>(&parse_id(&id)?).await?;
    Ok(Json(core.read(|d, _| SenderSetup::constraints(&d.legs))?))
}

async fn receiver_constraints(
    State(core): Shared,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    core.key::<ReceiverSetup>(&parse_id(&id)?).await?;
    Ok(Json(core.read(|d, _| ReceiverSetup::constraints(&d.legs))?))
}

async fn staged<E: Endpoint>(State(core): Shared, Path(id): Path<String>) -> ApiResult<Json<E>> {
    Ok(Json(core.staged::<E>(&parse_id(&id)?).await?))
}

async fn active<E: Endpoint>(State(core): Shared, Path(id): Path<String>) -> ApiResult<Json<E>> {
    Ok(Json(core.active::<E>(&parse_id(&id)?).await?))
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("Invalid request: {e}")))
}

async fn patch<E: Endpoint>(
    State(core): Shared,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<E>)> {
    let id = parse_id(&id)?;
    // an unknown resource is 404 even if the body is invalid
    core.key::<E>(&id).await?;
    let patch = parse_body::<E::Patch>(&body)?;
    let (status, setup) = core.patch::<E>(id, patch).await?;
    Ok((status, Json(setup)))
}

#[derive(Deserialize)]
struct BulkItem {
    id: String,
    params: Value,
}

async fn bulk<E: Endpoint>(State(core): Shared, body: Bytes) -> ApiResult<Json<Value>> {
    core.read(|_, _| ())?;
    let items: Vec<BulkItem> = parse_body(&body)?;
    let mut results = Vec::with_capacity(items.len());
    for item in items {
        let result = async {
            let id = parse_id(&item.id)?;
            core.key::<E>(&id).await?;
            let patch: E::Patch = serde_json::from_value(item.params).map_err(|e| {
                ApiError::new(StatusCode::BAD_REQUEST, format!("Invalid params: {e}"))
            })?;
            core.patch::<E>(id, patch).await
        }
        .await;
        results.push(match result {
            Ok((status, _)) => json!({ "id": item.id, "code": status.as_u16() }),
            Err(e) => json!({
                "id": item.id,
                "code": e.status.as_u16(),
                "error": e.message,
                "debug": null,
            }),
        });
    }
    Ok(Json(Value::Array(results)))
}

async fn transport_file(State(core): Shared, Path(id): Path<String>) -> ApiResult<Response> {
    let key = core.key::<SenderSetup>(&parse_id(&id)?).await?;
    let sdp = core.read(|d, _| {
        d.senders
            .iter()
            .find(|s| s.key == key)
            .filter(|s| s.running)
            .and_then(|s| s.sdp.clone())
    })?;
    let sdp = sdp.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "The sender is not sending at the moment",
        )
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/sdp"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        sdp,
    )
        .into_response())
}

async fn sender_transport_type(
    State(core): Shared,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    core.key::<SenderSetup>(&parse_id(&id)?).await?;
    // IS-05 names the base transport, not IS-04's multicast or unicast subclass
    Ok(Json(json!(model::TRANSPORT_RTP)))
}

async fn receiver_transport_type(
    State(core): Shared,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    core.key::<ReceiverSetup>(&parse_id(&id)?).await?;
    Ok(Json(json!(model::TRANSPORT_RTP)))
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{core::test::core, ids, model::test::description};
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn call(
        router: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(match body {
                Some(b) => Body::from(b.to_string()),
                None => Body::empty(),
            })
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, value)
    }

    #[tokio::test]
    async fn cors_names_headers_and_methods() {
        let (core, _) = core().await;
        let router = router(core);
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/x-nmos/connection/v1.1/single/senders/")
            .header(header::ORIGIN, "http://controller")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "PATCH")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "Content-Type, Accept",
            )
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let headers = response.headers();
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap()
            .to_lowercase();
        assert!(allowed.contains("content-type") && allowed.contains("accept"));
        assert!(
            headers[header::ACCESS_CONTROL_ALLOW_METHODS]
                .to_str()
                .unwrap()
                .contains("PATCH")
        );
    }

    #[tokio::test]
    async fn node_api() {
        let (core, _) = core().await;
        let router = router(core.clone());
        let seed = description().seed;
        let (status, body) = call(&router, "GET", "/x-nmos/node/v1.3/", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body[0], "self/");
        let (status, body) = call(&router, "GET", "/x-nmos/node/v1.3/self", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], json!(ids::node_id(&seed)));
        assert!(body["version"].as_str().unwrap().contains(':'));
        let (_, body) = call(&router, "GET", "/x-nmos/node/v1.3/senders/", None).await;
        assert_eq!(body.as_array().unwrap().len(), 1);
        let sender = ids::sender_id(&seed, 1);
        let (status, _) = call(
            &router,
            "GET",
            &format!("/x-nmos/node/v1.3/senders/{sender}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(
            &router,
            "GET",
            &format!("/x-nmos/node/v1.3/flows/{sender}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], 404);
        let (status, _) = call(&router, "GET", "/x-nmos/node/v1.3/things", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        core.set_description(None).await;
        let (status, _) = call(&router, "GET", "/x-nmos/node/v1.3/self", None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn connection_api() {
        let (core, _) = core().await;
        let router = router(core);
        let seed = description().seed;
        let sender = ids::sender_id(&seed, 1);
        let base = "/x-nmos/connection/v1.1/single";
        let (_, body) = call(&router, "GET", &format!("{base}/senders/"), None).await;
        assert_eq!(body, json!([format!("{sender}/")]));
        let (_, body) = call(
            &router,
            "GET",
            &format!("{base}/senders/{sender}/constraints"),
            None,
        )
        .await;
        assert_eq!(body[0]["source_ip"]["enum"][0], "192.168.1.10");
        let (_, body) = call(
            &router,
            "GET",
            &format!("{base}/senders/{sender}/transporttype"),
            None,
        )
        .await;
        assert_eq!(body, json!(model::TRANSPORT_RTP));
        let (status, body) = call(
            &router,
            "GET",
            &format!("{base}/senders/{sender}/transportfile"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!("v=0\r\n"));

        let (status, body) = call(
            &router,
            "PATCH",
            &format!("{base}/senders/{sender}/staged"),
            Some(json!({ "master_enable": true, "activation": { "mode": "activate_immediate" } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["activation"]["mode"], "activate_immediate");

        let (status, body) = call(
            &router,
            "PATCH",
            &format!("{base}/senders/{sender}/staged"),
            Some(json!({ "bogus": 1 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], 400);

        let (status, _) = call(
            &router,
            "PATCH",
            &format!("{base}/senders/{}/staged", Uuid::new_v4()),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = call(
            &router,
            "POST",
            "/x-nmos/connection/v1.1/bulk/senders",
            Some(json!([
                { "id": sender, "params": { "master_enable": true } },
                { "id": Uuid::new_v4(), "params": {} },
            ])),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body[0]["code"], 200);
        assert_eq!(body[1]["code"], 404);
        let (status, body) =
            call(&router, "GET", "/x-nmos/connection/v1.1/bulk/senders", None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(body["code"], 405);
        let (status, body) =
            call(&router, "GET", "/x-nmos/connection/v1.1/nothing/here", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], 404);
    }
}
