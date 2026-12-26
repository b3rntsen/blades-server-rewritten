//! The New Year backpack on the wire: during the window every
//! `"inventoryLevel"` a game response carries is shown as the New Year level
//! ([`blades_lib::features::new_year_backpack`]), so every client with the New
//! Year pack shows a 500-item backpack.
//!
//! # Why the response bytes, and not the character
//!
//! The character is one serde struct for the database AND the wire: every
//! handler, admin tool and save path serialises the same `CompleteCharacter`
//! into `characters.character`. An overlay on the struct would be written
//! back by whichever path saved next, and a bought tier would be lost when
//! the window closes. The bytes leaving for the client are the one place
//! that is never stored, so the overlay lives there and cannot leak.
//!
//! The developer routes (`/api/dev/`) are left alone: the website reads
//! characters through them and may import what it read, so they must carry
//! the stored level.
//!
//! Outside the window this does nothing at all: the body is not read, the
//! response is passed on as it came.

use actix_web::{
    body::{BodySize, BoxBody, MessageBody},
    dev::ServiceResponse,
    http::header,
};
use blades_lib::features::new_year_backpack::{in_window, served_inventory_level};

const KEY: &[u8] = b"\"inventoryLevel\"";

/// `body` with every `"inventoryLevel": N` shown as the level served at `now`,
/// or `None` when nothing changes (outside the window, or no such key).
pub fn rewrite_inventory_levels(body: &[u8], now: i64) -> Option<Vec<u8>> {
    if !in_window(now) {
        return None;
    }
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0;
    let mut i = 0;
    while let Some(off) = find(&body[i..], KEY) {
        let mut j = i + off + KEY.len();
        while j < body.len() && body[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= body.len() || body[j] != b':' {
            i = i + off + KEY.len();
            continue;
        }
        j += 1;
        while j < body.len() && body[j].is_ascii_whitespace() {
            j += 1;
        }
        let digits_from = j;
        while j < body.len() && body[j].is_ascii_digit() {
            j += 1;
        }
        let digits = &body[digits_from..j];
        // A key whose value is not a plain unsigned integer (a string, a
        // negative, a float) is not the character's level: leave it alone.
        let next = body.get(j).copied();
        let plain_end = matches!(
            next,
            None | Some(b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t')
        );
        if let (false, true, Some(stored)) = (
            digits.is_empty(),
            plain_end,
            std::str::from_utf8(digits)
                .ok()
                .and_then(|d| d.parse::<u16>().ok()),
        ) {
            let served = served_inventory_level(stored, now);
            if served != stored {
                let buf = out.get_or_insert_with(|| Vec::with_capacity(body.len() + 16));
                buf.extend_from_slice(&body[copied..digits_from]);
                buf.extend_from_slice(served.to_string().as_bytes());
                copied = j;
            }
        }
        i = j.max(i + off + KEY.len());
    }
    let mut buf = out?;
    buf.extend_from_slice(&body[copied..]);
    Some(buf)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// A route the game client calls. Not the token-gated developer routes
/// (`/api/dev/`): the website reads characters there (current character,
/// character versions) and can write what it read back through an import, so
/// it must see the stored level, never the shown one.
fn is_game_route(path: &str) -> bool {
    path.starts_with("/blades.bgs.services/api/")
        && !path.starts_with("/blades.bgs.services/api/dev/")
}

fn is_json(res: &ServiceResponse<BoxBody>) -> bool {
    res.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"))
}

/// Middleware body: show the New Year level in a game API response during the
/// window. Only a sized JSON body under the game prefix is read; anything else,
/// and everything outside the window, passes through untouched.
pub async fn overlay<B: MessageBody + 'static>(
    res: ServiceResponse<B>,
    now: i64,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    let res = res.map_into_boxed_body();
    if !in_window(now)
        || !is_game_route(res.request().path())
        || !is_json(&res)
        || !matches!(res.response().body().size(), BodySize::Sized(n) if n > 0)
    {
        return Ok(res);
    }
    let (req, response) = res.into_parts();
    let (mut head, body) = response.into_parts();
    let bytes = actix_web::body::to_bytes(body)
        .await
        .map_err(|e| actix_web::error::ErrorInternalServerError(e.to_string()))?;
    let body = match rewrite_inventory_levels(&bytes, now) {
        Some(rewritten) => {
            head.headers_mut().remove(header::CONTENT_LENGTH);
            rewritten.into()
        }
        None => bytes,
    };
    Ok(ServiceResponse::new(req, head.set_body(body.boxed())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{App, HttpResponse, test as atest, web};
    use blades_lib::features::new_year_backpack::{
        NEW_YEAR_INVENTORY_LEVEL, WINDOW_FROM_SECS, WINDOW_UNTIL_SECS,
    };
    use blades_lib::user_data::CompleteCharacter;

    const IN: i64 = WINDOW_FROM_SECS + 3_600;

    #[test]
    fn every_level_is_shown_as_the_new_year_one_in_the_window() {
        let body = br#"{"characters":[{"inventoryLevel":8,"level":40},{"inventoryLevel": 11}],"inventoryLevel":0}"#;
        let out = rewrite_inventory_levels(body, IN).unwrap();
        assert_eq!(
            std::str::from_utf8(&out).unwrap(),
            r#"{"characters":[{"inventoryLevel":12,"level":40},{"inventoryLevel": 12}],"inventoryLevel":12}"#
        );
        serde_json::from_slice::<serde_json::Value>(&out).expect("still JSON");
    }

    #[test]
    fn nothing_changes_outside_the_window_or_without_the_key() {
        let body = br#"{"inventoryLevel":8}"#;
        assert_eq!(rewrite_inventory_levels(body, WINDOW_FROM_SECS - 1), None);
        assert_eq!(rewrite_inventory_levels(body, WINDOW_UNTIL_SECS), None);
        assert_eq!(rewrite_inventory_levels(br#"{"level":8}"#, IN), None);
        // already at (or above) the New Year level: no rewrite needed
        assert_eq!(
            rewrite_inventory_levels(br#"{"inventoryLevel":12}"#, IN),
            None
        );
        assert_eq!(
            rewrite_inventory_levels(br#"{"inventoryLevel":40}"#, IN),
            None
        );
    }

    #[test]
    fn a_key_that_is_not_a_level_is_left_alone() {
        for body in [
            &br#"{"inventoryLevel":"8"}"#[..],
            br#"{"inventoryLevel":-1}"#,
            br#"{"inventoryLevel":8.5}"#,
            br#"{"note":"\"inventoryLevel\" is a key"}"#,
            br#"{"inventoryLevel":99999999}"#,
        ] {
            assert_eq!(
                rewrite_inventory_levels(body, IN),
                None,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    /// The real serialisation of a character, end to end: the client is shown
    /// 12, and the struct (what a save would store) still holds the bought tier.
    #[test]
    fn a_served_character_shows_twelve_and_the_stored_one_keeps_its_tier() {
        let character = CompleteCharacter {
            inventory_level: 8,
            ..CompleteCharacter::default()
        };
        let wire = serde_json::to_vec(&character).unwrap();
        let shown: CompleteCharacter =
            serde_json::from_slice(&rewrite_inventory_levels(&wire, IN).unwrap()).unwrap();
        assert_eq!(shown.inventory_level, NEW_YEAR_INVENTORY_LEVEL);
        assert_eq!(character.inventory_level, 8);
        // and what a save path writes is untouched by the window
        assert_eq!(
            serde_json::to_value(&character).unwrap()["inventoryLevel"],
            8
        );
    }

    async fn call(path: &str, now: i64, content_type: &'static str) -> (String, Option<String>) {
        let app = atest::init_service(
            App::new()
                .wrap_fn(move |req, srv| {
                    let fut = actix_web::dev::Service::call(srv, req);
                    async move { overlay(fut.await?, now).await }
                })
                .default_service(web::to(move || async move {
                    HttpResponse::Ok()
                        .content_type(content_type)
                        .body(r#"{"character":{"inventoryLevel":9}}"#)
                })),
        )
        .await;
        let res = atest::call_service(&app, atest::TestRequest::get().uri(path).to_request()).await;
        let len = res
            .headers()
            .get(header::CONTENT_LENGTH)
            .map(|v| v.to_str().unwrap().to_string());
        let body = atest::read_body(res).await;
        (String::from_utf8(body.to_vec()).unwrap(), len)
    }

    #[actix_web::test]
    async fn the_middleware_rewrites_game_json_only_in_the_window() {
        let game = "/blades.bgs.services/api/game/v1/public/characters";
        let json = "application/json";
        assert_eq!(
            call(game, IN, json).await.0,
            r#"{"character":{"inventoryLevel":12}}"#
        );
        assert_eq!(
            call(game, WINDOW_UNTIL_SECS, json).await.0,
            r#"{"character":{"inventoryLevel":9}}"#,
            "after the window"
        );
        assert_eq!(
            call("/admin/characters", IN, json).await.0,
            r#"{"character":{"inventoryLevel":9}}"#,
            "not a game route"
        );
        assert_eq!(
            call(
                "/blades.bgs.services/api/dev/v1/current-character",
                IN,
                json
            )
            .await
            .0,
            r#"{"character":{"inventoryLevel":9}}"#,
            "the website's developer routes see the stored level"
        );
        assert_eq!(
            call(game, IN, "text/plain").await.0,
            r#"{"character":{"inventoryLevel":9}}"#,
            "not JSON"
        );
    }
}
