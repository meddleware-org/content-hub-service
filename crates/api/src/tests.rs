//! Route exposure: each router answers exactly its table, and nothing of the other.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

use crate::admin::{self, AdminState, Ceilings};
use crate::auth::{AuthConfig, Authenticator, JwksSource, RoleSource};
use crate::public::{self, PublicConfig, PublicState};
use crate::routes::{ADMIN_ROUTES, AUTH_ROUTES, PROBE_ROUTES, PUBLIC_ROUTES, Route};

/// A pool that never reaches a database (port 1 refuses), for routes that must not need one.
fn dead_pool() -> sqlx::PgPool {
    PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_lazy("postgres://nobody:nothing@127.0.0.1:1/none")
        .expect("lazy pool")
}

/// The public router over a lazy pool (no connection is made).
fn public_router() -> Router {
    public::router(PublicState { db: dead_pool(), config: std::sync::Arc::new(PublicConfig::default()) })
}

/// An authenticator with a static key set and one static admin.
pub(crate) fn test_auth() -> std::sync::Arc<Authenticator> {
    Authenticator::new(AuthConfig {
        issuer: "https://team.cloudflareaccess.com".into(),
        audience: "aud-tag".into(),
        jwks: JwksSource::Static(crate::auth::jwt::testing::jwks("k1")),
        roles: RoleSource::Static(["admin-subject".to_owned()].into()),
        admin_origin: "https://hub.example.org".into(),
    })
    .expect("authenticator")
}

/// The admin router over a lazy pool.
fn admin_router() -> Router {
    admin::router(AdminState { db: dead_pool(), auth: test_auth(), ceilings: Ceilings::default() })
}

/// "Served" means the route exists: anything but 404 (no route) and 405 (wrong method).
fn served(s: StatusCode) -> bool {
    s != StatusCode::NOT_FOUND && s != StatusCode::METHOD_NOT_ALLOWED
}

/// A concrete path for a route pattern (`{id}` -> `1`).
fn concrete(path: &str) -> String {
    path.split('/').map(|seg| if seg.starts_with('{') { "1" } else { seg }).collect::<Vec<_>>().join("/")
}

/// The status a route answers with when called without credentials.
async fn status(router: &Router, route: &Route) -> StatusCode {
    let req = Request::builder()
        .method(route.method.as_str())
        .uri(concrete(route.path))
        .body(Body::empty())
        .expect("request");
    router.clone().oneshot(req).await.expect("infallible").status()
}

/// The public router serves its table and no admin route.
#[tokio::test]
async fn the_public_router_serves_its_table_and_no_admin_route() {
    let r = public_router();
    for route in PUBLIC_ROUTES {
        assert!(served(status(&r, route).await), "{route:?}");
    }
    for route in ADMIN_ROUTES {
        assert_eq!(status(&r, route).await, StatusCode::NOT_FOUND, "admin route reachable on public: {route:?}");
    }
}

/// The admin router serves its table and no public route.
#[tokio::test]
async fn the_admin_router_serves_its_table_and_no_public_route() {
    let r = admin_router();
    for route in ADMIN_ROUTES {
        // Without the Access token every admin route answers 401 (403 for writes: the CSRF check comes first).
        let s = status(&r, route).await;
        let want = if route.method.is_state_changing() { StatusCode::FORBIDDEN } else { StatusCode::UNAUTHORIZED };
        assert_eq!(s, want, "{route:?}");
    }
    for route in PUBLIC_ROUTES {
        assert_eq!(status(&r, route).await, StatusCode::NOT_FOUND, "public route on admin: {route:?}");
    }
}

/// Without a provider (`ADMIN_AUTH=access`, the default) the sign-in routes do not exist, and the public router never has them.
#[tokio::test]
async fn the_sign_in_routes_exist_only_when_a_provider_is_configured() {
    let r = admin_router();
    for route in AUTH_ROUTES {
        assert_eq!(status(&r, route).await, StatusCode::NOT_FOUND, "{route:?} answered in access mode");
    }
    let p = public_router();
    for route in AUTH_ROUTES {
        assert_eq!(status(&p, route).await, StatusCode::NOT_FOUND, "{route:?} answered on the public process");
    }
}

/// The public router refuses every write method.
#[tokio::test]
async fn the_public_router_refuses_every_write_method() {
    let r = public_router();
    for route in PUBLIC_ROUTES {
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let req = Request::builder().method(method).uri(route.path).body(Body::empty()).expect("request");
            let s = r.clone().oneshot(req).await.expect("infallible").status();
            assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{method} {}", route.path);
        }
    }
}

/// Probes answer on both without and with a database.
#[tokio::test]
async fn probes_answer_on_both_without_and_with_a_database() {
    for r in [public_router(), admin_router()] {
        for route in PROBE_ROUTES {
            let s = status(&r, route).await;
            match route.path {
                "/healthz" => assert_eq!(s, StatusCode::OK),
                // No database is reachable here: not ready, but answering.
                _ => assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE),
            }
        }
    }
}

/// Unknown paths get a json 404.
#[tokio::test]
async fn unknown_paths_get_a_json_404() {
    let req = Request::builder().uri("/api/v2/anything").body(Body::empty()).expect("request");
    let res = public_router().oneshot(req).await.expect("infallible");
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let body = axum::body::to_bytes(res.into_body(), 4096).await.expect("body");
    let v: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(v["error"], "not_found");
}

/// An error is an RFC 9457 problem document: its own media type, the standard members, and the older `error` and `message` kept.
#[tokio::test]
async fn an_error_is_a_problem_document() {
    let req = Request::builder().uri("/api/v2/anything").body(Body::empty()).expect("request");
    let res = public_router().oneshot(req).await.expect("infallible");
    assert_eq!(res.headers().get("content-type").and_then(|v| v.to_str().ok()), Some("application/problem+json"));
    let body = axum::body::to_bytes(res.into_body(), 4096).await.expect("body");
    let v: serde_json::Value = serde_json::from_slice(&body).expect("json");
    // RFC 9457 section 4.2.1: `about:blank` with the status phrase as the title.
    assert_eq!(v["type"], "about:blank");
    assert_eq!(v["title"], "Not Found");
    assert_eq!(v["status"], 404);
    assert_eq!(v["detail"], v["message"]);
    // The members written before the problem form.
    assert_eq!(v["error"], "not_found");
}
