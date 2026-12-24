use std::sync::Arc;
use std::sync::atomic::Ordering;

use actix_web::{HttpRequest, HttpResponse, get, post, web};
use diesel_async::RunQueryDsl;
use serde::{Deserialize, Serialize};

use crate::ServerGlobal;
use crate::arena::matchmaker::MatchmakerCommand;

const ARENA_DRAIN_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

async fn resume_matchmaker(state: &ServerGlobal) -> bool {
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    if state
        .arena
        .matchmaker_tx
        .send(MatchmakerCommand::Resume { ack: ack_tx })
        .is_err()
    {
        return false;
    }

    matches!(
        tokio::time::timeout(ARENA_DRAIN_ACK_TIMEOUT, ack_rx).await,
        Ok(Ok(()))
    )
}

#[derive(diesel::QueryableByName)]
struct HealthProbe {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    schema_ready: bool,
}

/// Operational health, deliberately separate from the retail status payload.
/// A 200 proves both the HTTP process and its PostgreSQL pool can execute a
/// query; pool/schema failures become 503 so Docker and deploy checks fail.
#[get("/healthz")]
async fn healthz(state: web::Data<Arc<ServerGlobal>>) -> HttpResponse {
    let Ok(mut conn) = state.db_pool.get().await else {
        return HttpResponse::ServiceUnavailable().json(serde_json::json!({
            "ok": false,
            "database": "pool-unavailable"
        }));
    };
    match diesel::sql_query("SELECT to_regclass('public.users') IS NOT NULL AS schema_ready")
        .get_result::<HealthProbe>(&mut conn)
        .await
    {
        Ok(HealthProbe { schema_ready: true }) => {
            let registry = &state.arena.registry;
            let active_matches = registry.active_count();
            // Reading through `observe_capacity` keeps the full episode honest even
            // when nobody is queueing — the owner alert polls this.
            registry.observe_capacity(std::time::Instant::now());
            let capacity = registry.capacity.snapshot();
            HttpResponse::Ok().json(serde_json::json!({
                "ok": true,
                "database": "ok",
                "arenaActiveMatches": active_matches,
                "arenaMaxMatches": registry.max_matches,
                "arenaFreeSlots": registry.free_slots(),
                "arenaSearching": state.arena.active_tickets.searching_count(),
                "arenaFullSince": capacity.full_since_unix,
                "arenaFullEpisodes": capacity.episodes,
                "arenaCapacityRefusals": capacity.refusals,
                "arenaDebugHold": state.arena.registry.debug_hold_active(),
                "arenaAcceptingMatches": std::sync::atomic::AtomicBool::load(
                    &state.arena.accepting_matches,
                    Ordering::Acquire,
                ),
            }))
        }
        Ok(_) => HttpResponse::ServiceUnavailable().json(serde_json::json!({
            "ok": false,
            "database": "schema-not-ready"
        })),
        Err(error) => {
            log::error!("healthz: database query failed: {error}");
            HttpResponse::ServiceUnavailable().json(serde_json::json!({
                "ok": false,
                "database": "query-failed"
            }))
        }
    }
}

/// Put the old process into deployment-drain mode. Token-gated because this makes
/// matchmaking temporarily unavailable. The actor acknowledgement is essential: by
/// the time this returns, the actor has stopped resolving queued tickets; only
/// `arenaActiveMatches` still needs to reach zero.
#[post("/healthz/arena-drain")]
pub async fn arena_drain(
    req: HttpRequest,
    state: web::Data<Arc<ServerGlobal>>,
) -> Result<HttpResponse, crate::BladeApiError> {
    crate::admin::check_import_token(&state, &req)?;
    state
        .arena
        .accepting_matches
        .store(false, Ordering::Release);

    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    if state
        .arena
        .matchmaker_tx
        .send(MatchmakerCommand::Drain { ack: ack_tx })
        .is_err()
    {
        return Ok(HttpResponse::ServiceUnavailable().json(serde_json::json!({
            "ok": false,
            "error": "matchmaker-unavailable",
        })));
    }

    match tokio::time::timeout(ARENA_DRAIN_ACK_TIMEOUT, ack_rx).await {
        Ok(Ok(held_tickets)) => Ok(HttpResponse::Ok().json(serde_json::json!({
            "ok": true,
            "failedQueuedTickets": 0,
            "heldQueuedTickets": held_tickets,
            "activeMatches": state.arena.registry.active_count(),
        }))),
        _ => {
            if resume_matchmaker(&state).await {
                state.arena.accepting_matches.store(true, Ordering::Release);
            }
            Ok(HttpResponse::ServiceUnavailable().json(serde_json::json!({
                "ok": false,
                "error": "drain-ack-timeout",
            })))
        }
    }
}

/// Re-open matchmaking when a pending deployment is deferred or fails before the
/// process is replaced. A successful replacement does not need this: the new process
/// starts accepting matches by default.
#[post("/healthz/arena-resume")]
pub async fn arena_resume(
    req: HttpRequest,
    state: web::Data<Arc<ServerGlobal>>,
) -> Result<HttpResponse, crate::BladeApiError> {
    crate::admin::check_import_token(&state, &req)?;
    if resume_matchmaker(&state).await {
        state.arena.accepting_matches.store(true, Ordering::Release);
        Ok(HttpResponse::Ok().json(serde_json::json!({ "ok": true })))
    } else {
        state
            .arena
            .accepting_matches
            .store(false, Ordering::Release);
        Ok(HttpResponse::ServiceUnavailable().json(serde_json::json!({
            "ok": false,
            "error": "matchmaker-unavailable",
        })))
    }
}

/// The systems retail's status feed lists, in its order.
const STATUS_SYSTEMS: [&str; 9] = [
    "authentication",
    "game",
    "pvp",
    "guilds",
    "events",
    "social",
    "quests",
    "challenges",
    "shops",
];

/// The maintenance switch: `maintenance.json` in the `--static-data` directory,
/// read on every status request so it can be dropped in (and removed) without a
/// restart. No file means every system is online — the feed is then exactly what
/// it always was.
///
/// ```json
/// {"systems": ["game"], "startTime": 1766570000000, "estimatedEndTime": 1766573600000}
/// ```
///
/// `systems` missing or empty = every system. Times are Unix milliseconds;
/// `estimatedEndTime` missing = retail's no-end-time dialog. `enabled: false`
/// keeps the file but switches it off.
const MAINTENANCE_FILE: &str = "maintenance.json";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Maintenance {
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default)]
    systems: Vec<String>,
    start_time: Option<i64>,
    estimated_end_time: Option<i64>,
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusResponse {
    ttl: u64,
    systems: Vec<StatusEntryResponse>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StatusEntryResponse {
    name: &'static str,
    status: &'static str,
    /// Retail's client (`MaintenanceServiceStatus.TryParseJsonData`) reads the
    /// outage window ONLY from this object on a system entry, and casts both
    /// times to Int64 — so they are integers, never strings or floats. Absent
    /// while the system is online.
    #[serde(skip_serializing_if = "Option::is_none")]
    outage: Option<OutageResponse>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutageResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    start_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated_end_time: Option<i64>,
}

/// The feed for a maintenance state. The client treats exactly `"online"`
/// (ordinal, case-sensitive) as up and anything else as down, so a system under
/// maintenance says `"offline"` and carries the `outage` object.
fn build_status(maintenance: Option<&Maintenance>) -> StatusResponse {
    let active = maintenance.filter(|m| m.enabled);
    let systems = STATUS_SYSTEMS
        .iter()
        .map(|&name| {
            let down =
                active.filter(|m| m.systems.is_empty() || m.systems.iter().any(|s| s == name));
            match down {
                None => StatusEntryResponse {
                    name,
                    status: "online",
                    outage: None,
                },
                Some(m) => StatusEntryResponse {
                    name,
                    status: "offline",
                    outage: Some(OutageResponse {
                        start_time: m.start_time,
                        estimated_end_time: m.estimated_end_time,
                    }),
                },
            }
        })
        .collect();
    StatusResponse { ttl: 300, systems }
}

/// Read the maintenance switch. A missing file is the normal state; an unreadable
/// one is logged and ignored, so a typo cannot lock every player out.
async fn read_maintenance(static_data_path: &std::path::Path) -> Option<Maintenance> {
    let path = static_data_path.join(MAINTENANCE_FILE);
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!(
                "status: cannot read {}: {e}; reporting online",
                path.display()
            );
            return None;
        }
    };
    match serde_json::from_slice::<Maintenance>(&bytes) {
        Ok(m) => Some(m),
        Err(e) => {
            log::warn!(
                "status: {} is not valid ({e}); reporting online",
                path.display()
            );
            None
        }
    }
}

#[get("announcements.blades.bgs.services/status/status.json")]
async fn check_status(state: web::Data<Arc<ServerGlobal>>) -> web::Json<StatusResponse> {
    let maintenance = read_maintenance(&state.static_data_path).await;
    web::Json(build_status(maintenance.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(m: Option<&Maintenance>) -> serde_json::Value {
        serde_json::to_value(build_status(m)).unwrap()
    }

    /// No switch: the same nine systems, all exactly "online", no outage key.
    #[test]
    fn without_maintenance_every_system_is_online_and_has_no_outage() {
        let body = feed(None);
        assert_eq!(body["ttl"], 300);
        let systems = body["systems"].as_array().unwrap();
        assert_eq!(systems.len(), 9);
        for (entry, name) in systems.iter().zip(STATUS_SYSTEMS) {
            assert_eq!(entry["name"], name);
            assert_eq!(entry["status"], "online");
            assert!(entry.get("outage").is_none(), "{entry}");
            assert_eq!(entry.as_object().unwrap().len(), 2, "{entry}");
        }
    }

    /// B3: a system under maintenance is not "online" and carries `outage` with
    /// integer times inside it — never on the entry itself.
    #[test]
    fn a_system_under_maintenance_carries_the_outage_object_with_integer_times() {
        let m = Maintenance {
            enabled: true,
            systems: vec!["game".into(), "authentication".into()],
            start_time: Some(1_766_570_000_000),
            estimated_end_time: Some(1_766_573_600_000),
        };
        let body = feed(Some(&m));
        for entry in body["systems"].as_array().unwrap() {
            let name = entry["name"].as_str().unwrap();
            if name == "game" || name == "authentication" {
                assert_ne!(entry["status"], "online", "{entry}");
                let outage = &entry["outage"];
                assert!(outage["estimatedEndTime"].is_i64(), "{entry}");
                assert_eq!(outage["estimatedEndTime"], 1_766_573_600_000i64);
                assert!(outage["startTime"].is_i64(), "{entry}");
                assert!(entry.get("estimatedEndTime").is_none(), "{entry}");
                assert!(entry.get("startTime").is_none(), "{entry}");
            } else {
                assert_eq!(entry["status"], "online", "{entry}");
                assert!(entry.get("outage").is_none(), "{entry}");
            }
        }
    }

    /// An empty system list means all of them; no end time means the key is left
    /// out (retail's no-time form), not sent as null.
    #[test]
    fn empty_system_list_means_all_and_a_missing_end_time_is_omitted() {
        let m: Maintenance = serde_json::from_str("{}").unwrap();
        let body = feed(Some(&m));
        for entry in body["systems"].as_array().unwrap() {
            assert_eq!(entry["status"], "offline");
            assert!(entry["outage"].is_object(), "{entry}");
            assert!(entry["outage"].get("estimatedEndTime").is_none(), "{entry}");
        }
    }

    /// Control: `enabled: false` is the online feed.
    #[test]
    fn a_disabled_switch_is_the_online_feed() {
        let m: Maintenance =
            serde_json::from_str(r#"{"enabled":false,"estimatedEndTime":5}"#).unwrap();
        assert_eq!(feed(Some(&m)), feed(None));
    }

    /// The handler's file reader: absent → None, valid → parsed, garbage → None.
    #[tokio::test]
    async fn maintenance_file_is_read_from_the_static_dir() {
        let dir = std::env::temp_dir().join(format!("status-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(read_maintenance(&dir).await.is_none());
        std::fs::write(dir.join(MAINTENANCE_FILE), r#"{"estimatedEndTime":42}"#).unwrap();
        assert_eq!(
            read_maintenance(&dir).await.unwrap().estimated_end_time,
            Some(42)
        );
        std::fs::write(dir.join(MAINTENANCE_FILE), "not json").unwrap();
        assert!(read_maintenance(&dir).await.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
