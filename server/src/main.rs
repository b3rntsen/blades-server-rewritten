use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use actix_files::Files;
use actix_web::{
    App, HttpServer,
    dev::Service,
    http::header::{HeaderName, HeaderValue},
    main,
    web::{Data, JsonConfig},
};
use anyhow::{Context, Result};
use bb8::Pool;
use blades_lib::features::level_up::LevelUpData;
use blades_lib::game_data::GameData;
use blades_lib::static_data::StaticData;
use clap::{Parser, Subcommand};
use diesel_async::{AsyncPgConnection, pooled_connection::AsyncDieselConnectionManager};
use log::debug;

/// Connections in the Postgres pool. See the comment at the pool builder: the
/// database is configured with `max_connections = 20`, so this must stay well
/// under it.
const DB_POOL_MAX: u32 = 10;

/// Connections in the new-app world's pool (testers only). Counted against the
/// same `max_connections = 20` as [`DB_POOL_MAX`]: 10 + 4 leaves headroom.
const DB_POOL_NEW_APP_MAX: u32 = 4;

mod abyss;
mod admin;
mod ai_mimic_alt;
mod alt_roll;
mod analytics;
mod analytics_events;
mod announcements;
mod arena;
#[cfg(test)]
mod bodiless_post_tests;
mod authored_announcements;
mod authentification;
mod challenge;
mod character;
mod character_data;
mod character_name_lookup;
mod character_names;
mod character_ops;
mod character_report;
mod chest_autosell;
mod hidden_items;
mod chests;
mod community_hunt;
mod craft;
mod credentials;
mod daily_reward;
mod december;
mod dev_alt_lock;
mod dungeon;
mod dungeon_update;
#[cfg(test)]
mod economy_audit;
mod enchant_pity;
mod error;
mod event_quests;
mod fixed_templates;
mod free_for_all;
mod gameevent;
mod global_gift;
mod global_shop;
mod guild;
mod guild_admin;
mod guild_manage;
mod guild_policy;
mod inventory;
mod jewelry_grade;
mod jewelry_roll;
mod json_db;
mod log_redact;
mod neutral_prefix;
mod new_year_backpack;
pub mod models;
mod player_activity;
mod quest;
mod realm;
mod removed_from_shop;
mod repair;
mod route_registration;
mod salvage;
pub mod schema;
mod session;
mod shop;
mod shop_gen;
mod social;
mod starter_pack;
mod static_loader;
mod status;
mod supporter_agents;
mod testchar;
mod town;
mod town_construction;
mod town_name;
mod town_rules;
mod util;
mod wallet;
mod xp_bank;

pub use error::BladeApiError;
use uuid::Uuid;

use crate::event_quests::EventQuestData;
use crate::session::{SessionLookedUpMaybe, SessionStore};

#[derive(Parser)]
#[command(name = "blade")]
#[command(about = "Blade server", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the server
    Run {
        /// Database connection string.
        ///
        /// Prefer the ENVIRONMENT. Passing it as an argument puts the database
        /// password in `/proc/<pid>/cmdline`, which is world-readable: any
        /// unprivileged local account can read it out of `ps aux`, and this box
        /// hosts more than this service. `hide_env_values` keeps it out of
        /// `--help` output too.
        #[arg(short, long, env = "ARENA_DATABASE_URL", hide_env_values = true)]
        connection_string: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        port: u16,
        #[arg(long)]
        static_data: PathBuf,
    },
    /// Backfill fixed Gems for arena promotions reached before #413 deployed.
    BackfillArenaPromotionGems {
        /// Database connection string.
        #[arg(short, long, env = "ARENA_DATABASE_URL", hide_env_values = true)]
        connection_string: String,
        /// Write the grants. Omit for a dry-run report.
        #[arg(long)]
        apply: bool,
        /// Unix seconds when the live arena-promotion Gem grant first deployed.
        #[arg(long, default_value_t = arena::promotion_gem_backfill::DEFAULT_LIVE_GRANT_START_SECS)]
        live_grant_start_secs: i64,
    },
    /// Dry run of the XP bank (#425): per character and parked version, what
    /// raising ARENA_MAX_PLAYER_LEVEL above 100 would bank. Read-only. The bank
    /// itself is applied by `run` at startup when the cap is above 100.
    #[command(name = "bank-xp-past-100")]
    BankXpPast100 {
        /// Database connection string.
        #[arg(short, long, env = "ARENA_DATABASE_URL", hide_env_values = true)]
        connection_string: String,
        /// The static data directory holding level_rewards.json.
        #[arg(long)]
        static_data: PathBuf,
    },
}

type PgManager = AsyncDieselConnectionManager<AsyncPgConnection>;

/// The database, split by [`realm`]: the real world's pool and, when the
/// new-app world is switched on ([`realm::NEW_APP_ENV`]), a second pool whose
/// connections use `search_path = newapp, public`. [`DbPool::get`] picks by the
/// current task's realm, so handler code is the same for both worlds.
#[derive(Clone)]
pub struct DbPool {
    real: Pool<PgManager>,
    new_app: Option<Pool<PgManager>>,
}

pub type DbConn<'a> = bb8::PooledConnection<'a, PgManager>;
pub type DbPoolError = bb8::RunError<diesel_async::pooled_connection::PoolError>;

impl From<Pool<PgManager>> for DbPool {
    fn from(real: Pool<PgManager>) -> Self {
        DbPool {
            real,
            new_app: None,
        }
    }
}

impl DbPool {
    /// A connection of the current task's realm ([`realm::current`]).
    pub async fn get(&self) -> Result<DbConn<'_>, DbPoolError> {
        self.get_in(realm::current()).await
    }

    /// A connection of `realm`. A new-app request with no new-app pool FAILS
    /// rather than falling back to the real world: fail closed, never write a
    /// new-app session's play into the real data.
    pub async fn get_in(&self, realm: realm::Realm) -> Result<DbConn<'_>, DbPoolError> {
        match realm {
            realm::Realm::Real => self.real.get().await,
            realm::Realm::NewApp => match &self.new_app {
                Some(p) => p.get().await,
                None => {
                    log::error!("new-app world: request in the new world but no new-app pool");
                    Err(bb8::RunError::TimedOut)
                }
            },
        }
    }

    /// Add the new world's pool (startup, when [`realm::enabled`]).
    pub fn with_new_app(mut self, pool: Pool<PgManager>) -> Self {
        self.new_app = Some(pool);
        self
    }

    pub fn has_new_app(&self) -> bool {
        self.new_app.is_some()
    }
}

/// A connection manager whose connections use the new world's schema first.
fn new_app_manager(url: &str) -> PgManager {
    use diesel_async::AsyncConnection;
    use diesel_async::pooled_connection::ManagerConfig;
    use futures_util::FutureExt;
    let mut config = ManagerConfig::<AsyncPgConnection>::default();
    config.custom_setup = Box::new(|url| {
        async move {
            let mut conn = AsyncPgConnection::establish(url).await?;
            diesel_async::SimpleAsyncConnection::batch_execute(
                &mut conn,
                "SET search_path TO newapp, public",
            )
            .await
            .map_err(diesel::ConnectionError::CouldntSetupConfiguration)?;
            Ok(conn)
        }
        .boxed()
    });
    AsyncDieselConnectionManager::new_with_config(url, config)
}

pub struct ServerGlobal {
    pub db_pool: DbPool,

    pub session_store: SessionStore,

    pub static_data_path: PathBuf,

    pub game_data: GameData,

    /// Capture-derived static definitions (gifts, announcements, …) loaded at
    /// startup from JSON files in the `--static-data` directory. Empty parts
    /// degrade gracefully (see [`static_loader`]).
    pub static_data: StaticData,

    /// Full ("max") durability per `(itemTemplateId, temperingLevel)` plus the
    /// gold price of a repair — `item_durability.json` + `repair_costs.json`, both
    /// generated from the APK by `script/extract_item_repair_data.py`.
    /// `GameData` (`parsed.json`) carries no durability, and the previous
    /// capture-derived table covered only 218 of 1113 templates at an average of
    /// 1.44 of the 11 temper levels, which made "Repair all" silently skip most
    /// items (tracker #30). Missing/invalid files load empty and repair falls back
    /// to [`blades_lib::features::repair::DEFAULT_DURABILITY`] rather than leaving
    /// gear damaged.
    pub repair_data: blades_lib::features::repair::RepairData,

    /// Faithful town game-data extracted from the APK bundles (server/data/static/):
    /// building upgrade cost/time/material tables, town job-pool definitions, and the
    /// appearance-change currency cost. Raw JSON parsed by the town/quest/character
    /// handlers; a missing/invalid file loads as `Null` and that feature degrades
    /// gracefully (no panic at startup).
    pub building_upgrades: serde_json::Value,
    /// Measured town XP per building restyle, keyed `typeId/level/styleId`. See
    /// `town::prestige_on_style_change`.
    pub style_prestige: serde_json::Value,
    /// The GLOBAL "pay gems to skip a running timer" curve, parsed once at startup
    /// out of `building_upgrades.json`'s `_meta.skipTimeCostTable` (the same
    /// `SkipTimeCostTable` asset retail used for BOTH town construction and
    /// crafting — see [`blades_lib::economy::skip_time`]).
    ///
    /// `None` when the static file predates the table — `deploy/static/` is a bind
    /// mount that merging does NOT ship, so this is the state between a merge and
    /// `deploy/arena.sh static`. Handlers then charge nothing rather than guessing a
    /// price: a few free speed-ups are recoverable, a wrong gem debit is not.
    pub skip_time_costs: Option<blades_lib::economy::skip_time::SkipTimeCostTable>,

    pub job_pools: serde_json::Value,

    pub appearance_change_cost: serde_json::Value,

    /// Authored, admin-editable per-level town-shop STOCK generation config
    /// (`shop_stock.json`). Drives [`shop_gen::generate_catalog`] so a vendor
    /// stocks level-appropriate items. A missing/invalid file loads as an empty
    /// config; the shop endpoint then falls back to the capture-derived templates
    /// (never empty). Pure data — a future admin route can hot-reload it.
    pub shop_stock: shop_gen::ShopStockConfig,

    /// What a town merchant pays for the player's items — APK `ItemTemplate.
    /// _sellValue` scaled by the temper multiplier, plus enchantment tier values
    /// (`item_sell_values.json` + `enchant_values.json`, both built by
    /// `script/extract_shop_economy_data.py`). Replaces a flat 50-gold-per-item
    /// placeholder that was ~75x below the retail median (tracker #30). Missing
    /// files load empty and the merchant offers 0, logged at startup.
    pub sell_prices: blades_lib::features::merchant::SellPrices,

    /// Data array containing item and currency arrays for levelup.
    pub level_up_data: blades_lib::features::level_up::LevelUpData,

    pub arena: Arc<arena::matchmaker::ArenaGlobal>,

    /// Static dev token for the `/api/dev/v1/import-character` endpoint, read
    /// from `ARENA_IMPORT_TOKEN` at startup. `None` (unset) disables the
    /// endpoint entirely. Never a game session — this is for our own tooling.
    pub arena_import_token: Option<String>,

    /// **DEBUG.** Token gating the experimental arena packet-injection routes
    /// (`/arena/debug/{peers,inject}`), read from `ARENA_DEBUG_TOKEN`. When unset,
    /// those routes fall back to `arena_import_token`; with neither set they 503
    /// (disabled). For our own debugging only — never a game session.
    pub arena_debug_token: Option<String>,

    pub event_quests: event_quests::EventQuestData,

    /// Dev override: when set (env `ARENA_DEV_LOGIN_USER_ID` = a `users.id` UUID),
    /// EVERY anonymous login resolves to this user, so a freshly-installed client
    /// lands on a Transfer'd character instead of a new empty account (there is no
    /// Bethesda/Google identity to map to). Unset in normal operation.
    pub dev_login_user_id: Option<uuid::Uuid>,
}

/// Say WHY a JSON body was rejected, then reject it exactly as actix would have.
///
/// A body that fails to deserialize is answered 400 by the `Json` extractor before
/// any handler runs, so the handler's own logging never sees it. The access log
/// then shows a bare `status=400` and nothing else, which is how the first
/// quest's chest (tracker #8) cost a day: the reason, `invalid value: integer
/// \`-1\`, expected u32`, was only ever in the response body. The response is
/// unchanged; this only adds the line.
/// App-wide JSON body limit (M5, security review 2026-11-24). This is actix's own
/// default, which every game route ran under from April until 2026-08-21 without
/// a rejection; it was raised to 16 MiB app-wide only for character transfers,
/// which now get that through `admin::ImportJson`. Rejections are logged by
/// [`log_rejected_json_body`], so a game route that outgrows it is visible.
pub(crate) const DEFAULT_JSON_LIMIT: usize = 2 * 1024 * 1024;

pub(crate) fn log_rejected_json_body(
    err: actix_web::error::JsonPayloadError,
    req: &actix_web::HttpRequest,
) -> actix_web::Error {
    // serde quotes the offending VALUE in its message ("invalid type: string
    // \"…\""). On the sign-in routes that value can be a password or a login
    // token, so those say only that the body was rejected.
    if req.path().contains("/api/authentication/") {
        log::warn!(
            "json body rejected: {} {} -- (detail withheld on an authentication route)",
            req.method(),
            req.path()
        );
    } else {
        log::warn!(
            "json body rejected: {} {} -- {err}",
            req.method(),
            req.path()
        );
    }
    err.into()
}

#[main]
async fn main() -> Result<()> {
    // `env_logger::init()`, plus the scope that keeps the gear calculator's
    // simulated hits out of the combat log.
    arena::gear_calc::init_logger();
    debug!("logger initialised");

    let cli = Cli::parse();

    match &cli.command {
        Commands::Run {
            connection_string,
            host,
            port,
            static_data,
        } => {
            // Pool size is stated, not defaulted.
            //
            // Postgres on this box runs with `max_connections = 20` (measured,
            // not the 100 default). bb8's own default max_size is 10, so the
            // pool happened to fit — by coincidence, not design. Writing it
            // down means a bb8 upgrade cannot silently raise it past what the
            // database will accept, and it leaves headroom for the migration
            // one-shot and a psql session.
            //
            // Handlers acquire one connection and pass `&mut conn` down, so a
            // request never holds two; 10 is concurrency, not a per-request
            // cost.
            let db_pool: DbPool = Pool::builder()
                .max_size(DB_POOL_MAX)
                .build(AsyncDieselConnectionManager::<AsyncPgConnection>::new(
                    connection_string,
                ))
                .await
                .unwrap()
                .into();
            // The developer lock table, in case the binary lands before the
            // hand-applied migration: every ranking query names it.
            dev_alt_lock::ensure_table(&db_pool).await;
            // Website-authored announcement schedule; same reason.
            authored_announcements::ensure_table(&db_pool).await;
            // Guild exchange requests are keyed by alt (#667); same reason.
            guild::ensure_exchange_alt_column(&db_pool).await;
            // An alt labelled in place keeps its board entries (#832).
            guild::ensure_alt_key_learnt_trigger(&db_pool).await;
            // Join requests are keyed by alt (#832); same reason.
            guild::ensure_applications_by_alt(&db_pool).await;
            // The durable per-day activity record (player-analysis dashboard).
            player_activity::ensure_table(&db_pool).await;
            // The Saturday Free for All (#731): every arena gift query names
            // `arena_fight_gifts.available_from`; same reason.
            arena::arena_event_prizes::ensure_tables(&db_pool).await;

            // Refuse to serve guilds against a schema without their tables: a
            // hand restart or an `arena.sh sync` must never run this binary
            // before `2026-11-23-000000-0000_alts_stay_in_guilds` is applied.
            {
                let mut conn = db_pool.get().await.unwrap();
                if let Err(missing) = guild::required_schema_present(&mut conn).await {
                    log::error!(
                        "refusing to start: {missing} missing — apply \
                         migrations/2026-11-23-000000-0000_alts_stay_in_guilds/up.sql first"
                    );
                    std::process::exit(1);
                }
            }

            // The new-app world (owner decision C): only when NEW_APP_WORLD is
            // on. Mirrors every per-player table into schema `newapp` (tables
            // added by migrations since the last start included), then builds the
            // pool new-app sessions use. Any failure leaves the new world OFF and
            // new-app requests failing closed — never served from the real data.
            let db_pool = if realm::enabled() {
                let ensured = match db_pool.get_in(realm::Realm::Real).await {
                    Ok(mut conn) => {
                        use diesel_async::RunQueryDsl;
                        diesel::sql_query("SELECT public.newapp_ensure_schema()")
                            .execute(&mut conn)
                            .await
                            .map_err(|e| e.to_string())
                    }
                    Err(e) => Err(e.to_string()),
                };
                match ensured {
                    Ok(_) => {
                        let pool = Pool::builder()
                            .max_size(DB_POOL_NEW_APP_MAX)
                            .build(new_app_manager(connection_string))
                            .await
                            .unwrap();
                        log::warn!("new-app world: ON — client6 sessions play in schema newapp");
                        db_pool.with_new_app(pool)
                    }
                    Err(e) => {
                        log::error!(
                            "new-app world: NEW_APP_WORLD is on but newapp_ensure_schema() failed \
                             ({e}); new-app requests will fail closed"
                        );
                        db_pool
                    }
                }
            } else {
                db_pool
            };

            let mut game_data: GameData = {
                let parsed_data_path = static_data.join("parsed.json");
                let mut game_data_file = File::open(&parsed_data_path).unwrap();
                serde_json::from_reader(&mut game_data_file).unwrap()
            };
            // Newblades (non-retail) content, kept out of parsed.json so that file
            // stays pure APK output. Optional: absent or invalid means none, and
            // never a failed start.
            // No runtime consumer yet beyond the merged spawn groups; the log line
            // proves which registry a running server read.
            match blades_lib::game_data::newblades_content::load(
                &static_data.join("newblades_content.json"),
                &mut game_data,
            ) {
                Ok(Some((reg, added))) => log::info!(
                    "[newblades] {} content entr(ies), {added} added spawn group(s) and item clone(s)",
                    reg.content.len()
                ),
                Ok(None) => {}
                Err(e) => log::warn!("[newblades] {e}; no new content loaded"),
            }

            // Repair needs each item's full durability and gold price, neither of
            // which `parsed.json` carries. Both tables are generated from the APK
            // by `script/extract_item_repair_data.py`. A missing or invalid file
            // loads as an empty table rather than panicking at startup; repair then
            // falls back to the game's own DEFAULT_DURABILITY, so gear is still
            // restored to full instead of being silently left damaged.
            let repair_data = {
                let load = |name: &str| -> serde_json::Value {
                    let p = static_data.join(name);
                    match File::open(&p) {
                        Ok(f) => serde_json::from_reader(std::io::BufReader::new(f))
                            .unwrap_or_else(|e| {
                                log::warn!("[repair] invalid {p:?}: {e}; falling back to defaults");
                                serde_json::Value::Null
                            }),
                        Err(e) => {
                            log::warn!("[repair] no {p:?}: {e}; falling back to defaults");
                            serde_json::Value::Null
                        }
                    }
                };
                let data = blades_lib::features::repair::RepairData::from_json(
                    &load("item_durability.json"),
                    &load("repair_costs.json"),
                );
                log::info!(
                    "[repair] durability table: {} templates; repair-cost table: {} templates",
                    data.template_count(),
                    data.cost_template_count()
                );
                data
            };

            // Faithful town game-data extracted from the APK (building upgrade costs,
            // job pools, appearance-change cost). Missing/invalid → Null; the consuming
            // handler degrades gracefully rather than panicking at startup.
            let load_static_json = |name: &str| -> serde_json::Value {
                let p = static_data.join(name);
                match File::open(&p) {
                    Ok(f) => {
                        serde_json::from_reader(std::io::BufReader::new(f)).unwrap_or_else(|e| {
                            log::warn!("[static] invalid {p:?}: {e}; feature degraded to Null");
                            serde_json::Value::Null
                        })
                    }
                    Err(_) => {
                        log::warn!("[static] no {p:?}; feature degraded to Null");
                        serde_json::Value::Null
                    }
                }
            };
            let building_upgrades = load_static_json("building_upgrades.json");
            let style_prestige = load_static_json("style_prestige.json");
            // One global skip-time curve for town construction AND crafting, parsed
            // once here so the handlers don't re-walk the JSON per request. Logged
            // loudly when absent, because "absent" means every speed-up is free —
            // `deploy/static/` is a bind mount and a merge alone does not ship it.
            let skip_time_costs =
                blades_lib::economy::skip_time::SkipTimeCostTable::from_static(&building_upgrades);
            match &skip_time_costs {
                Some(t) => log::info!(
                    "[static] skip-time cost table loaded ({} bands)",
                    t.rate_list.len()
                ),
                None => log::warn!(
                    "[static] building_upgrades.json has no usable _meta.skipTimeCostTable; \
                     speed-ups (speedUp:true) will be FREE until `deploy/arena.sh static` runs"
                ),
            }
            let job_pools = load_static_json("job_pools.json");
            let appearance_change_cost = load_static_json("appearance_change_cost.json");

            // Authored per-level shop-stock generation config. Parsed straight into
            // the typed `ShopStockConfig` (only the `generation` block is read);
            // missing/invalid → empty config and the shop endpoint falls back to the
            // capture-derived templates rather than panicking at startup.
            let shop_stock: shop_gen::ShopStockConfig = {
                let p = static_data.join("shop_stock.json");
                match File::open(&p) {
                    Ok(f) => {
                        serde_json::from_reader(std::io::BufReader::new(f)).unwrap_or_else(|e| {
                            log::warn!(
                                "[shop] invalid {p:?}: {e}; shop stock falls back to templates"
                            );
                            Default::default()
                        })
                    }
                    Err(_) => {
                        log::warn!("[shop] no {p:?}; shop stock falls back to templates");
                        Default::default()
                    }
                }
            };

            // What a town merchant pays for the player's items. Missing/invalid →
            // empty tables and the merchant offers 0 (logged), rather than a panic.
            let sell_prices = {
                let data = blades_lib::features::merchant::SellPrices::from_json(
                    &load_static_json("item_sell_values.json"),
                    &load_static_json("enchant_values.json"),
                );
                if data.is_empty() {
                    log::warn!(
                        "[shop] no sell-price table; town merchants will offer 0 gold for \
                         the player's items"
                    );
                } else {
                    log::info!(
                        "[shop] sell prices: {} templates, {} enchantment properties",
                        data.template_count(),
                        data.enchant_property_count()
                    );
                }
                data
            };

            // Levels past retail's 100 (#425) stay off until ARENA_MAX_PLAYER_LEVEL
            // is raised, which waits on the client pack that extends the client's
            // own level table: a stock client hangs on load at level 101.
            let max_player_level = blades_lib::features::level_up::max_level_from_env(
                std::env::var("ARENA_MAX_PLAYER_LEVEL").ok().as_deref(),
            );
            let level_rewards = LevelUpData::from_json(&load_static_json("level_rewards.json"));
            // Above 100, bank the XP that would carry anyone past 100 BEFORE the
            // cap takes effect and before anything below can serve or write a
            // character (#425, owner 2026-11-24). Falls back to 100 if it cannot.
            let max_player_level =
                xp_bank::ensure_released(&db_pool, &level_rewards, max_player_level).await;
            let level_up_data = level_rewards.with_max_level(max_player_level);
            log::info!(
                "[level] player level cap {} (ARENA_MAX_PLAYER_LEVEL; retail {})",
                level_up_data.max_level(),
                blades_lib::features::level_up::RETAIL_MAX_LEVEL
            );
            let events_json = load_static_json("event_quests.json");
            let events_data = EventQuestData::from_json(&events_json);

            // Build the event dungeon lookup from game_data and event_quests
            let mut event_dungeon_lookup = HashMap::new();
            for (event_id, event) in &game_data.events {
                for (dungeon_id, _) in &event.dungeons {
                    event_dungeon_lookup.insert(*dungeon_id, *event_id);
                }
            }

            for (quest_id, _template) in &events_data.templates {
                event_dungeon_lookup.insert(*quest_id, *quest_id);
            }

            // Capture-derived static definitions (gifts, announcements, …). Missing
            // files degrade gracefully (empty → endpoint returns an empty list).
            let static_data_defs = static_loader::load(&static_data);

            let arena = arena::matchmaker::ArenaGlobal::start(
                arena::config::ArenaConfig::from_env(),
                db_pool.clone(),
            );

            // Phase 5.4 — start the match-end economy writer. The combat engine is
            // synchronous and cannot touch the async pool from inside the ENet tick,
            // so it pushes finished matches onto a queue that this task drains.
            // Without it the victory card's gold / XP / trophies are wire-only and
            // vanish the moment the client re-syncs from REST.
            arena::arena_economy::install(db_pool.clone());
            arena::fairplay_stats::install(db_pool.clone());
            // The match-end card builds the every-25th-fight weapon synchronously,
            // so it reads the nine weapons' durability from here, not the AppState.
            arena::arena_fight_gift::install_durability(&repair_data);
            arena::ranking::spawn_h2h_reconcile_task(db_pool.clone());
            // Board 23: close the season at 00:00 UTC on the 1st and open the next
            // month's. `ARENA_SEASON_AUTO_ROLLOVER=0` turns it off.
            arena::season_rollover::spawn_season_rollover_task(db_pool.clone());
            // Finalise each Free for All and mint its held prizes (#731).
            arena::arena_event_prizes::spawn_tick_task(db_pool.clone());

            let arena_import_token = std::env::var("ARENA_IMPORT_TOKEN").ok();
            // DEBUG: dedicated token for the arena packet-injection routes;
            // falls back to ARENA_IMPORT_TOKEN in the handler when unset.
            let arena_debug_token = std::env::var("ARENA_DEBUG_TOKEN").ok();
            // Dev override: pin every anon login to one user (a Transfer'd character).
            let dev_login_user_id = std::env::var("ARENA_DEV_LOGIN_USER_ID")
                .ok()
                .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok());

            let server_global = Arc::new(ServerGlobal {
                db_pool,
                session_store: SessionStore::new(Duration::from_hours(24)),
                static_data_path: static_data.clone(),
                game_data,
                static_data: static_data_defs,
                repair_data,
                building_upgrades,
                style_prestige,
                skip_time_costs,
                job_pools,
                appearance_change_cost,
                shop_stock,
                sell_prices,
                level_up_data,
                event_quests: events_data,
                arena,
                arena_import_token,
                arena_debug_token,
                dev_login_user_id,
            });

            // `guilds.trophies` drives the guild leaderboard and every guild card.
            // Recompute it once at startup so a cold database is correct immediately
            // and so membership changes (which a per-match delta cannot see) cannot
            // let the column drift. A failure here must not stop the server booting —
            // a stale ladder is much better than no server.
            {
                let pool = server_global.db_pool.clone();
                actix_web::rt::spawn(async move {
                    crate::guild::recompute_guild_trophies_for_active_season(&pool).await;
                });
            }

            // Supporter agents: the slow-sell queue visits the merchants every
            // few minutes for characters whose game is closed.
            supporter_agents::spawn_queue_worker(server_global.clone());

            // Live arena ENet host (real-client path) — needs the shared Arc.
            let enet_globals = server_global.clone();
            actix_web::rt::spawn(async move {
                if let Err(e) = arena::enet_host::run_enet_host(enet_globals).await {
                    log::error!("arena-enet host exited: {e}");
                }
            });

            let static_data_clone = static_data.clone();

            HttpServer::new(move || {
                App::new()
                    // Per-request timing. There was NO request logging at all,
                    // which is why "the first shop took very long" could only be
                    // guessed at: nothing recorded how long anything took.
                    //
                    // `%D` is the handler's own time in milliseconds, so a slow
                    // response can be separated from a slow client or a slow
                    // link. Quiet by default — set `RUST_LOG=actix_web=info` to
                    // turn it on — because this logs one line per request and
                    // the game polls hard (one player's session was 624
                    // manifest fetches).
                    .wrap(actix_web::middleware::Logger::new(
                        "arena-http remote=%a status=%s duration_ms=%D request=\"%r\"",
                    ))
                    .app_data(Data::new(server_global.clone()))
                    .app_data(Data::new(arena::gear_calc::DevToken(
                        server_global.arena_import_token.clone(),
                    )))
                    // App-wide JSON limit: DEFAULT_JSON_LIMIT (2 MiB). The
                    // character transfer route alone takes 16 MiB, through
                    // admin::ImportJson — history below.
                    //
                    // A character transfer POSTs the whole CompleteCharacter, and
                    // actix's default JSON limit is 2 MiB — which is smaller than a
                    // real progressed character. A level-28 import was rejected with
                    // `JSON payload (3094666 bytes) is larger than allowed
                    // (limit: 2097152 bytes)`, leaving that player unable to be
                    // restored while 54 others succeeded.
                    //
                    // The stored document is only ~390 KiB at its largest across all
                    // 101 captured alts; the transfer payload inflates it roughly 8x
                    // by expanding inventory and quest state. 16 MiB is ~5x the
                    // largest payload actually observed, so it clears real characters
                    // with room to spare while still bounding an unbounded body.
                    .app_data(
                        JsonConfig::default()
                            .limit(DEFAULT_JSON_LIMIT)
                            .error_handler(log_rejected_json_body),
                    )
                    // The New Year backpack (2027-01-01 .. end of season 5):
                    // every game response shows inventoryLevel 12, the 500-slot
                    // row of the New Year pack. On the response bytes only, so
                    // it is never stored; outside the window a no-op.
                    .wrap_fn(|req, srv| {
                        let fut = srv.call(req);
                        async move {
                            let now = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0);
                            new_year_backpack::overlay(fut.await?, now).await
                        }
                    })
                    .wrap_fn(|mut req, srv| {
                        let start_timestamp = SystemTime::now();
                        let is_from_blades_api =
                            req.uri().path().starts_with("/blades.bgs.services/");
                        let session_fut = req.extract::<SessionLookedUpMaybe>();
                        // #506: who is at which IP, for resuming a match after the
                        // phone changes network (see `ReconnectPolicy`).
                        let client_ip = arena::matchmaker::trusted_client_ip(req.request());
                        let arena_registry = req
                            .app_data::<actix_web::web::Data<Arc<ServerGlobal>>>()
                            .map(|g| g.arena.registry.clone());
                        // Player-activity day record: classify the path now (no
                        // allocation), write after the session resolves. At most
                        // one spawned upsert per account per new area per day.
                        let activity = player_activity::area_of(req.path());
                        let activity_global = (activity != 0)
                            .then(|| {
                                req.app_data::<actix_web::web::Data<Arc<ServerGlobal>>>()
                                    .cloned()
                            })
                            .flatten();
                        // The new-app world (`realm`): the marker is read off the
                        // request here, the session's sticky mark below.
                        let new_app_on = realm::enabled();
                        let new_app_marked =
                            new_app_on && realm::request_marks_new_app(req.headers());
                        let realm_global = new_app_on
                            .then(|| {
                                req.app_data::<actix_web::web::Data<Arc<ServerGlobal>>>()
                                    .cloned()
                            })
                            .flatten();
                        let res_fut = srv.call(req);
                        async move {
                            let maybe_session = session_fut.await?;
                            let session_marked = match maybe_session.get_session_or_error() {
                                Ok(s) if new_app_on => {
                                    if new_app_marked && s.session.mark_new_app() {
                                        if let Some(g) = &realm_global {
                                            let pool = g.db_pool.clone();
                                            let sid = s.session_id;
                                            actix_web::rt::spawn(async move {
                                                session::persist_session_realm(&pool, sid).await
                                            });
                                        }
                                    }
                                    s.session.is_new_app()
                                }
                                _ => false,
                            };
                            let request_realm =
                                realm::realm_for(new_app_on, new_app_marked, session_marked);
                            if request_realm.is_new_app() {
                                // First new-app request of this account: copy its
                                // real characters into the new world, before the
                                // handler reads anything. Refused if the copy
                                // fails — a handler must never see a half world.
                                if let (Ok(s), Some(g)) =
                                    (maybe_session.get_session_or_error(), &realm_global)
                                {
                                    if let Err(e) =
                                        realm::ensure_world(&g.db_pool, s.session.user_id).await
                                    {
                                        log::error!(
                                            "new-app world: copy for account {} failed: {e}",
                                            s.session.user_id
                                        );
                                        return Err(actix_web::error::ErrorServiceUnavailable(
                                            "new-app world unavailable",
                                        ));
                                    }
                                }
                            }
                            if let (Ok(session), Some(global)) =
                                (maybe_session.get_session_or_error(), &activity_global)
                            {
                                // In the request's realm: a new-app session's
                                // activity is recorded in the new world.
                                realm::scope(request_realm, async {
                                    player_activity::note(
                                        &global.db_pool,
                                        session.session.user_id,
                                        activity,
                                    );
                                    // Today's December door is bound at the
                                    // account's first game request of the day,
                                    // not only at `/announcements` (tracker #499,
                                    // owner 2026-12-26).
                                    december::note_request(
                                        &global.db_pool,
                                        session.session.user_id,
                                        start_timestamp
                                            .duration_since(UNIX_EPOCH)
                                            .map(|d| d.as_secs() as i64)
                                            .unwrap_or(0),
                                    );
                                })
                                .await;
                            }
                            if let (Ok(session), Some(ip), Some(registry)) = (
                                maybe_session.get_session_or_error(),
                                client_ip,
                                arena_registry,
                            ) {
                                registry.note_account_ip(session.session.user_id, ip);
                            }
                            let request_index =
                                maybe_session.get_session_or_error().ok().map(|session| {
                                    session.session.note_request();
                                    session
                                        .session
                                        .request_count
                                        .fetch_add(1, Ordering::Relaxed)
                                });
                            let mut res = realm::scope(request_realm, res_fut).await?;
                            if is_from_blades_api {
                                res.headers_mut().insert(
                                    HeaderName::from_static("server-request-timestamp"),
                                    HeaderValue::from_str(&format!(
                                        "{}",
                                        start_timestamp
                                            .duration_since(UNIX_EPOCH)
                                            .map(|x| x.as_millis())
                                            .unwrap_or(0)
                                    ))
                                    .unwrap(),
                                );
                                res.headers_mut().insert(
                                    HeaderName::from_static("server-timestamp"),
                                    HeaderValue::from_str(&format!(
                                        "{}",
                                        SystemTime::now()
                                            .duration_since(UNIX_EPOCH)
                                            .map(|x| x.as_millis())
                                            .unwrap_or(0)
                                    ))
                                    .unwrap(),
                                );
                                res.headers_mut().insert(
                                    HeaderName::from_static("server-operation-id"),
                                    HeaderValue::from_str(&Uuid::new_v4().to_string()).unwrap(),
                                );
                                if let Some(request_index) = request_index {
                                    res.headers_mut().insert(
                                        HeaderName::from_static("request-index"),
                                        HeaderValue::from_str(&request_index.to_string()).unwrap(),
                                    );
                                }
                            }
                            Ok(res)
                        }
                    })
                    // `/nb/...` answers exactly as `/blades.bgs.services/...`
                    // (neutral_prefix.rs). Registered LAST so it is the
                    // outermost middleware and rewrites before routing and
                    // before the timing/session wrap above reads the path.
                    .wrap_fn(|mut req, srv| {
                        neutral_prefix::apply(&mut req);
                        srv.call(req)
                    })
                    .service(analytics::blades_bgs_event_analytics)
                    .service(analytics::blades_bgs_stat_analytics)
                    .service(analytics::swrve_batch_submit)
                    .service(analytics::swrve_submit_device_info)
                    .service(analytics::appcenter_log)
                    .service(analytics::swrve_identity_identify)
                    .service(status::healthz)
                    .service(status::arena_drain)
                    .service(status::arena_resume)
                    .service(status::check_status)
                    .service(session::sync)
                    .service(authentification::anon_log_in)
                    .service(authentification::gc_log_in)
                    .service(authentification::refresh_token)
                    .service(authentification::bnet_log_in)
                    .service(authentification::bnet_link)
                    .service(authentification::bnet_link_force)
                    .service(character::list_characters)
                    .service(character::create_characters)
                    .service(character::get_character)
                    .service(wallet::get_wallet)
                    .service(inventory::get_inventory)
                    .service(analytics_events::list_events)
                    .service(dungeon::get_dungeons)
                    .service(dungeon::enter_quest_dungeon)
                    .service(dungeon::exit_quest_dungeon)
                    .service(dungeon_update::dungeon_update)
                    // Abyss: specific sub-paths (start/update/end) BEFORE the bare /current.
                    .service(abyss::start_abyss)
                    .service(abyss::update_abyss)
                    .service(abyss::end_abyss)
                    .service(abyss::get_abyss)
                    .service(town::get_town)
                    .service(town::get_town_prices)
                    // Town building lifecycle. Register the deeper `/buildings/{id}/…`
                    // paths BEFORE the bare `/buildings` collection POST so the latter
                    // (place) doesn't shadow the per-building actions.
                    .service(town::upgrade_building)
                    .service(town::complete_building)
                    .service(town::destroy_building)
                    .service(town::set_building_style)
                    .service(town::place_building)
                    .service(town::remove_town_props)
                    .service(town::place_town_props)
                    .service(town::set_town_name)
                    // S7: report a player (guild chat).
                    .service(character_report::report_character)
                    // Crafting: finish (specific path) BEFORE create (bare /crafts).
                    .service(craft::finish_craft)
                    .service(craft::create_craft)
                    .service(craft::get_crafts)
                    .service(repair::repair_items)
                    .service(salvage::salvage_items)
                    // Vendor shops: specific verbs before the bare `/shops/{id}` open.
                    .service(shop::buy_from_shop)
                    .service(shop::sell_to_shop)
                    .service(shop::buy_back_from_shop)
                    .service(shop::refresh_loot)
                    .service(shop::open_shop)
                    // The same two verbs inside someone else's town. `/purchase`
                    // first, for the same reason the owned pair orders that way:
                    // the bare open would otherwise swallow it.
                    .service(shop::buy_from_social_shop)
                    .service(shop::open_social_shop)
                    .service(challenge::get_challenges)
                    .service(challenge::update_challenge)
                    .service(challenge::complete_challenge)
                    .service(challenge::abandon_challenge)
                    // `levelup` was the ONE attributed handler in the whole
                    // server that was never registered (tracker #108): the
                    // module's other six were, so spending a level into
                    // STAMINA or MAGICKA 404'd while every neighbouring
                    // operation worked. The dead-code warning for its unused
                    // `LevelupRequest` was the only visible symptom, sitting
                    // among warnings for genuinely-unimplemented features.
                    .service(character_ops::levelup)
                    .service(character_ops::learn_abilities)
                    .service(character_ops::respec)
                    .service(character_ops::upgrade_inventory)
                    .service(character_ops::destroy_items)
                    .service(character_ops::save_loadout_profile)
                    .service(character_ops::update_loadout)
                    .service(gameevent::get_game_events)
                    .service(quest::get_quests)
                    .service(quest::accept_quest)
                    // Quest completion and objective progress must come AFTER accept
                    // (longer path → won't shadow the bare /quests POST).
                    .service(quest::complete_quest)
                    .service(quest::update_quest_objectives)
                    .service(global_shop::get_override)
                    .service(global_shop::get_global_shop_for_character)
                    .service(global_shop::get_iap)
                    .service(global_shop::purchase_global_shop)
                    .service(global_shop::update_last_chance)
                    .service(global_gift::get_global_gifts)
                    .service(global_gift::get_global_gift)
                    .service(global_gift::claim_global_gift)
                    .service(character_data::update_data)
                    .service(daily_reward::get_daily_reward)
                    .service(daily_reward::collect_daily_reward)
                    .service(chests::collect_chest)
                    .service(chests::resolve_overflow_chest)
                    // Guild: literal paths (current/search/leaderboard/exchanges/…)
                    // MUST precede the generic `/guilds/{guild_id}` so they aren't
                    // captured by it. Exchange sub-paths (donate/redeem) must come
                    // before the bare `exchanges` POST.
                    .service(guild::get_current_guild)
                    .service(guild::update_guild_post)
                    .service(guild::update_guild_put)
                    .service(guild::search_guilds)
                    .service(guild::guild_leaderboard)
                    .service(guild::get_messages)
                    .service(guild::post_message)
                    .service(guild::list_applications)
                    .service(guild::approve_application)
                    .service(guild::deny_application)
                    .service(guild::leave_guild)
                    .service(guild::kick_member)
                    .service(guild::ban_member)
                    .service(guild::list_exchanges)
                    .service(guild::donate_exchange)
                    .service(guild::redeem_exchange)
                    .service(guild::create_exchange)
                    .service(social::get_social_characters)
                    .service(social::get_social_town)
                    .service(social::get_social_loadout)
                    .service(guild::create_guild)
                    // `{id}/join` and `{id}/apply` before the bare `{id}` GET.
                    .service(guild::join_guild)
                    .service(guild::apply_to_guild)
                    .service(guild::get_guild)
                    .service(announcements::get_announcements)
                    .service(authored_announcements::list_authored_announcements)
                    .service(authored_announcements::replace_authored_announcements)
                    .service(arena::leaderboards::get_leaderboard)
                    .service(arena::presence::arena_presence)
                    .service(arena::avatar::set_avatar)
                    .service(arena::matchmaking::matchmaking_ws)
                    .service(arena::ws_transport::arena_match_ws)
                    .service(arena::matchmaker::create_match)
                    .service(arena::matchmaker::cancel_match)
                    // DEBUG/experimental packet-injection harness (token-gated).
                    .service(arena::debug_inject::debug_peers)
                    .service(arena::debug_inject::debug_inject)
                    .service(admin::import_character)
                    .service(admin::list_character_versions)
                    .service(admin::restore_character_version)
                    .service(admin::list_alts)
                    .service(admin::switch_alt)
                    .service(dev_alt_lock::lock_alt)
                    .service(dev_alt_lock::unlock_alt)
                    .service(arena::fight_ai::get_fight_ai)
                    .service(arena::fight_ai::set_fight_ai_route)
                    .service(arena::hide_guffaw::get_hide_guffaw_route)
                    .service(arena::hide_guffaw::set_hide_guffaw_route)
                    .service(arena::fairplay_stats::get_fairplay_stats_route)
                    .service(arena::ping_fairplay::get_fairplay_route)
                    .service(arena::ping_fairplay::set_fairplay_route)
                    .service(arena::weapon_gift_classes::get_weapon_gift_classes_route)
                    .service(arena::weapon_gift_classes::set_weapon_gift_classes_route)
                    .service(arena::quick_ai::get_quick_ai_route)
                    .service(arena::quick_ai::set_quick_ai_route)
                    .service(chest_autosell::get_chest_autosell_route)
                    .service(chest_autosell::set_chest_autosell_route)
                    .service(arena::gear_calc::gear_calc_catalogue)
                    .service(arena::gear_calc::gear_calc_calculate)
                    .service(arena::gear_calc::gear_calc_loadouts)
                    .service(admin::new_alt)
                    .service(testchar::mark_test_character)
                    .service(testchar::set_test_character_level)
                    .service(testchar::list_test_characters)
                    .service(admin::set_ai_mimic)
                    .service(admin::list_ai_mimics)
                    .service(ai_mimic_alt::set_arena_alt_ai_mimic)
                    .service(admin::get_arena_ranking_config)
                    .service(community_hunt::get_community_hunt_progress)
                    .service(admin::put_arena_ranking_config)
                    .service(admin::get_arena_ranking_config_history)
                    .service(arena::cups_rule::post_cups_rule_recalculate)
                    .service(admin::get_arena_h2h_top)
                    .service(admin::list_arena_h2h_seasons)
                    .service(arena::top100_boards::get_arena_game_top)
                    .service(arena::top100_boards::get_arena_game_guilds)
                    .service(arena::top100_boards::get_arena_h2h_guilds)
                    .service(arena::top100_boards::get_arena_guild_members)
                    .service(arena::top100_boards::get_arena_h2h_matches)
                    .service(arena::top100_renames::get_arena_recent_renames)
                    .service(arena::player_analysis::get_player_analysis_accounts)
                    .service(arena::monthly_matches::get_arena_monthly_matches)
                    .service(arena::monthly_matches::get_arena_season_matches)
                    .service(arena::fair_play::get_fair_play_matches)
                    .service(admin::rebuild_arena_h2h_ratings)
                    .service(admin::get_current_character)
                    .service(hidden_items::get_hidden_items_state)
                    .service(hidden_items::post_hidden_items)
                    .service(supporter_agents::get_state)
                    .service(supporter_agents::post_quote)
                    .service(supporter_agents::post_sell)
                    .service(supporter_agents::post_salvage)
                    .service(supporter_agents::post_undo)
                    .service(supporter_agents::post_queue)
                    .service(supporter_agents::post_queue_cancel)
                    .service(supporter_agents::get_guild_stock)
                    .service(supporter_agents::post_guild_scout)
                    .service(supporter_agents::post_guild_buy)
                    .service(supporter_agents::store::get_store)
                    .service(supporter_agents::store::post_store_buy)
                    .service(supporter_agents::chests::get_chests)
                    .service(supporter_agents::chests::post_chest_settings)
                    .service(supporter_agents::chests::post_chests_open)
                    .service(supporter_agents::chests::post_chests_buy)
                    .service(admin::set_current_character_name)
                    .service(character_names::backfill_character_names)
                    .service(character_names::undo_character_name_backfill)
                    .service(character_names::fix_ai_names)
                    .service(character_name_lookup::lookup_character_names)
                    .service(character_name_lookup::all_character_names)
                    .service(admin::set_current_town_name)
                    .service(admin::recent_matches)
                    .service(admin::bind_device)
                    .service(admin::reassign_device)
                    .service(admin::recent_devices)
                    .service(admin::arena_season_rollover)
                    .service(admin::set_arena_credential)
                    .service(admin::get_arena_credential)
                    .service(admin::list_arena_seasons)
                    .service(admin::create_arena_season)
                    .service(admin::end_arena_season)
                    .service(admin::grant_arena_season_awards)
                    .service(admin::start_arena_season)
                    .service(free_for_all::free_for_all_state)
                    .service(free_for_all::publish_gifts)
                    .service(free_for_all::free_for_all_open)
                    .service(free_for_all::free_for_all_close)
                    .service(arena::arena_event_prizes::happy_hour_events)
                    .service(arena::arena_event_prizes::happy_hour_choices)
                    .service(arena::arena_event_prizes::happy_hour_choose)
                    .service(arena::arena_event_prizes::happy_hour_pending_results)
                    .service(arena::arena_event_prizes::happy_hour_results_posted)
                    .service(arena::arena_event_prizes::happy_hour_leaderboard)
                    // Guild support console (dev-token gated; the web /guilds
                    // page is its only intended caller).
                    .service(guild_admin::list_guilds)
                    .service(guild_admin::set_grandmaster)
                    .service(guild_admin::set_guild_name)
                    // Website guild management (roster, kick, join requests,
                    // co-guild masters).
                    .service(guild_manage::guild_seats)
                    .service(guild_manage::guild_roster)
                    .service(guild_manage::kick_guild_member)
                    .service(guild_manage::decide_guild_application)
                    .service(guild_manage::set_guild_co_master)
                    // Registered AFTER the /grandmaster route: `{guild_id}` is a
                    // greedy single segment, so the more specific path must be
                    // offered to the router first or a handover POST would be
                    // swallowed by the detail GET's scope.
                    .service(guild_admin::get_guild_detail)
                    .service(
                        Files::new(
                            "/bundles.blades.bgs.services/",
                            static_data_clone.join("bundles.blades.bgs.services"),
                        )
                        .show_files_listing(),
                    )
            })
            .bind((host.as_str(), *port))
            .context("binding server")?
            .run()
            .await
            .context("running the server")?;
        }
        Commands::BackfillArenaPromotionGems {
            connection_string,
            apply,
            live_grant_start_secs,
        } => {
            let db_pool: DbPool = Pool::builder()
                .max_size(2)
                .build(AsyncDieselConnectionManager::<AsyncPgConnection>::new(
                    connection_string,
                ))
                .await
                .context("building database pool")?
                .into();
            let options = arena::promotion_gem_backfill::BackfillOptions {
                apply: *apply,
                live_grant_start_secs: *live_grant_start_secs,
                bot_user_ids: arena::config::ArenaConfig::from_env()
                    .bot_user_ids
                    .into_iter()
                    .collect::<BTreeSet<_>>(),
            };
            let report = arena::promotion_gem_backfill::run(&db_pool, options)
                .await
                .context("running arena promotion Gem backfill")?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Commands::BankXpPast100 {
            connection_string,
            static_data,
        } => {
            let path = static_data.join("level_rewards.json");
            let json: serde_json::Value = serde_json::from_reader(
                File::open(&path).with_context(|| format!("opening {path:?}"))?,
            )
            .with_context(|| format!("parsing {path:?}"))?;
            let mut conn =
                <AsyncPgConnection as diesel_async::AsyncConnection>::establish(connection_string)
                    .await
                    .context("connecting to the database")?;
            let report = xp_bank::dry_run(&mut conn, &LevelUpData::from_json(&json)).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
    }

    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use clap::Parser;

    /// ONE lock for the whole module. Rust runs tests in parallel threads that
    /// share a single process environment, so a per-test lock would serialise
    /// nothing — which is exactly the bug the first version of these tests had.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The database password must reach the server through the ENVIRONMENT.
    ///
    /// Passing it as an argument puts it in `/proc/<pid>/cmdline`, which any
    /// unprivileged local account can read out of `ps aux` — and this box hosts
    /// more than this service, so it was a real exposure. This test fails if
    /// someone removes the `env` attribute and quietly sends us back to argv.
    ///
    /// Serialised and restored around the env mutation: Rust runs tests in
    /// parallel threads sharing one environment.
    #[test]
    fn the_connection_string_can_come_from_the_environment() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("ARENA_DATABASE_URL").ok();

        unsafe { std::env::set_var("ARENA_DATABASE_URL", "postgres://u:p@h:5432/db") };
        let parsed = Cli::try_parse_from([
            "server",
            "run",
            "--host",
            "0.0.0.0",
            "--port",
            "8080",
            "--static-data",
            "/data/static",
        ]);
        match prev {
            Some(v) => unsafe { std::env::set_var("ARENA_DATABASE_URL", v) },
            None => unsafe { std::env::remove_var("ARENA_DATABASE_URL") },
        }

        let cli = parsed.expect("the env var must satisfy --connection-string");
        match cli.command {
            Commands::Run {
                connection_string, ..
            } => {
                assert_eq!(connection_string, "postgres://u:p@h:5432/db");
            }
            Commands::BackfillArenaPromotionGems { .. } | Commands::BankXpPast100 { .. } => {
                panic!("expected the run subcommand");
            }
        }
    }

    /// The XP-bank dry run is reachable under the name the PR documents.
    #[test]
    fn the_xp_bank_dry_run_parses() {
        let cli = Cli::try_parse_from([
            "server",
            "bank-xp-past-100",
            "--connection-string",
            "postgres://u:p@h:5432/db",
            "--static-data",
            "/data/static",
        ])
        .expect("bank-xp-past-100 must parse");
        assert!(matches!(cli.command, Commands::BankXpPast100 { .. }));
    }

    /// With neither the flag nor the variable it must still refuse to start.
    /// A fallback that quietly defaulted to something would be worse than the
    /// exposure it replaced.
    #[test]
    fn it_still_refuses_to_start_with_no_connection_string_at_all() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("ARENA_DATABASE_URL").ok();
        unsafe { std::env::remove_var("ARENA_DATABASE_URL") };

        let parsed = Cli::try_parse_from([
            "server",
            "run",
            "--host",
            "0.0.0.0",
            "--port",
            "8080",
            "--static-data",
            "/data/static",
        ]);
        if let Some(v) = prev {
            unsafe { std::env::set_var("ARENA_DATABASE_URL", v) };
        }
        assert!(
            parsed.is_err(),
            "must not start without a connection string"
        );
    }
}

#[cfg(test)]
mod json_rejection_tests {
    use super::*;

    /// The logging hook must not change what the client is told: a body serde
    /// rejects is still a 400, with actix's own error.
    #[test]
    fn a_rejected_body_is_still_a_400() {
        let serde_err = serde_json::from_str::<u32>("-1").unwrap_err();
        let req = actix_web::test::TestRequest::post()
            .uri("/blades.bgs.services/api/game/v1/public/characters/x/quests/y/dungeons/current/update")
            .to_http_request();
        let err = log_rejected_json_body(
            actix_web::error::JsonPayloadError::Deserialize(serde_err),
            &req,
        );
        assert_eq!(
            err.as_response_error().status_code(),
            actix_web::http::StatusCode::BAD_REQUEST
        );
    }
}
