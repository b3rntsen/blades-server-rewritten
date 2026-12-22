//! A neutral path for the game API: `/nb/...` answers exactly as `/blades.bgs.services/...`.
//!
//! Every game route is registered under a first path segment that is the retail
//! hostname (`/blades.bgs.services/api/...`): the mitm addon and the
//! edge both prepend it, because that is the host the retail client asked for.
//! Retail APKs keep reaching us that way and nothing about it changes here.
//!
//! client6's "original" build (no retail IP) talks to an arena server directly
//! in local and relay setups, so today it has to spell the retail hostname into
//! its own base URL (`<origin>/blades.bgs.services`). This lets it say
//! `<origin>/nb` instead.
//!
//! It is a rewrite in front of the router, not a second set of routes: a request
//! for `/nb/<rest>` has its URI replaced by `/blades.bgs.services/<rest>` before
//! anything else sees it, so it reaches the same handler, with the same path
//! parameters, query string, middleware and response headers. One registration
//! per handler stays the rule (`route_registration` still guards it), and a new
//! route needs nothing to get the alias.
//!
//! Only a LEADING `/nb` segment is rewritten. The edge prepends the retail
//! prefix to every path it forwards, so `/nb/api/dev/...` sent to the public
//! edge arrives as `/blades.bgs.services/nb/api/dev/...`, which is not rewritten
//! and 404s; the edge's `/api/dev` and `/arena/debug` blocks are not bypassed.
//! No registered route starts with `/nb`, so nothing is shadowed.

use actix_web::dev::ServiceRequest;
use actix_web::http::Uri;

/// The neutral first segment.
pub const NEUTRAL_PREFIX: &str = "/nb";
/// The retail first segment every game route is registered under.
pub const RETAIL_PREFIX: &str = "/blades.bgs.services";

/// `/nb/<rest>[?q]` -> `/blades.bgs.services/<rest>[?q]`; `None` for anything else.
///
/// The segment must end at `/`, `?` or the end of the path, so `/nbx` and
/// `/nb.example` are left alone.
pub fn to_retail(path_and_query: &str) -> Option<String> {
    let rest = path_and_query.strip_prefix(NEUTRAL_PREFIX)?;
    if !(rest.is_empty() || rest.starts_with('/') || rest.starts_with('?')) {
        return None;
    }
    Some(format!("{RETAIL_PREFIX}{rest}"))
}

/// Rewrite the request in place when it uses the neutral prefix.
///
/// Must run before routing: install it as the OUTERMOST middleware (the last
/// `wrap`/`wrap_fn` on the `App`), so every other middleware sees the retail
/// path too. Updates the match-info path as well as the head URI, the same way
/// actix's own `NormalizePath` does, or the router would still match the old one.
pub fn apply(req: &mut ServiceRequest) {
    let Some(pq) = req.uri().path_and_query().map(|pq| pq.as_str()) else {
        return;
    };
    let Some(rewritten) = to_retail(pq) else {
        return;
    };
    let mut parts = req.uri().clone().into_parts();
    let Ok(new_pq) = rewritten.parse() else {
        return;
    };
    parts.path_and_query = Some(new_pq);
    let Ok(uri) = Uri::from_parts(parts) else {
        return;
    };
    req.match_info_mut().get_mut().update(&uri);
    req.head_mut().uri = uri;
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{
        App, HttpRequest, HttpResponse, body::to_bytes, dev::Service, http::StatusCode, test, web,
    };

    #[::core::prelude::v1::test]
    fn rewrites_only_a_whole_leading_segment() {
        assert_eq!(
            to_retail("/nb/api/game/v1/public/sync").as_deref(),
            Some("/blades.bgs.services/api/game/v1/public/sync")
        );
        assert_eq!(
            to_retail("/nb/api/x?a=1&b=%2F").as_deref(),
            Some("/blades.bgs.services/api/x?a=1&b=%2F")
        );
        assert_eq!(to_retail("/nb").as_deref(), Some("/blades.bgs.services"));
        assert_eq!(
            to_retail("/nb?x=1").as_deref(),
            Some("/blades.bgs.services?x=1")
        );
        for untouched in [
            "/blades.bgs.services/api/game/v1/public/sync",
            "/blades.bgs.services/nb/api/dev/v1/guilds",
            "/nbx/api/game/v1/public/sync",
            "/nb.example/api",
            "/api/game/v1/public/sync",
            "/healthz",
            "/",
        ] {
            assert_eq!(to_retail(untouched), None, "{untouched}");
        }
    }

    /// No registered route may start with the neutral segment: the rewrite runs
    /// before routing, so such a route would become unreachable.
    #[::core::prelude::v1::test]
    fn no_registered_route_lives_under_the_neutral_segment() {
        for (module, lit) in crate::route_registration::route_literals() {
            let path = if lit.starts_with('/') {
                lit.clone()
            } else {
                format!("/{lit}")
            };
            assert!(
                to_retail(&path).is_none(),
                "{module}: route {lit} would be shadowed by the {NEUTRAL_PREFIX} rewrite"
            );
        }
    }

    /// Every retail-prefixed route has a neutral twin that rewrites back to it.
    #[::core::prelude::v1::test]
    fn every_retail_route_has_a_neutral_twin() {
        let mut n = 0;
        for (module, lit) in crate::route_registration::route_literals() {
            let path = if lit.starts_with('/') {
                lit.clone()
            } else {
                format!("/{lit}")
            };
            let Some(rest) = path.strip_prefix(RETAIL_PREFIX) else {
                continue;
            };
            if !rest.starts_with('/') {
                continue;
            }
            n += 1;
            assert_eq!(
                to_retail(&format!("{NEUTRAL_PREFIX}{rest}")).as_deref(),
                Some(path.as_str()),
                "{module}: {lit}"
            );
        }
        assert!(
            n > 100,
            "expected the full game API, found {n} retail routes"
        );
    }

    // ---- through the real router -------------------------------------------------

    /// Echoes what the handler sees, so "same handler, same request" is
    /// observable in the body.
    const WALLET: &str = "/blades.bgs.services/api/game/v1/public/characters/{character_id}/wallet";
    const ANON: &str = "/blades.bgs.services/api/authentication/v1/public/auth/anon";

    async fn echo_get(req: HttpRequest, id: web::Path<String>) -> HttpResponse {
        HttpResponse::Ok().json(serde_json::json!({
            "handler": "echo_get",
            "path": req.path(),
            "query": req.query_string(),
            "character_id": id.into_inner(),
        }))
    }

    async fn echo_post(req: HttpRequest, body: web::Bytes) -> HttpResponse {
        HttpResponse::Ok().json(serde_json::json!({
            "handler": "echo_post",
            "path": req.path(),
            "body": String::from_utf8_lossy(&body),
        }))
    }

    /// (status, the inner middleware's marker header, body)
    macro_rules! call {
        ($app:expr, $req:expr) => {{
            let res = test::call_service($app, $req).await;
            let status = res.status();
            let marker = res
                .headers()
                .get("x-saw-retail-path")
                .map(|v| v.to_str().unwrap().to_string());
            (status, marker, to_bytes(res.into_body()).await.unwrap())
        }};
    }

    macro_rules! app {
        () => {
            test::init_service(
                App::new()
                    // Inner middleware, standing in for main.rs's wrap_fn that
                    // decides on `starts_with("/blades.bgs.services/")`.
                    .wrap_fn(|req, srv| {
                        let retail = req.path().starts_with("/blades.bgs.services/");
                        let fut = srv.call(req);
                        async move {
                            let mut res = fut.await?;
                            if retail {
                                res.headers_mut().insert(
                                    actix_web::http::header::HeaderName::from_static(
                                        "x-saw-retail-path",
                                    ),
                                    actix_web::http::header::HeaderValue::from_static("1"),
                                );
                            }
                            Ok(res)
                        }
                    })
                    // Outermost, exactly as in main.rs.
                    .wrap_fn(|mut req, srv| {
                        apply(&mut req);
                        srv.call(req)
                    })
                    .route(WALLET, web::get().to(echo_get))
                    .route(ANON, web::post().to(echo_post))
                    .service(crate::analytics_events::list_events),
            )
            .await
        };
    }

    #[actix_web::test]
    async fn neutral_and_retail_paths_give_identical_responses() {
        let app = app!();
        let cases: [(&str, &str, Option<&str>); 3] = [
            (
                "GET",
                "/api/game/v1/public/characters/0b7d1f2e-aaaa-bbbb-cccc-000000000001/wallet?x=1&y=%2F",
                None,
            ),
            (
                "POST",
                "/api/authentication/v1/public/auth/anon",
                Some(r#"{"deviceId":"d"}"#),
            ),
            // A real production handler (analytics_events::list_events).
            ("GET", "/api/analytics/v1/public/events", None),
        ];
        for (method, rest, body) in cases {
            let mk = |prefix: &str| {
                let uri = format!("{prefix}{rest}");
                let r = if method == "GET" {
                    test::TestRequest::get()
                } else {
                    test::TestRequest::post()
                };
                let r = r.uri(&uri);
                match body {
                    Some(b) => r.set_payload(b.to_string()).to_request(),
                    None => r.to_request(),
                }
            };
            let retail = call!(&app, mk(RETAIL_PREFIX));
            let neutral = call!(&app, mk(NEUTRAL_PREFIX));
            assert_eq!(
                retail.0,
                StatusCode::OK,
                "{rest}: retail path must still answer"
            );
            assert_eq!(
                retail.1.as_deref(),
                Some("1"),
                "{rest}: retail middleware ran"
            );
            assert_eq!(
                retail, neutral,
                "{rest}: neutral path must answer identically"
            );
        }
    }

    #[actix_web::test]
    async fn retail_path_is_unchanged_and_lookalikes_do_not_route() {
        let app = app!();
        let body = |s: &web::Bytes| serde_json::from_slice::<serde_json::Value>(s).unwrap();

        let (s, _, b) = call!(
            &app,
            test::TestRequest::get()
                .uri("/blades.bgs.services/api/game/v1/public/characters/c1/wallet")
                .to_request()
        );
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            body(&b)["path"],
            "/blades.bgs.services/api/game/v1/public/characters/c1/wallet"
        );
        assert_eq!(body(&b)["character_id"], "c1");

        for miss in [
            // What the edge makes of a client's `/nb/...`: not rewritten.
            "/blades.bgs.services/nb/api/game/v1/public/characters/c1/wallet",
            "/nbx/api/game/v1/public/characters/c1/wallet",
            "/api/game/v1/public/characters/c1/wallet",
        ] {
            let (s, _, _) = call!(&app, test::TestRequest::get().uri(miss).to_request());
            assert_eq!(s, StatusCode::NOT_FOUND, "{miss}");
        }
    }
}
