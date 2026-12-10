//! Announcements authored on the website (`/admin/announcements`).
//!
//! # Split of responsibilities
//!
//! An announcement is only a pointer in the feed: `{id, startTime, ttl,
//! assetUrl}`. The client then fetches `<assetUrl>/manifest.ms`, its language's
//! `<code>.json` and the image the json names. For these, all of that is served
//! by the WEBSITE under the edge's `news/` namespace — copy, artwork, the
//! placeholders filled in at serve time — so editing a title or swapping a
//! picture never touches this server.
//!
//! What this server holds is the SCHEDULE: which ids the feed lists and when.
//! The website replaces the whole set on every save through the token-gated
//! dev route below, so a row here is exactly an enabled announcement there.
//! The table is created at startup (`ensure_table`), like the developer lock's,
//! so a binary landing before the migration still works.
//!
//! A failure to read the table costs only these banners, never the feed: the
//! season, gift and calendar banners keep working (see `announcements.rs`).

use std::sync::Arc;

use actix_web::{
    HttpRequest, get,
    http::StatusCode,
    post,
    web::{self, Json},
};
use blades_lib::static_data::Announcement;
use diesel::{
    QueryableByName,
    sql_types::{BigInt, Integer, Uuid as SqlUuid},
};
use diesel_async::{
    AsyncConnection, AsyncPgConnection, RunQueryDsl, scoped_futures::ScopedFutureExt,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    ServerGlobal,
    admin::{IMPORT_SERVICE_ID, check_import_token},
    error::BladeApiError,
};

pub(crate) const TABLE_DDL: &str =
    include_str!("../../migrations/2026-12-10-000000-0000_authored_announcements/up.sql");

/// The path prefix the edge (and the VPN addon) route to the website. Must stay
/// in step with `edge/nginx/conf.d/newblades-game.conf` and
/// `mitmproxy/announcement_manifests.py` in the platform repo.
pub const NAMESPACE: &str = "news";

/// A ceiling, not a target: the client shows one banner per hook, and a feed of
/// hundreds is a mistake on the website, not a schedule.
pub const MAX_ANNOUNCEMENTS: usize = 50;

pub(crate) async fn ensure_table(pool: &crate::DbPool) {
    let Ok(mut conn) = pool.get().await else {
        log::warn!("[announcements] no connection to ensure authored_announcements");
        return;
    };
    if let Err(e) = diesel_async::SimpleAsyncConnection::batch_execute(&mut conn, TABLE_DDL).await {
        log::warn!("[announcements] could not ensure authored_announcements: {e}");
    }
}

/// One scheduled announcement, as stored and as the website sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, QueryableByName)]
#[serde(rename_all = "camelCase")]
pub struct AuthoredAnnouncement {
    #[diesel(sql_type = SqlUuid)]
    pub id: Uuid,
    #[diesel(sql_type = BigInt)]
    pub start_time: i64,
    #[diesel(sql_type = BigInt)]
    pub end_time: i64,
    #[diesel(sql_type = Integer)]
    #[serde(default)]
    pub priority: i32,
}

/// The feed entry for one authored announcement.
///
/// The asset url is minted on retail's host like every other banner, and the
/// feed's last step (`reachable_asset_url`) moves it to the edge host for a
/// no-VPN client. `ttl` is the announcement's own end: the client stores it as
/// `AnnouncementEndTime` and stops showing the banner then.
pub fn to_feed_entry(a: &AuthoredAnnouncement) -> Announcement {
    Announcement {
        id: a.id.to_string(),
        r#type: "BASIC".into(),
        start_time: a.start_time,
        ttl: a.end_time,
        asset_url: format!(
            "https://announcements.blades.bgs.services/{NAMESPACE}/{}",
            a.id
        ),
    }
}

/// Those of `rows` that are live at `now`, highest priority first.
///
/// Filtered here as well as in SQL so the rule is testable without a database.
/// An announcement that has not started is left out rather than sent early:
/// the client would cache it and the website's preview of "not yet" would lie.
pub fn live_entries(rows: &[AuthoredAnnouncement], now: i64) -> Vec<Announcement> {
    let mut live: Vec<&AuthoredAnnouncement> = rows
        .iter()
        .filter(|a| a.start_time <= now && a.end_time > now)
        .collect();
    live.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then(a.start_time.cmp(&b.start_time))
            .then(a.id.cmp(&b.id))
    });
    live.into_iter().map(to_feed_entry).collect()
}

const SELECT_ALL_SQL: &str = "SELECT id, start_time, end_time, priority \
     FROM authored_announcements ORDER BY priority DESC, start_time, id";

const SELECT_LIVE_SQL: &str = "SELECT id, start_time, end_time, priority \
     FROM authored_announcements WHERE start_time <= $1 AND end_time > $1";

pub async fn all(
    conn: &mut AsyncPgConnection,
) -> Result<Vec<AuthoredAnnouncement>, diesel::result::Error> {
    diesel::sql_query(SELECT_ALL_SQL).load(conn).await
}

/// The live authored banners for the feed.
pub async fn live(
    conn: &mut AsyncPgConnection,
    now: i64,
) -> Result<Vec<Announcement>, diesel::result::Error> {
    let rows: Vec<AuthoredAnnouncement> = diesel::sql_query(SELECT_LIVE_SQL)
        .bind::<BigInt, _>(now)
        .load(conn)
        .await?;
    Ok(live_entries(&rows, now))
}

/// Why a replacement set is refused, as a stable code inside `IMPORT_SERVICE_ID`.
#[derive(Debug, PartialEq, Eq)]
pub enum Invalid {
    TooMany,
    EmptyWindow,
    Duplicate,
}

impl Invalid {
    fn code(&self) -> u64 {
        match self {
            Invalid::TooMany => 140,
            Invalid::EmptyWindow => 141,
            Invalid::Duplicate => 142,
        }
    }
}

/// Check a replacement set before anything is written.
pub fn validate(set: &[AuthoredAnnouncement]) -> Result<(), Invalid> {
    if set.len() > MAX_ANNOUNCEMENTS {
        return Err(Invalid::TooMany);
    }
    let mut seen = std::collections::HashSet::new();
    for a in set {
        if a.end_time <= a.start_time || a.start_time < 0 {
            return Err(Invalid::EmptyWindow);
        }
        if !seen.insert(a.id) {
            return Err(Invalid::Duplicate);
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceRequest {
    pub announcements: Vec<AuthoredAnnouncement>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResponse {
    pub announcements: Vec<AuthoredAnnouncement>,
}

fn unavailable() -> BladeApiError {
    BladeApiError::new(StatusCode::SERVICE_UNAVAILABLE, IMPORT_SERVICE_ID, 5)
}

/// `GET /…/dev/v1/authored-announcements` — the stored schedule.
#[get("/blades.bgs.services/api/dev/v1/authored-announcements")]
pub async fn list_authored_announcements(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
) -> Result<Json<ListResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let mut conn = app_state.db_pool.get().await.map_err(|_| unavailable())?;
    let announcements = all(&mut conn).await.map_err(|e| {
        log::warn!("authored announcements: list failed: {e}");
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 143)
    })?;
    Ok(Json(ListResponse { announcements }))
}

/// `POST /…/dev/v1/authored-announcements {announcements:[…]}` — replace the
/// whole schedule. Replace-all rather than upsert so a disabled or deleted
/// announcement on the website cannot linger here.
#[post("/blades.bgs.services/api/dev/v1/authored-announcements")]
pub async fn replace_authored_announcements(
    req: HttpRequest,
    app_state: web::Data<Arc<ServerGlobal>>,
    body: web::Json<ReplaceRequest>,
) -> Result<Json<ListResponse>, BladeApiError> {
    check_import_token(&app_state, &req)?;
    let set = body.into_inner().announcements;
    validate(&set)
        .map_err(|e| BladeApiError::new(StatusCode::BAD_REQUEST, IMPORT_SERVICE_ID, e.code()))?;
    let now = crate::arena::arena_season::now_unix();
    let mut conn = app_state.db_pool.get().await.map_err(|_| unavailable())?;
    let to_write = set.clone();
    conn.transaction::<_, diesel::result::Error, _>(|conn| {
        async move {
            diesel::sql_query("DELETE FROM authored_announcements")
                .execute(conn)
                .await?;
            for a in &to_write {
                diesel::sql_query(
                    "INSERT INTO authored_announcements \
                     (id, start_time, end_time, priority, published_at) \
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .bind::<SqlUuid, _>(a.id)
                .bind::<BigInt, _>(a.start_time)
                .bind::<BigInt, _>(a.end_time)
                .bind::<Integer, _>(a.priority)
                .bind::<BigInt, _>(now)
                .execute(conn)
                .await?;
            }
            Ok(())
        }
        .scope_boxed()
    })
    .await
    .map_err(|e| {
        log::warn!("authored announcements: replace failed: {e}");
        BladeApiError::new(StatusCode::INTERNAL_SERVER_ERROR, IMPORT_SERVICE_ID, 144)
    })?;
    log::info!(
        "authored announcements: schedule replaced ({} entries)",
        set.len()
    );
    Ok(Json(ListResponse { announcements: set }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(id: u128, start: i64, end: i64, priority: i32) -> AuthoredAnnouncement {
        AuthoredAnnouncement {
            id: Uuid::from_u128(id),
            start_time: start,
            end_time: end,
            priority,
        }
    }

    #[test]
    fn only_announcements_inside_their_window_are_listed() {
        let rows = [a(1, 100, 200, 0), a(2, 300, 400, 0), a(3, 0, 150, 0)];
        let ids: Vec<String> = live_entries(&rows, 150).into_iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![Uuid::from_u128(1).to_string()]);
        // The end is exclusive, the start inclusive.
        assert_eq!(live_entries(&rows, 100).len(), 2);
        assert!(live_entries(&rows, 200).is_empty());
    }

    #[test]
    fn higher_priority_comes_first() {
        let rows = [a(1, 0, 10, 1), a(2, 0, 10, 5), a(3, 0, 10, 3)];
        let ids: Vec<String> = live_entries(&rows, 5).into_iter().map(|e| e.id).collect();
        assert_eq!(
            ids,
            vec![2u128, 3, 1]
                .into_iter()
                .map(|i| Uuid::from_u128(i).to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_entry_points_at_the_news_namespace_with_its_own_window() {
        let e = to_feed_entry(&a(7, 100, 200, 0));
        assert_eq!(
            e.asset_url,
            format!(
                "https://announcements.blades.bgs.services/news/{}",
                Uuid::from_u128(7)
            )
        );
        assert_eq!((e.start_time, e.ttl), (100, 200));
        assert_eq!(e.r#type, "BASIC");
    }

    #[test]
    fn a_bad_set_is_refused_before_anything_is_written() {
        assert_eq!(validate(&[a(1, 10, 10, 0)]), Err(Invalid::EmptyWindow));
        assert_eq!(
            validate(&[a(1, 0, 10, 0), a(1, 0, 20, 0)]),
            Err(Invalid::Duplicate)
        );
        let many: Vec<_> = (0..=MAX_ANNOUNCEMENTS as u128)
            .map(|i| a(i, 0, 1, 0))
            .collect();
        assert_eq!(validate(&many), Err(Invalid::TooMany));
        assert_eq!(validate(&[a(1, 0, 10, 0), a(2, 5, 6, 2)]), Ok(()));
        assert_eq!(validate(&[]), Ok(()));
    }

    #[test]
    fn the_wire_shape_is_camel_case() {
        let body: ReplaceRequest = serde_json::from_str(
            r#"{"announcements":[{"id":"00000000-0000-0000-0000-000000000007","startTime":1,"endTime":2,"priority":3}]}"#,
        )
        .unwrap();
        assert_eq!(body.announcements, vec![a(7, 1, 2, 3)]);
    }
}
