//! Arena subsystem configuration. Parsed from env vars (with sane defaults) so
//! it can be tuned on low-end hardware without touching the CLI. The
//! `max_*` caps are enforced once the UDP match layer lands (milestone c).

use std::env;

use uuid::Uuid;

#[derive(Clone, Debug)]
#[allow(dead_code)] // max_* fields are wired up by the UDP/match layer (milestone c)
pub struct ArenaConfig {
    /// Host advertised to the client in `MatchmakingSucceeded.address` — the
    /// arena UDP endpoint the client will dial.
    pub advertise_host: String,
    /// Host advertised to clients that did NOT arrive through the WireGuard
    /// tunnel — the VPN-free build, reaching us over the public internet.
    ///
    /// `None` means "there is no public path", and everyone is told the tunnel
    /// address exactly as before. That is the safe default: a deployment that
    /// forgets to set this keeps working for VPN players instead of quietly
    /// publishing an address it does not serve.
    ///
    /// Kept SEPARATE rather than replacing `advertise_host`, because pointing
    /// tunnel clients at a public address would route their arena traffic
    /// outside the tunnel — and that traffic is the capture.
    pub public_advertise_host: Option<String>,
    /// UDP port advertised to the client.
    pub udp_port: u16,
    /// Cap on simultaneous live matches (low-end hardware bound).
    pub max_concurrent_matches: usize,
    /// Cap on queued matchmaking tickets before `create` returns 503.
    pub max_queued_players: usize,
    /// How long a full arena (every `max_concurrent_matches` slot taken) may hold a
    /// waiting ticket before the player is told (env `ARENA_FULL_GRACE_SECS`, default
    /// 15 s). Short enough that nobody stares at "Searching" on a full arena; long
    /// enough that a slot freeing a moment later still resolves the ticket. See
    /// [`crate::arena::capacity`].
    pub full_grace_secs: u64,
    /// Seconds a lone matchmaking ticket waits for a human opponent before it falls
    /// back to a solo match against a bot. Tunable via ARENA_SOLO_FALLBACK_SECS:
    /// shorter = a solo tester gets a bot fight sooner; longer = a wider window for
    /// two near-simultaneous players to PAIR (coordinated taps pair instantly either
    /// way, since the 2nd ticket arrives while the 1st is waiting).
    ///
    /// This is deliberately SHORT (default 4s): the frame carrying the arena server
    /// address (`MatchmakingSucceeded`) is only sent once a ticket RESOLVES, so a lone
    /// player stares at "determining server" for exactly this long before the bot
    /// fallback fires. A real second human still pairs INSTANTLY within the window
    /// (the 2nd ticket arrives while the 1st waits), so keeping a brief window costs
    /// coordinated pairs nothing while un-sticking the common solo case fast.
    pub solo_fallback_secs: u64,
    /// **DEBUG (`ARENA_DEBUG_GHOST`).** When set to an arena `characters.user_id`
    /// UUID, the **solo-fallback** match (one lone human → vs bot) loads THAT
    /// character's real loadout into the 2nd fighter (slot 1) instead of the empty
    /// `starter()`. A real loadout has a non-empty `profile_character_json`, so the
    /// engine's round-start actor broadcaster emits the opponent's op54 PROFILE
    /// (GameMessageId 35) — the frame that flips the client's `ClientChecklist`
    /// `OpponentLoadoutReady` and crosses "Connecting…" → "Setting up…". Without it,
    /// the bot falls back to `starter()` (empty profile) and the profile is skipped
    /// → permanent "Connecting…" (capture-proven, docs/arena-ghost-gap-analysis.md).
    /// `None` when unset / unparseable → unchanged (today's empty-starter bot). Does
    /// NOT affect a real PvP pair (both players upload their own profiles).
    pub debug_ghost_user_id: Option<Uuid>,
    /// Roster of arena `characters.user_id` UUIDs to use as solo-match BOT opponents
    /// (env `ARENA_BOT_USER_IDS`, comma-separated). When set, a solo-fallback bot loads
    /// one of these (COMPLETE + distinct from the human, rotated by gsid). When EMPTY,
    /// the bot is instead any random COMPLETE character in the DB. Either way the bot
    /// gets a non-empty op54 PROFILE → the opponent is visible/bindable, killable, and
    /// the match-end card resolves (the 2026-07-03 invisible-bot / post-match-hang fix).
    /// Unlike `debug_ghost_user_id` this is the PRODUCTION bot path (not a debug crutch).
    pub bot_user_ids: Vec<Uuid>,
    /// How long a queued player waits for a HUMAN before falling back to a bot, when
    /// **somebody else is already in a live match** (env `ARENA_BUSY_FALLBACK_SECS`).
    ///
    /// `solo_fallback_secs` (4 s) is right when a player is genuinely alone, and wrong
    /// the moment two are around. Observed on prod 2026-08-03, two players for six
    /// minutes, never once matched with each other:
    ///
    /// ```text
    ///   20:38:31  A queues → 20:38:35 bot   (match ends 20:39:56)
    ///   20:39:25  B queues → 20:39:29 bot   (match ends 20:41:19)
    ///   20:41:03  A queues → 20:41:07 bot   (match ends 20:42:25)
    ///   20:41:49  B queues → 20:41:53 bot   (match ends 20:43:43)
    ///   20:42:43  A queues → 20:42:47 bot
    /// ```
    ///
    /// Their cycles are offset by ~50 s, and a 4 s fallback is far too short to bridge
    /// that: each is handed a bot before the other can possibly finish. Waiting longer
    /// than one human-vs-AI match guarantees the offset is absorbed — whoever queues
    /// second arrives while the first is still holding the queue open, and they pair.
    ///
    /// The default is **230 s ≈ 2.5×** the measured mean human-vs-AI match of 92.6 s
    /// (the five matches above: 81, 110, 78, 110, 84). That is "150 % longer", inside
    /// the 100–200 % the owner asked for.
    ///
    /// The cost is bounded and paid only when it can help: the delay applies solely
    /// while another human is in a live match, and collapses back to
    /// `solo_fallback_secs` the moment nobody is (see `matchmaker_loop`). A player who
    /// really is alone never waits longer than they do today.
    pub busy_fallback_secs: u64,
    /// How long a queued player waits for a HUMAN before falling back to a bot, when
    /// **more than one human has queued recently** but nobody is in a live match right
    /// now (env `ARENA_RECENT_FALLBACK_SECS`, default 30 s).
    ///
    /// The third tier, and it exists because the other two leave a hole.
    /// `busy_fallback_secs` only applies while somebody is *mid-match*; the moment they
    /// finish, `live_human_count()` drops to 0 and the deadline collapses back to
    /// `solo_fallback_secs` (4 s). But a player between fights — results card, menus,
    /// re-queuing — is not in a match and is exactly the partner you want to wait for.
    /// Two people coordinating on Discord kept landing in that hole.
    ///
    /// 30 s is chosen against `matchmaker::bracket_for`: the bracket goes unlimited at
    /// 30 s, so this is the first tier at which the whole schedule is reachable. Below
    /// it the later widening steps are dead code.
    pub recent_fallback_secs: u64,
    /// How far back to look for other humans when deciding whether
    /// `recent_fallback_secs` applies (env `ARENA_RECENT_WINDOW_SECS`, default 300 s).
    ///
    /// Five minutes spans a fight plus the results card plus a re-queue (measured
    /// human-vs-AI matches: 81, 110, 78, 110, 84 s), so two players trading fights stay
    /// "recent" to each other across the whole cycle.
    pub recent_window_secs: u64,
    /// Roster of arena `users.id` UUIDs that skip the human-pairing wait entirely and
    /// get a bot immediately (env `ARENA_IMMEDIATE_BOT_USERS`, comma-separated,
    /// default empty).
    ///
    /// For the scripted arena test harness: each run would otherwise pay up to
    /// `recent_fallback_secs` (30 s), and up to `busy_fallback_secs` (230 s) while a
    /// human is mid-match, waiting for a human opponent that never shows up. Bumping
    /// those numbers down would shrink the pairing window for REAL players just to
    /// make a bot script faster — the wrong trade. This is a per-user exemption
    /// instead: only a UUID on this list is affected, so `solo_fallback_secs`,
    /// `busy_fallback_secs` and `recent_fallback_secs` are unchanged for everyone
    /// else. Empty (the default) ⇒ no behaviour change at all.
    pub immediate_bot_users: Vec<Uuid>,
    /// Arena `users.id` UUIDs that only ever fight the AI (env `ARENA_AI_ONLY_USERS`,
    /// comma-separated, default empty): test accounts such as the client6 gate.
    ///
    /// Such a ticket is resolved against a bot the moment it is enqueued. It never
    /// enters the human queue, so no real player can be paired with it and it can be
    /// paired with no real player. It is also not an "arrival" for the humans-first
    /// gate or the recent tier, so a test run cannot hold a real player's AI back.
    /// On 2026-11-24 two client6 gate tickets on prod were paired with real players
    /// (one a level-86 Fight-AI-off player who had queued silently 11 minutes before).
    /// Unlike `immediate_bot_users` (zero wait, but still pairable), this is a wall.
    pub ai_only_users: Vec<Uuid>,
    /// Earliest a bot may be handed out, in seconds after queueing (env
    /// `ARENA_BOT_DELAY_MIN_SECS`, default 4). See `bot_delay_max_secs`.
    pub bot_delay_min_secs: u64,
    /// Latest moment a lone player's bot is held back to, in seconds after queueing
    /// (env `ARENA_BOT_DELAY_MAX_SECS`, default 35; `0` = off, today's behaviour).
    ///
    /// Tracker #496, decision d40. Bots used to arrive 4–8 s after queueing and a
    /// human only near the ~30 s last call, so the wait itself said which one was
    /// coming — and the 5 pre-fight cancels in 94 human pairings (7 days to
    /// 2026-11-11) all fell 2–33 s after pairing. Each ticket now draws its bot time
    /// uniformly from `[min, max]`, so the wait no longer tells a bot from a human.
    /// It is a FLOOR on the bot path only: a human found while it runs still wins.
    pub bot_delay_max_secs: u64,
    /// How long a player who cancels AFTER being paired with a human (before the
    /// fight starts) is held in the queue on their next search (env
    /// `ARENA_PREFIGHT_CANCEL_COOLDOWN_SECS`, default 120; `0` = off).
    ///
    /// Tracker #496, decision d40. The search is accepted as usual (200 `QUEUED`,
    /// `MatchmakingSearching`, `PotentialMatchCreated` — what retail sent for any
    /// queued ticket) and simply does not resolve until the cooldown ends. Cancels
    /// before pairing, and cancels of bot matches, are free. No trophy penalty.
    pub prefight_cancel_cooldown_secs: u64,
    /// **Humans first** (owner, 2026-11-15; env `ARENA_HUMANS_FIRST_COOLDOWN_SECS`,
    /// default 60; `0` = off, the tiered fallback alone decides).
    ///
    /// While humans are matching — a human-vs-human match is in progress, or one
    /// ended less than this many seconds ago — a waiting player is never handed an
    /// AI; they wait for a human. (A second human standing in the queue needs no gate:
    /// last call pairs them.) Once nobody has fought anybody for this long, the
    /// ordinary tiers below apply unchanged. 60 s is the owner's number: long enough
    /// for both fighters to clear the results card and press Fight again.
    pub humans_first_cooldown_secs: u64,
    /// Safety valve on the humans-first gate (env `ARENA_HUMANS_FIRST_MAX_WAIT_SECS`,
    /// default 300; `0` = no valve). A player who has waited this long gets the
    /// ordinary fallback even while others are fighting. With FIFO pairing a waiter
    /// is the next partner of whoever frees up first, so this only fires when a
    /// human match runs unusually long or its players walk away mid-cycle; 300 s
    /// covers one full match plus the results card.
    pub humans_first_max_wait_secs: u64,
    /// Humans-first cooldown for an ACTIVE player (env
    /// `ARENA_HUMANS_FIRST_ACTIVE_COOLDOWN_SECS`, default 180). Owner, 2026-11-15:
    /// "we want to optimise for human vs human fights; active players will want a bit
    /// longer wait instead of getting AI". 180 s covers a results card, menus and a
    /// re-queue: on 2026-11-15 RonnieRaider and LagorPing queued 79-96 s after each
    /// other's matches ended and were each handed an AI.
    pub humans_first_active_cooldown_secs: u64,
    /// Safety valve for an ACTIVE player (env `ARENA_HUMANS_FIRST_ACTIVE_MAX_WAIT_SECS`,
    /// default 600; `0` = none) — two full matches plus results.
    pub humans_first_active_max_wait_secs: u64,
    /// A player is ACTIVE with at least this many human-vs-human tickets inside
    /// `active_window_days` (env `ARENA_ACTIVE_MIN_H2H`, default 10; `0` = nobody is
    /// active). On prod (2026-11-15, last 28 days) 24 players had any h2h; 16 had >= 10.
    pub active_min_h2h: u64,
    /// Rolling window for `active_min_h2h` (env `ARENA_ACTIVE_WINDOW_DAYS`, default 28).
    /// Rolling rather than "this season" so a season rollover does not turn every
    /// regular casual for its first days.
    pub active_window_days: u64,
    /// Tracker #506 (decision d45): keep a dropped human's match slot for a grace
    /// period and resume a reconnect from a NEW IP when it carries the slot's ENet
    /// CONNECT data and the slot's account has been seen at that IP. Env
    /// `ARENA_RECONNECT_NEW_IP` (default on; `0` = pre-#506 behaviour) and
    /// `ARENA_RECONNECT_GRACE_SECS` (default 20). See
    /// [`ReconnectPolicy`](crate::arena::match_registry::ReconnectPolicy).
    pub reconnect: crate::arena::match_registry::ReconnectPolicy,
}

impl ArenaConfig {
    pub fn from_env() -> Self {
        fn parse<T: std::str::FromStr>(key: &str, default: T) -> T {
            env::var(key)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        }
        ArenaConfig {
            advertise_host: env::var("ARENA_ADVERTISE_HOST")
                .unwrap_or_else(|_| "127.0.0.1".to_string()),
            public_advertise_host: env::var("ARENA_ADVERTISE_HOST_PUBLIC")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            udp_port: parse("ARENA_UDP_PORT", 7777),
            max_concurrent_matches: parse("ARENA_MAX_MATCHES", 16),
            max_queued_players: parse("ARENA_MAX_QUEUED", 64),
            full_grace_secs: parse("ARENA_FULL_GRACE_SECS", 15),
            // SHORT by default (4s): the arena address only ships on resolve, so this
            // is the felt "determining server" wait for a solo player. A genuine 2nd
            // human still pairs instantly within the window (its ticket arrives while
            // the 1st waits). Bump ARENA_SOLO_FALLBACK_SECS to widen the pairing window.
            solo_fallback_secs: parse("ARENA_SOLO_FALLBACK_SECS", 4),
            busy_fallback_secs: parse("ARENA_BUSY_FALLBACK_SECS", 230),
            recent_fallback_secs: parse("ARENA_RECENT_FALLBACK_SECS", 30),
            recent_window_secs: parse("ARENA_RECENT_WINDOW_SECS", 300),
            // DEBUG ghost opponent (off when unset / unparseable → normal bot).
            debug_ghost_user_id: env::var("ARENA_DEBUG_GHOST")
                .ok()
                .and_then(|s| Uuid::parse_str(s.trim()).ok()),
            // Production solo-bot roster (comma-separated user_id UUIDs). Empty → any
            // random COMPLETE character in the DB is used as the bot.
            bot_user_ids: env::var("ARENA_BOT_USER_IDS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .filter_map(|p| Uuid::parse_str(p.trim()).ok())
                        .collect()
                })
                .unwrap_or_default(),
            // Harness exemption roster (comma-separated user_id UUIDs). Empty by
            // default → no change to matchmaking timing for anyone.
            immediate_bot_users: env::var("ARENA_IMMEDIATE_BOT_USERS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .filter_map(|p| Uuid::parse_str(p.trim()).ok())
                        .collect()
                })
                .unwrap_or_default(),
            // Test accounts that only ever meet the AI. Empty by default.
            ai_only_users: env::var("ARENA_AI_ONLY_USERS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .filter_map(|p| Uuid::parse_str(p.trim()).ok())
                        .collect()
                })
                .unwrap_or_default(),
            bot_delay_min_secs: parse("ARENA_BOT_DELAY_MIN_SECS", 4),
            bot_delay_max_secs: parse("ARENA_BOT_DELAY_MAX_SECS", 35),
            prefight_cancel_cooldown_secs: parse("ARENA_PREFIGHT_CANCEL_COOLDOWN_SECS", 120),
            humans_first_cooldown_secs: parse("ARENA_HUMANS_FIRST_COOLDOWN_SECS", 60),
            humans_first_max_wait_secs: parse("ARENA_HUMANS_FIRST_MAX_WAIT_SECS", 300),
            humans_first_active_cooldown_secs: parse(
                "ARENA_HUMANS_FIRST_ACTIVE_COOLDOWN_SECS",
                180,
            ),
            humans_first_active_max_wait_secs: parse(
                "ARENA_HUMANS_FIRST_ACTIVE_MAX_WAIT_SECS",
                600,
            ),
            active_min_h2h: parse("ARENA_ACTIVE_MIN_H2H", 10),
            active_window_days: parse("ARENA_ACTIVE_WINDOW_DAYS", 28),
            reconnect: crate::arena::match_registry::ReconnectPolicy::from_env_values(
                env::var("ARENA_RECONNECT_NEW_IP").ok().as_deref(),
                env::var("ARENA_RECONNECT_GRACE_SECS").ok().as_deref(),
            ),
        }
    }
}
