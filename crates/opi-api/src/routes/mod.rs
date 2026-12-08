//! The app's routes, registered in this order: `/v1/status`,
//! `/v1/openapi.json`, the push feed `/v1/stream` (see [`stream`]) and
//! `/v1/outputs` (see [`inscriptions::outputs`]), then each module's routes
//! when it is enabled, or a 404 for its whole prefix when it is not, then
//! `/v1/utxos/wallet` (see [`utxos`]) when utxos is enabled, then
//! finalhandler's 404 for anything else.
//!
//! A route other than the [`UNTIMED_ROUTES`] that takes longer than
//! API_REQUEST_TIMEOUT_MS to produce its answer answers 503 (see
//! [`RouteSettings::request_timeout`]).
//!
//! Every route is registered with `.routes(routes!(handler))`, which adds
//! the handler's `#[utoipa::path]` operation to the OpenAPI document (see
//! [`openapi`](crate::openapi)). A module registers through
//! [`ModuleRoutes`], which takes nothing else; the disabled modules'
//! catch-alls here are plain routes, outside the document.

pub mod address;
mod bitmap;
mod brc20;
mod inscriptions;
pub mod paging;
mod registry;
mod runes;
mod sns;
mod stream;
mod tip_cache;
mod utxos;

pub use {
    registry::ModuleRoutes,
    stream::{StreamStop, StreamStopper},
};

use {
    crate::{
        config::{MODULES, Module, StreamSettings},
        db::Db,
        js::{JsError, JsObject, JsValue},
        js_object,
        mempool::Mempool,
        openapi::{self, Answer, ApiDoc, DbHeight, SpecJson},
        reply::{Reply, not_found},
    },
    axum::{
        Router,
        extract::{MatchedPath, OriginalUri, Request, State},
        http::Method,
        middleware::{self, Next},
        response::{IntoResponse, Response},
        routing::any,
    },
    futures::{StreamExt, stream::FuturesUnordered},
    serde_json::json,
    std::{collections::BTreeMap, sync::Arc, time::Duration},
    utoipa::{OpenApi, PartialSchema, ToSchema, openapi::RefOr, openapi::schema::Schema},
    utoipa_axum::{
        router::{OpenApiRouter, UtoipaMethodRouterExt},
        routes,
    },
};

/// `TypeError: Cannot read properties of undefined (reading '<field>')`,
/// which `res.rows[0].<field>` throws on an empty result.
fn no_row(field: &str) -> JsError {
    JsError::type_error(format!(
        "Cannot read properties of undefined (reading '{field}')"
    ))
}

/// The API settings routes run with.
#[derive(Debug, Clone)]
pub struct RouteSettings {
    /// How long a holders snapshot may stream (API_SNAPSHOT_TIMEOUT_MS).
    pub snapshot_timeout: Duration,
    /// How long any other route may take to produce its answer
    /// (API_REQUEST_TIMEOUT_MS); `None` for no limit.
    pub request_timeout: Option<Duration>,
    /// The push feed's settings (`STREAM_*`).
    pub stream: StreamSettings,
    /// The signal that ends every stream of `/v1/stream`.
    pub stream_stop: StreamStop,
    /// The mempool view `/v1/utxos/wallet?mempool=true` reads, when it runs.
    pub mempool: Option<Mempool>,
}

impl Default for RouteSettings {
    fn default() -> Self {
        RouteSettings {
            snapshot_timeout: Duration::from_millis(600_000),
            request_timeout: Some(Duration::from_millis(60_000)),
            stream: StreamSettings::default(),
            stream_stop: StreamStop::never(),
            mempool: None,
        }
    }
}

/// A module's route registration: the module's routes, which read from
/// `db`, with their operations.
pub type RouteModule = fn(db: &Db, settings: &RouteSettings) -> ModuleRoutes;

/// The registration function of `module`.
pub fn module_routes(module: Module) -> RouteModule {
    match module {
        Module::Brc20 => brc20::routes,
        Module::Bitmap => bitmap::routes,
        Module::Sns => sns::routes,
        Module::Runes => runes::routes,
        Module::Inscriptions => inscriptions::routes,
        Module::Utxos => utxos::routes,
    }
}

/// The routes for the `enabled` modules, each reading from its entry in
/// `dbs`. An enabled module without an entry gets a database whose every
/// query fails, as a missing pool makes every query throw in the app.
pub fn routes(enabled: &[Module], dbs: Vec<(Module, Db)>, settings: &RouteSettings) -> Router {
    app(enabled, dbs, settings).0
}

/// The routes of [`routes`] and the OpenAPI document of their operations,
/// which `/v1/openapi.json` serves.
pub fn app(
    enabled: &[Module],
    dbs: Vec<(Module, Db)>,
    settings: &RouteSettings,
) -> (Router, utoipa::openapi::OpenApi) {
    let db_of = |module: Module| {
        dbs.iter()
            .find(|(m, _)| *m == module)
            .map(|(_, db)| db.clone())
            .unwrap_or_else(|| {
                Db::fake(move |_| anyhow::bail!("no database for {}", module.name()))
            })
    };
    let status_dbs: Vec<(Module, Db)> = enabled.iter().map(|&m| (m, db_of(m))).collect();
    let streams = stream::Streams::new(
        settings.stream,
        status_dbs.clone(),
        settings.stream_stop.clone(),
    );
    let outputs = inscriptions::outputs::Outputs {
        inscriptions: enabled
            .contains(&Module::Inscriptions)
            .then(|| db_of(Module::Inscriptions)),
        runes: enabled
            .contains(&Module::Runes)
            .then(|| db_of(Module::Runes)),
    };
    let spec = SpecJson::default();
    let mut router = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(status).with_state(Arc::new(status_dbs)))
        .routes(routes!(openapi::openapi_json).with_state(spec.clone()))
        .routes(routes!(stream::stream).with_state(streams))
        .routes(routes!(inscriptions::outputs::outputs).with_state(outputs));
    // the stream's event payloads, which no operation's schema names
    let events = stream::components(enabled);
    registry::check_components(router.get_openapi(), &events);
    router
        .get_openapi_mut()
        .components
        .get_or_insert_with(Default::default)
        .schemas
        .extend(events);
    for module in MODULES {
        if enabled.contains(&module) {
            let db = db_of(module);
            let module_router = module_routes(module)(&db, settings).into_inner();
            let schemas: Vec<_> = module_router
                .get_openapi()
                .components
                .iter()
                .flat_map(|components| components.schemas.clone())
                .collect();
            registry::check_components(router.get_openapi(), &schemas);
            router = router.merge(module_router.with_state(db));
        } else {
            let prefix = format!("/v1/{}", module.name());
            let disabled = move || async move {
                Reply::send_json(js_object! {
                    "error" => format!("{} is not enabled on this node", module.name()),
                })
                .status(404)
            };
            // `app.use(prefix)` matches the prefix, `prefix/`, and anything
            // under it; routing strips one trailing slash, so `prefix//`
            // arrives as `prefix/`
            router = router
                .route(&prefix, any(disabled))
                .route(&format!("{prefix}/"), any(disabled))
                .route(&format!("{prefix}/{{*rest}}"), any(disabled));
        }
    }
    // `/v1/utxos/wallet` reads several modules, so it is registered with
    // their databases rather than through the utxos module's routes
    if enabled.contains(&Module::Utxos) {
        let enabled_db = |module: Module| enabled.contains(&module).then(|| db_of(module));
        let wallets = utxos::Wallets {
            utxos: db_of(Module::Utxos),
            inscriptions: enabled_db(Module::Inscriptions),
            runes: enabled_db(Module::Runes),
            brc20: enabled_db(Module::Brc20),
            mempool: settings.mempool.clone(),
        };
        router = router.routes(routes!(utxos::wallet).with_state(wallets));
    }
    let (mut router, mut api) = router.split_for_parts();
    openapi::finish(&mut api);
    spec.set(api.to_json().expect("the document serializes"))
        .expect("the document is set once");
    if let Some(limit) = settings.request_timeout {
        router = router.route_layer(middleware::from_fn_with_state(limit, request_timeout));
    }
    let router = router
        .fallback(express_404)
        .method_not_allowed_fallback(express_404);
    (router, api)
}

/// The routes that keep their own time limits: the push feed streams for as
/// long as its client stays, and a holders snapshot runs for up to
/// API_SNAPSHOT_TIMEOUT_MS.
pub const UNTIMED_ROUTES: [&str; 2] = ["/v1/stream", "/v1/brc20/ticker/holders/snapshot"];

/// The answer to a request that takes longer than API_REQUEST_TIMEOUT_MS.
pub const TIMED_OUT: &str = "request timed out";

/// Runs the request's route for up to `limit`, then answers
/// `503 {"error":"request timed out","result":null}`. The
/// [`UNTIMED_ROUTES`] run without it. The limit covers producing the
/// answer's status and headers; a streamed body runs on.
async fn request_timeout(State(limit): State<Duration>, request: Request, next: Next) -> Response {
    let untimed = request
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|path| UNTIMED_ROUTES.contains(&path.as_str()));
    if untimed {
        return next.run(request).await;
    }
    match tokio::time::timeout(limit, next.run(request)).await {
        Ok(response) => response,
        Err(_) => Reply::error(503, TIMED_OUT).into_response(),
    }
}

/// finalhandler's 404, naming the method and the path the client sent.
async fn express_404(method: Method, OriginalUri(uri): OriginalUri) -> Response {
    not_found(method.as_str(), uri.path())
}

/// The `/v1/status` result: an entry per enabled module, by name.
#[derive(ToSchema)]
#[allow(dead_code)]
struct StatusResult {
    modules: BTreeMap<String, StatusEntry>,
}

/// A module's status: its latest indexed height, or
/// `{"error":"unavailable"}` when the height query fails.
struct StatusEntry;

impl PartialSchema for StatusEntry {
    fn schema() -> RefOr<Schema> {
        openapi::json_schema(json!({
            "description": "A module's latest indexed height, or `{\"error\":\"unavailable\"}` when its height query fails (the cause is logged).",
            "oneOf": [
                {
                    "type": "object",
                    "required": ["block_height"],
                    "properties": {"block_height": DbHeight::schema()},
                },
                {
                    "type": "object",
                    "required": ["error"],
                    "properties": {"error": {"type": "string", "enum": ["unavailable"]}},
                },
            ],
        }))
    }
}

impl ToSchema for StatusEntry {}

/// Each enabled module's latest indexed height.
///
/// The modules are listed in the order their height queries answer.
#[utoipa::path(
    get,
    path = "/v1/status",
    tag = "api",
    responses((status = 200, description = "The enabled modules", body = Answer<StatusResult>)),
)]
async fn status(State(dbs): State<Arc<Vec<(Module, Db)>>>) -> Reply {
    // The modules are queried together and listed in the order their
    // answers arrive, as the app's `Promise.all` callbacks assign them.
    let mut pending: FuturesUnordered<_> = dbs
        .iter()
        .map(|(module, db)| async move { (*module, db.latest_block_height(*module).await) })
        .collect();
    let mut modules = JsObject::new();
    while let Some((module, height)) = pending.next().await {
        let entry = match height {
            Ok(height) => js_object! { "block_height" => height },
            Err(err) => {
                tracing::error!("status query failed for {}: {err:#}", module.name());
                js_object! { "error" => "unavailable" }
            }
        };
        modules.set(module.name(), entry);
    }
    Reply::send_json(js_object! {
        "error" => JsValue::Null,
        "result" => js_object! { "modules" => modules },
    })
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        axum::{
            body::{Body, to_bytes},
            routing::get,
        },
        tower::ServiceExt,
    };

    async fn answer(app: &Router, path: &str) -> (u16, String) {
        let request = axum::http::Request::builder()
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn a_route_past_the_request_timeout_answers_503_unless_it_keeps_its_own_limit() {
        let slow = || async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            "done"
        };
        let app = Router::new()
            .route("/v1/slow", get(slow))
            .route("/v1/fast", get(|| async { "ok" }))
            .route(UNTIMED_ROUTES[0], get(slow))
            .route(UNTIMED_ROUTES[1], get(slow))
            .route_layer(middleware::from_fn_with_state(
                Duration::from_millis(50),
                request_timeout,
            ));
        assert_eq!(
            answer(&app, "/v1/slow").await,
            (
                503,
                r#"{"error":"request timed out","result":null}"#.to_string()
            )
        );
        assert_eq!(answer(&app, "/v1/fast").await, (200, "ok".to_string()));
        for path in UNTIMED_ROUTES {
            assert_eq!(
                answer(&app, path).await,
                (200, "done".to_string()),
                "{path}"
            );
        }
    }
}
