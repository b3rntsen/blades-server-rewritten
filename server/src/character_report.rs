//! Report a player: retail's `ReportCharacterBehaviorRequest`.
//!
//! `POST /users/{userId}/characters/{characterId}/report`, sent by client6 from
//! guild chat (parity map row S7 in the capture repo, decoded from libil2cpp:
//! `ReportCharacterBehaviorRequest.Setup@0x258B974`). The path names the
//! REPORTED player — the chat message's author — and the reporter is the
//! session's user. Retail's only body is
//!
//! ```json
//! {"reportType":"guildMessage","reportContext":{"comment":"User message here.","guildId":"…","messageId":"…"}}
//! ```
//!
//! (`comment` is retail's fixed `GuildsManager.REPORT_MESSAGE`). Other report
//! types are accepted and stored the same way, with whatever context fields they
//! carry. The answer is retail's empty `ReportCharacterBehaviorResponse`: 200 `{}`.
//!
//! Each report is a row in `character_reports` (migration
//! `2026-12-24-000000-0000_character_reports`) plus one log line, for a human to
//! read. Nothing is sent anywhere else. The row snapshots the reported guild
//! message's text when the guild chat store still has it, so a later edit or
//! cleanup of the chat does not lose what was reported.
//!
//! Refusals (service [`REPORT_SERVICE_ID`], ours — retail's table has no report
//! rows; the client shows its generic error dialog for any failure):
//!
//! | status | code | when                                                     |
//! |--------|------|----------------------------------------------------------|
//! | 401    | —    | no session (the shared session check, service 3 code 43) |
//! | 400    | 1    | body is not the shape above                              |
//! | 404    | 2    | the path's character does not exist or is not that user's |
//! | 429    | 3    | the reporter stored [`MAX_REPORTS_PER_HOUR`] in the last hour |

use std::sync::Arc;

use actix_web::{HttpResponse, http::StatusCode, post, web};
use diesel::sql_types::{BigInt, Nullable, Text, Uuid as SqlUuid};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use serde::Deserialize;
use uuid::Uuid;

use crate::{BladeApiError, ServerGlobal, session::SessionLookedUpMaybe};

/// Our service id for report refusals (unused by any other module).
pub(crate) const REPORT_SERVICE_ID: u64 = 9010;

/// Reports one user may store per rolling hour; the next is a 429.
pub(crate) const MAX_REPORTS_PER_HOUR: i64 = 20;

const MAX_ID_LEN: usize = 128;
const MAX_TYPE_LEN: usize = 64;
/// Retail's comment is a fixed 18-character string; anything longer is cut.
const MAX_COMMENT_CHARS: usize = 1000;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportRequest {
    report_type: String,
    #[serde(default)]
    report_context: Option<ReportContext>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReportContext {
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
}

/// A report as it will be stored.
#[derive(Debug, PartialEq, Eq)]
struct ParsedReport {
    report_type: String,
    comment: Option<String>,
    guild_id: Option<String>,
    message_id: Option<String>,
}

fn bad_body() -> BladeApiError {
    BladeApiError::new(StatusCode::BAD_REQUEST, REPORT_SERVICE_ID, 1)
}

/// Parse and bound the body. Read from raw bytes so a missing or odd
/// content-type does not stop a well-formed report.
fn parse_report(body: &[u8]) -> Result<ParsedReport, BladeApiError> {
    let req: ReportRequest = serde_json::from_slice(body).map_err(|_| bad_body())?;
    let report_type = req.report_type.trim().to_string();
    if report_type.is_empty() || report_type.len() > MAX_TYPE_LEN {
        return Err(bad_body());
    }
    let ctx = req.report_context.unwrap_or_default();
    let id = |v: Option<String>| -> Result<Option<String>, BladeApiError> {
        match v {
            None => Ok(None),
            Some(s) if s.is_empty() || s.len() > MAX_ID_LEN => Err(bad_body()),
            Some(s) => Ok(Some(s)),
        }
    };
    let guild_id = id(ctx.guild_id)?;
    let message_id = id(ctx.message_id)?;
    // A guild-message report is meaningless without the message it points at.
    if report_type == "guildMessage" && (guild_id.is_none() || message_id.is_none()) {
        return Err(bad_body());
    }
    let comment = ctx
        .comment
        .map(|c| c.chars().take(MAX_COMMENT_CHARS).collect::<String>());
    Ok(ParsedReport {
        report_type,
        comment,
        guild_id,
        message_id,
    })
}

#[derive(diesel::QueryableByName)]
struct CountRow {
    #[diesel(sql_type = BigInt)]
    n: i64,
}

#[derive(diesel::QueryableByName)]
struct UuidRow {
    #[diesel(sql_type = SqlUuid)]
    id: Uuid,
}

#[derive(diesel::QueryableByName)]
struct TextRow {
    #[diesel(sql_type = Nullable<Text>)]
    text: Option<String>,
}

async fn character_exists(
    conn: &mut AsyncPgConnection,
    user_id: Uuid,
    character_id: Uuid,
) -> Result<bool, diesel::result::Error> {
    let rows: Vec<UuidRow> =
        diesel::sql_query("SELECT id FROM characters WHERE id = $1 AND user_id = $2")
            .bind::<SqlUuid, _>(character_id)
            .bind::<SqlUuid, _>(user_id)
            .load(conn)
            .await?;
    Ok(!rows.is_empty())
}

async fn reports_in_last_hour(
    conn: &mut AsyncPgConnection,
    reporter: Uuid,
) -> Result<i64, diesel::result::Error> {
    let row: CountRow = diesel::sql_query(
        "SELECT COUNT(*) AS n FROM character_reports \
         WHERE reporter_user_id = $1 AND created_at > now() - interval '1 hour'",
    )
    .bind::<SqlUuid, _>(reporter)
    .get_result(conn)
    .await?;
    Ok(row.n)
}

/// The reporter's character in the reported guild, when they are a member.
async fn reporter_character(
    conn: &mut AsyncPgConnection,
    reporter: Uuid,
    guild_id: &str,
) -> Result<Option<Uuid>, diesel::result::Error> {
    let rows: Vec<UuidRow> = diesel::sql_query(
        "SELECT character_id AS id FROM guild_members WHERE guild_id = $1 AND user_id = $2",
    )
    .bind::<Text, _>(guild_id)
    .bind::<SqlUuid, _>(reporter)
    .load(conn)
    .await?;
    Ok(rows.into_iter().next().map(|r| r.id))
}

/// The reported message's text, when the guild chat store has it.
async fn message_text(
    conn: &mut AsyncPgConnection,
    guild_id: &str,
    message_id: &str,
) -> Result<Option<String>, diesel::result::Error> {
    let rows: Vec<TextRow> = diesel::sql_query(
        "SELECT type_specific_data->>'text' AS text FROM guild_messages \
         WHERE message_id = $1 AND guild_id = $2",
    )
    .bind::<Text, _>(message_id)
    .bind::<Text, _>(guild_id)
    .load(conn)
    .await?;
    Ok(rows.into_iter().next().and_then(|r| r.text))
}

#[post("/blades.bgs.services/api/game/v1/public/users/{user_id}/characters/{character_id}/report")]
pub async fn report_character(
    session: SessionLookedUpMaybe,
    app_state: web::Data<Arc<ServerGlobal>>,
    path: web::Path<(Uuid, Uuid)>,
    body: web::Bytes,
) -> Result<HttpResponse, BladeApiError> {
    let session = session.get_session_or_error()?;
    let reporter = session.session.user_id;
    let (reported_user, reported_character) = path.into_inner();
    let report = parse_report(&body)?;

    let mut conn = app_state.db_pool.get().await?;
    if !character_exists(&mut conn, reported_user, reported_character).await? {
        return Err(BladeApiError::new(
            StatusCode::NOT_FOUND,
            REPORT_SERVICE_ID,
            2,
        ));
    }
    if reports_in_last_hour(&mut conn, reporter).await? >= MAX_REPORTS_PER_HOUR {
        log::warn!("report: user {reporter} is over {MAX_REPORTS_PER_HOUR} reports/hour; refused");
        return Err(BladeApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            REPORT_SERVICE_ID,
            3,
        ));
    }

    let (reporter_char, text) = match (&report.guild_id, &report.message_id) {
        (Some(g), Some(m)) => (
            reporter_character(&mut conn, reporter, g).await?,
            message_text(&mut conn, g, m).await?,
        ),
        (Some(g), None) => (reporter_character(&mut conn, reporter, g).await?, None),
        _ => (None, None),
    };

    let id: CountRow = diesel::sql_query(
        "INSERT INTO character_reports (reporter_user_id, reporter_character_id, \
             reported_user_id, reported_character_id, report_type, guild_id, message_id, \
             comment, message_text) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id AS n",
    )
    .bind::<SqlUuid, _>(reporter)
    .bind::<Nullable<SqlUuid>, _>(reporter_char)
    .bind::<SqlUuid, _>(reported_user)
    .bind::<SqlUuid, _>(reported_character)
    .bind::<Text, _>(&report.report_type)
    .bind::<Nullable<Text>, _>(&report.guild_id)
    .bind::<Nullable<Text>, _>(&report.message_id)
    .bind::<Nullable<Text>, _>(&report.comment)
    .bind::<Nullable<Text>, _>(&text)
    .get_result(&mut conn)
    .await?;

    // Ids only: the comment and the message text stay in the table.
    log::info!(
        "report #{}: user {reporter} reported {reported_user}/{reported_character} \
         type={} guild={} message={} text_snapshot={}",
        id.n,
        report.report_type,
        report.guild_id.as_deref().unwrap_or("-"),
        report.message_id.as_deref().unwrap_or("-"),
        text.is_some(),
    );
    Ok(HttpResponse::Ok()
        .content_type("application/json")
        .body("{}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETAIL: &str = r#"{"reportType": "guildMessage","reportContext": {"comment":"User message here.","guildId":"e10000000000000000000001","messageId":"m-1"}}"#;

    #[test]
    fn retails_body_byte_for_byte_parses() {
        assert_eq!(
            parse_report(RETAIL.as_bytes()).unwrap(),
            ParsedReport {
                report_type: "guildMessage".into(),
                comment: Some("User message here.".into()),
                guild_id: Some("e10000000000000000000001".into()),
                message_id: Some("m-1".into()),
            }
        );
    }

    #[test]
    fn unknown_report_types_are_accepted() {
        let p = parse_report(br#"{"reportType":"profileName"}"#).unwrap();
        assert_eq!(p.report_type, "profileName");
        assert_eq!(p.guild_id, None);
        let p = parse_report(br#"{"reportType":"x","reportContext":{"other":1}}"#).unwrap();
        assert_eq!(p.comment, None);
    }

    #[test]
    fn bad_bodies_are_refused() {
        for body in [
            &b""[..],
            b"null",
            b"{}",
            b"not json",
            br#"{"reportType":5}"#,
            br#"{"reportType":"   "}"#,
            br#"{"reportType":"guildMessage"}"#,
            br#"{"reportType":"guildMessage","reportContext":{"guildId":"g"}}"#,
            br#"{"reportType":"guildMessage","reportContext":{"guildId":"g","messageId":""}}"#,
            br#"{"reportType":"guildMessage","reportContext":{"guildId":"g","messageId":7}}"#,
        ] {
            let err = parse_report(body).expect_err(&String::from_utf8_lossy(body));
            assert_eq!(err.error_code(), 1);
            assert_eq!(
                actix_web::ResponseError::status_code(&err),
                StatusCode::BAD_REQUEST
            );
        }
        let long = format!(
            r#"{{"reportType":"guildMessage","reportContext":{{"guildId":"g","messageId":"{}"}}}}"#,
            "m".repeat(MAX_ID_LEN + 1)
        );
        assert!(parse_report(long.as_bytes()).is_err());
    }

    #[test]
    fn a_long_comment_is_cut_not_refused() {
        let body = format!(
            r#"{{"reportType":"other","reportContext":{{"comment":"{}"}}}}"#,
            "é".repeat(MAX_COMMENT_CHARS + 50)
        );
        let p = parse_report(body.as_bytes()).unwrap();
        assert_eq!(p.comment.unwrap().chars().count(), MAX_COMMENT_CHARS);
    }
}

/// The route over HTTP. The session and body checks need no database; the rest
/// runs against a real Postgres in a private schema (skipped without
/// `TEST_DATABASE_URL`, as the other DB tests are).
#[cfg(test)]
mod http_tests {
    use std::sync::Arc;

    use actix_web::{App, http::StatusCode, test as http, web};
    use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl, SimpleAsyncConnection};
    use uuid::Uuid;

    use crate::bodiless_post_tests::set_avatar_ownership::{
        add_character, add_user, private_schema,
    };
    use crate::bodiless_post_tests::{global_with_pool, unconnected_global};
    use crate::session::{Session, SessionStore};

    const BODY: &str = r#"{"reportType": "guildMessage","reportContext": {"comment":"User message here.","guildId":"e10000000000000000000001","messageId":"m-1"}}"#;

    fn uri(user: Uuid, character: Uuid) -> String {
        format!(
            "/blades.bgs.services/api/game/v1/public/users/{user}/characters/{character}/report"
        )
    }

    fn login(global: &crate::ServerGlobal, user: Uuid, secret: Uuid) -> String {
        let store = &global.session_store;
        let session = Arc::new(Session::new(user, secret, store.ttl));
        let id = SessionStore::store_new_session(store, session.clone());
        format!("Session={}", session.generate_token(&id))
    }

    fn post(uri: &str, auth: Option<&str>, body: &str) -> http::TestRequest {
        let mut req = http::TestRequest::post()
            .uri(uri)
            .insert_header(("content-type", "application/json; charset=utf-8"))
            .set_payload(body.to_string());
        if let Some(a) = auth {
            req = req.insert_header(("Authorization", a.to_string()));
        }
        req
    }

    #[actix_web::test]
    async fn auth_is_required_and_bad_bodies_are_400_before_any_database_work() {
        let global = unconnected_global();
        let app = http::init_service(
            App::new()
                .app_data(web::Data::new(global.clone()))
                .service(super::report_character),
        )
        .await;
        let u = uri(Uuid::new_v4(), Uuid::new_v4());
        // No session: 401, the handler's session check.
        let res = http::call_service(&app, post(&u, None, BODY).to_request()).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        // Control: the same path with a session gets past it (to the body check).
        let auth = login(&global, Uuid::new_v4(), Uuid::new_v4());
        for bad in ["", "{}", r#"{"reportType":"guildMessage"}"#, "nope"] {
            let res = http::call_service(&app, post(&u, Some(&auth), bad).to_request()).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad:?}");
        }
    }

    async fn setup() -> Option<(String, String, AsyncPgConnection, Arc<crate::ServerGlobal>)> {
        let (admin_url, schema, conn) = private_schema().await?;
        let url = format!(
            "{admin_url}{}options=-c%20search_path%3D{schema}",
            if admin_url.contains('?') { '&' } else { '?' }
        );
        let pool =
            bb8::Pool::builder()
                .max_size(2)
                .build(
                    diesel_async::pooled_connection::AsyncDieselConnectionManager::<
                        AsyncPgConnection,
                    >::new(url),
                )
                .await
                .unwrap();
        Some((admin_url, schema, conn, global_with_pool(pool.into())))
    }

    async fn teardown(admin_url: &str, schema: &str, conn: AsyncPgConnection) {
        drop(conn);
        if let Ok(mut admin) = AsyncPgConnection::establish(admin_url).await {
            let _ = admin
                .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
                .await;
        }
    }

    #[derive(diesel::QueryableByName, Debug)]
    struct Stored {
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        reporter_user_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Uuid>)]
        reporter_character_id: Option<Uuid>,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        reported_user_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Uuid)]
        reported_character_id: Uuid,
        #[diesel(sql_type = diesel::sql_types::Text)]
        report_type: String,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        guild_id: Option<String>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        message_id: Option<String>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        comment: Option<String>,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        message_text: Option<String>,
    }

    async fn stored(conn: &mut AsyncPgConnection) -> Vec<Stored> {
        diesel::sql_query(
            "SELECT reporter_user_id, reporter_character_id, reported_user_id, \
             reported_character_id, report_type, guild_id, message_id, comment, message_text \
             FROM character_reports ORDER BY id",
        )
        .load(conn)
        .await
        .unwrap()
    }

    #[actix_web::test]
    async fn a_report_is_stored_404s_are_not_and_the_21st_in_an_hour_is_429() {
        let Some((admin_url, schema, mut conn, global)) = setup().await else {
            return;
        };
        let reporter = add_user(&mut conn).await;
        let reporter_char = add_character(&mut conn, reporter.id).await;
        let author = add_user(&mut conn).await;
        let author_char = add_character(&mut conn, author.id).await;
        conn.batch_execute(&format!(
            "INSERT INTO guild_members (guild_id, user_id, character_id) VALUES \
               ('e10000000000000000000001', '{}', '{reporter_char}'), \
               ('e10000000000000000000001', '{}', '{author_char}'); \
             INSERT INTO guild_messages (message_id, guild_id, user_id, character_id, \
               message_type, type_specific_data, creation_time) VALUES \
               ('m-1', 'e10000000000000000000001', '{}', '{author_char}', 'CLIENT', \
                '{{\"type\":\"CLIENT\",\"text\":\"rude words\"}}', 1)",
            reporter.id, author.id, author.id
        ))
        .await
        .unwrap();

        let auth = login(&global, reporter.id, reporter.secret_id);
        let app = http::init_service(
            App::new()
                .app_data(web::Data::new(global.clone()))
                .service(super::report_character),
        )
        .await;

        // Unknown character, and a real character under the wrong user: 404, nothing stored.
        for (u, c) in [(author.id, Uuid::new_v4()), (reporter.id, author_char)] {
            let res =
                http::call_service(&app, post(&uri(u, c), Some(&auth), BODY).to_request()).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }
        assert!(stored(&mut conn).await.is_empty());

        // Retail's body: 200 `{}` and one row with the message text snapshot.
        let res = http::call_service(
            &app,
            post(&uri(author.id, author_char), Some(&auth), BODY).to_request(),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(http::read_body(res).await, "{}");
        let rows = stored(&mut conn).await;
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.reporter_user_id, reporter.id);
        assert_eq!(r.reporter_character_id, Some(reporter_char));
        assert_eq!(r.reported_user_id, author.id);
        assert_eq!(r.reported_character_id, author_char);
        assert_eq!(r.report_type, "guildMessage");
        assert_eq!(r.guild_id.as_deref(), Some("e10000000000000000000001"));
        assert_eq!(r.message_id.as_deref(), Some("m-1"));
        assert_eq!(r.comment.as_deref(), Some("User message here."));
        assert_eq!(r.message_text.as_deref(), Some("rude words"));

        // An unknown type is stored too, without a snapshot.
        let res = http::call_service(
            &app,
            post(
                &uri(author.id, author_char),
                Some(&auth),
                r#"{"reportType":"profileName"}"#,
            )
            .to_request(),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let rows = stored(&mut conn).await;
        assert_eq!(rows[1].report_type, "profileName");
        assert_eq!(rows[1].message_text, None);
        assert_eq!(rows[1].reporter_character_id, None);

        // Rate limit: up to 20 in the hour (2 so far), the 21st is a 429 and not stored.
        for i in 3..=super::MAX_REPORTS_PER_HOUR {
            let res = http::call_service(
                &app,
                post(&uri(author.id, author_char), Some(&auth), BODY).to_request(),
            )
            .await;
            assert_eq!(res.status(), StatusCode::OK, "report {i}");
        }
        let res = http::call_service(
            &app,
            post(&uri(author.id, author_char), Some(&auth), BODY).to_request(),
        )
        .await;
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            stored(&mut conn).await.len() as i64,
            super::MAX_REPORTS_PER_HOUR
        );

        // Per reporter: another player is not limited by the first one's reports.
        let other_auth = login(&global, author.id, author.secret_id);
        let res = http::call_service(
            &app,
            post(&uri(reporter.id, reporter_char), Some(&other_auth), BODY).to_request(),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);

        // Reports older than an hour no longer count.
        conn.batch_execute("UPDATE character_reports SET created_at = now() - interval '2 hours'")
            .await
            .unwrap();
        let res = http::call_service(
            &app,
            post(&uri(author.id, author_char), Some(&auth), BODY).to_request(),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);

        teardown(&admin_url, &schema, conn).await;
    }
}
