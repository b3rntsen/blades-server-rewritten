//! s2c message builders — produce the exact `user_data` bytes the retail client
//! expects, using `arena_proto::netdata`.
//!
//! A built message is the decrypted SEND payload: `marker(0xBE) ‖ MessageType ‖
//! body`. The match layer encrypts it under the target peer's key and hands it to
//! ENet (`match_registry::handle_live_user_data` / the tick path).
//!
//! **MessageType (`user_data[1]`) is a carrier, not the GameMessageId** (see the
//! module docs): the flow-control stateName messages and the swipe/ability/damage
//! family all ride MessageType `0x36` (the "UserMessage" carrier); the real
//! GameMessage is disambiguated structurally by the body. `CombatScreenInfo` uses
//! its own carrier `0x37`.
//!
//! Every builder here has a byte-for-byte test against a real session-293 frame.

use arena_proto::{GameMessageId, NetDataWriter};

use super::state::{
    ActiveSide, ActorAnimation, ActorStateType, DamageSource, DamageType, FlowState, MatchState,
    NetObjectType, NetRole, StatusEffectType,
};

/// `NetTransportMessage.MAGIC_HEADER` — present on every message, both directions.
pub const MARKER_S2C: u8 = 0xBE;

/// Carrier MessageType for the "UserMessage" family (flow stateName, swipe,
/// ability, damage — disambiguated by body structure).
pub const MSGTYPE_USERMESSAGE: u8 = 0x36; // 54
/// Carrier MessageType for `CombatScreenInfo`.
pub const MSGTYPE_COMBAT_SCREEN: u8 = 0x37; // 55
/// Carrier MessageType for the match CLOCK (op58) — the FIRST s2c frame of the
/// round-start. Without it the client never starts its match timeline and sits at
/// "Connecting…". [RE'd byte-for-byte from s486.]
pub const MSGTYPE_CLOCK: u8 = 0x3a; // 58

/// The GameMessageId (NetData propId 3) carried by a flow-control stateName frame:
/// `MatchStateChangeRequest` = 79 (`0x4F`) server→client, `MatchStateChangeAck` =
/// 80 (`0x50`) client→server (the echo). This is NOT a "selector" — it is the real
/// GameMessageId (`dump.cs:588371-2`, `MatchStateChangeRequestMessage`/`AckMessage`
/// each carry one `string _stateTrigger`). The server drives the replicated
/// `Match.MatchState` purely by sending op79 with the trigger string; the client
/// Ack's with op80. Capture-proven byte-for-byte vs s506 #3522385/#3522389: an op79
/// "BackendMatchCreated" then a c2s op80 "BackendMatchCreated". [docs §7]
const GMID_MATCH_STATE_CHANGE_REQUEST: u8 = 79; // 0x4F, s2c
const GMID_MATCH_STATE_CHANGE_ACK: u8 = 80; // 0x50, c2s echo

/// Wrap a NetData `body` as a complete s2c `user_data`: `0xBE ‖ msg_type ‖ body`.
/// `pub(super)` so the `PlayerStateChange`-family builders in
/// [`super::messages_state`] frame their messages identically to these.
pub(super) fn frame(msg_type: u8, body: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + body.len());
    out.push(MARKER_S2C);
    out.push(msg_type);
    out.extend_from_slice(&body);
    out
}

/// Test helper: wrap a raw NetData `body` as a UserMessage (carrier `0x36`) frame —
/// for synthesizing inbound c2s handshake frames in engine tests.
#[cfg(test)]
pub(crate) fn frame_for_test(body: Vec<u8>) -> Vec<u8> {
    frame(MSGTYPE_USERMESSAGE, body)
}

/// A flow-control stateName message on the match flow-controller net object —
/// e.g. `BackendMatchCreated`, `StateTimeout`, `NextState`, `RoundEnd`. This is
/// how the server drives the match/round state machine **and the replicated
/// `Match.MatchState`**: it's a `MatchStateChangeRequest` (GameMessageId 79) on
/// the Control net object (`NetRole::None`), carrying the state trigger string the
/// client maps onto its `MatchState`/`PvpState` machine (e.g. the
/// `AwaitingClientBackendSynchronization`→`SynchronizingLoadout` advance). The
/// client echoes a `MatchStateChangeAck` (80). Server-authoritative.
///
/// `flow_controller_id` is the Control net object the server assigns for the
/// match (s293 used 436, s506 used 119). Returns `None` for the synthetic
/// [`FlowState`]s that have no wire string (`Connecting`/`Spawning`/`Finished`).
pub fn flow_state(flow_controller_id: i32, state: FlowState) -> Option<Vec<u8>> {
    Some(match_state_change_request(
        flow_controller_id,
        state.wire_name()?,
    ))
}

/// op79 `MatchStateChangeRequest` (carrier `0x36`) on the Control net object: the
/// server's authoritative request to advance the replicated `Match.MatchState` /
/// the client's `PvpState` machine, identified by a `_stateTrigger` STRING (NOT a
/// numeric enum on the wire). `dump.cs:590426` (`MatchStateChangeRequestMessage`,
/// `string _stateTrigger`). NetData `{0:Int controller · 1:Byte 57 Control · 2:Byte
/// 0 None · 3:Byte 79 · 4:String trigger}`. Byte-for-byte vs s506 #3522385
/// (trigger "BackendMatchCreated"). The MatchState `AwaitingClientBackendSynchronization`(9)
/// → `SynchronizingLoadout`(10) promotion the client mirrors is driven by this
/// message's trigger string (the numeric 9/10 are client-internal `MatchState.State`
/// values, never serialized — see docs/arena-journey-log.md §7).
pub fn match_state_change_request(controller_id: i32, trigger: &str) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, controller_id)
        .byte(1, NetObjectType::Control as u8)
        .byte(2, NetRole::None as u8)
        .byte(3, GMID_MATCH_STATE_CHANGE_REQUEST)
        .string(4, trigger);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// op80 `MatchStateChangeAck` (carrier `0x36`) — the CLIENT's echo of an op79 on
/// the Control object (`NetRole::Autonomous`, GameMessageId 80, same trigger
/// string). `dump.cs:590456`. The server does not normally SEND this (it's the
/// client→server ack); provided for completeness + the round-start differential.
/// Byte-for-byte vs s506 #3522389 (c2s ack of "BackendMatchCreated").
pub fn match_state_change_ack(controller_id: i32, trigger: &str) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, controller_id)
        .byte(1, NetObjectType::Control as u8)
        .byte(2, NetRole::Autonomous as u8)
        .byte(3, GMID_MATCH_STATE_CHANGE_ACK)
        .string(4, trigger);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// op61 `LoadoutClientBackendSynchronized` (carrier `0x36`) — `dump.cs:590190`
/// (`LoadoutClientBackendSynchronizedMessage : GameMessage`, single field
/// `bool HideHelmet`). NetData `{0:Int playerObj · 1:Byte 55 Player · 2:Byte role ·
/// 3:Byte 61 · 4:Bool HideHelmet}`, on the **Player** net object.
///
/// **Direction note (capture-proven):** in EVERY captured retail match (s127, 167,
/// 293, 385, 486, 503, 504, 506) this message is **client→server only** — the
/// client reports its own loadout-backend sync (with the helmet-cosmetic flag) at a
/// round transition; the server NEVER sends it. So this builder exists to (a) decode
/// the inbound c2s frame (see [`is_loadout_backend_synchronized`]/the engine's
/// non-combat gate) and (b) round-trip-prove the layout — it is NOT broadcast s2c at
/// round-start. Byte-for-byte vs s506 #3523229 (c2s, role 3, HideHelmet=true).
/// [docs/arena-journey-log.md §7]
pub fn loadout_client_backend_synchronized(
    player_net_object_id: i32,
    role: NetRole,
    hide_helmet: bool,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, player_net_object_id)
        .byte(1, NetObjectType::Player as u8)
        .byte(2, role as u8)
        .byte(3, GameMessageId::LoadoutClientBackendSynchronized as u8)
        .bool(4, hide_helmet);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// The GameMessageId carried at NetData propId 3 of a carrier-`0x36` user-message
/// (the real discriminator — carrier `0x36` is shared across the whole UserMessage
/// family). `None` if the frame isn't carrier `0x36` or has no integral propId 3.
/// Used by the engine to tell a round-start HANDSHAKE/state frame (op20/22/36/56/61/
/// 79/80 …) apart from an actual combat swing/ability before resolving damage.
/// `GameMessageId.PlayerInputCancelCharge` (dump.cs:588327): c2s, the client
/// aborting its own attack wind-up. Carries no fields beyond the shared prefix.
pub const GMID_PLAYER_INPUT_CANCEL_CHARGE: u8 = 31;

pub fn user_message_gmid(user_data: &[u8]) -> Option<u8> {
    if user_data.get(1) != Some(&MSGTYPE_USERMESSAGE) {
        return None;
    }
    arena_proto::parse_netdata(user_data.get(2..)?)
        .int(3)
        .and_then(|v| u8::try_from(v).ok())
}

/// True iff a c2s frame is the player's `ConcedeMatch` (the in-match exit button).
///
/// **Both wire forms, because the client uses the second one.** The engine used to
/// test `user_data[1] == 28` only — a bare carrier byte. No captured frame has that
/// shape: every one of the 34 `ConcedeMatch` frames in the corpus rides carrier
/// `0x36` with the id at NetData propId 3, exactly like op36/op61. A carrier-byte
/// histogram over the c2s traffic of the four sessions that contain a concede shows
/// `BE36` 5003 times and `BE1C` not once, while `BE41`, `BE69` and `BE37` all appear
/// — so a bare carrier was detectable and is simply not what arrives.
///
/// That is report #153: concede between rounds did nothing, because the branch that
/// ends the match could never match a real client frame. The regression that
/// "proved" concede worked fed the engine `[0xBE, 28]`, a frame the client never
/// sends — it tested the implementation's own assumption rather than the wire.
///
/// The bare form is still accepted: it costs one comparison, the debug injector
/// emits it, and removing it would break those paths for no gain.
pub fn is_concede_match(user_data: &[u8]) -> bool {
    user_data.get(1) == Some(&(GameMessageId::ConcedeMatch as u8))
        || user_message_gmid(user_data) == Some(GameMessageId::ConcedeMatch as u8)
}

/// True iff a carrier-`0x36` c2s frame is the client's `LoadoutClientBackendSynchronized`
/// (op61) — a round-transition handshake signal, NOT a combat input.
pub fn is_loadout_backend_synchronized(user_data: &[u8]) -> bool {
    user_message_gmid(user_data) == Some(GameMessageId::LoadoutClientBackendSynchronized as u8)
}

/// The `HideHelmet` cosmetic flag carried at propId 4 of a c2s op61
/// `LoadoutClientBackendSynchronized`. `None` if the frame isn't an op61 or has no
/// propId 4.
///
/// This is the ONLY place the flag reaches the server: it is a client-side avatar
/// toggle (`CharacterSetting.HideHelmet`, PlayerPref `"HideHelment"`) that the
/// client reports for itself, and retail relays to the opponent so both players see
/// the same avatar. Capture-confirmed non-constant: c2s `HideHelmet=true` appears in
/// retail s506 (x10), s615 (x22) and s616 (x5), and `false` in s293 (x5).
pub fn loadout_backend_hide_helmet(user_data: &[u8]) -> Option<bool> {
    if !is_loadout_backend_synchronized(user_data) {
        return None;
    }
    arena_proto::parse_netdata(user_data.get(2..)?)
        .int(4)
        .map(|v| v != 0)
}

/// The `HideHelmet` flag carried at propId 20 (Bool) of the client's c2s op20
/// `PlayerInfo` — the identity frame every client sends on connect, BEFORE the
/// round-start profile goes out. `None` if the frame isn't an op20 or lacks propId 20.
///
/// This is the round-1 source of the flag. op61 (see
/// [`loadout_backend_hide_helmet`]) only arrives at the between-rounds
/// `AwaitingClientBackendSynchronization` state, so relying on it alone left every
/// helmet-hider wearing a helmet in round 1 and not in round 2 (report #508).
/// Layout measured on retail captures (s506/s615/s616, 39 op20 frames, NetData
/// maxPropId 21): p4 player name, p6 playerSessionId, p7 auth token, p10/p11
/// client/gld version, p18/p19 telemetry ids, **p20 = the ONLY Bool = HideHelmet**.
/// Taheen's s616 PlayerInfos carry both `false` and `true`, so it is a live value.
pub fn player_info_hide_helmet(user_data: &[u8]) -> Option<bool> {
    if !is_player_info(user_data) {
        return None;
    }
    // Only a genuine Bool at propId 20 counts: a different layout must read as
    // "unknown" (None), never as a guessed `true`/`false`.
    match arena_proto::parse_netdata(user_data.get(2..)?)
        .props
        .get(&20)
    {
        Some(arena_proto::NetDataValue::Bool(b)) => Some(*b),
        _ => None,
    }
}

/// True iff a c2s frame is the client's op20 `PlayerInfo`, in either shape:
/// the retail carrier-`0x36` user message with GameMessageId 20 at propId 3, or the
/// FLAT shape the live client actually sends (byte 1 = 20, the GMID as the carrier
/// byte) — the one `match_registry::carries_player_session_id` already binds
/// fighter slots from. Tracker #568: we only accepted the carrier-`0x36` shape, so
/// the round-1 HideHelmet never arrived (0 op20 reports in prod since 2026-11-20,
/// 619 op61) and every helmet-hider wore a helmet in round 1 only.
pub fn is_player_info(user_data: &[u8]) -> bool {
    user_data.get(1) == Some(&(GameMessageId::PlayerInfo as u8))
        || user_message_gmid(user_data) == Some(GameMessageId::PlayerInfo as u8)
}

/// Which round-start frames the #568 timing log tracks: the opponent's op54 PROFILE
/// (GMID 35, channel 4, fragmented) and the Avatar op50 SPAWN (carrier `0x32`,
/// type 56, channel 0). Diagnostic only — tracker #568 (opponent wears the helmet in
/// round 1 only): we want to see whether the avatar spawn reaches the client before
/// the much larger profile that carries `HideHelmet` (p6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimingFrame {
    /// op54 PROFILE: player net object id (p0) and its HideHelmet flag (p6).
    Profile {
        player_obj: i32,
        hide_helmet: Option<bool>,
    },
    /// op50 Avatar SPAWN: avatar net object id (p0) and role byte (p2).
    AvatarSpawn { avatar_obj: i32, role: u8 },
}

/// Classify an s2c plaintext frame for the #568 timing log. `None` for every
/// other frame. Never panics on short/garbage input.
pub fn timing_frame(user_data: &[u8]) -> Option<TimingFrame> {
    match user_data.get(1).copied()? {
        MSGTYPE_USERMESSAGE => {
            if user_message_gmid(user_data) != Some(35) {
                return None;
            }
            let nd = arena_proto::parse_netdata(user_data.get(2..)?);
            Some(TimingFrame::Profile {
                player_obj: nd.int(0).unwrap_or(-1) as i32,
                hide_helmet: nd.int(6).map(|v| v != 0),
            })
        }
        MSGTYPE_SPAWN => {
            let nd = arena_proto::parse_netdata(user_data.get(2..)?);
            if nd.int(1) != Some(NetObjectType::Avatar as u8 as i64) {
                return None;
            }
            Some(TimingFrame::AvatarSpawn {
                avatar_obj: nd.int(0).unwrap_or(-1) as i32,
                role: nd.int(2).unwrap_or(-1) as u8,
            })
        }
        _ => None,
    }
}

/// True iff a carrier-`0x36` c2s frame is `SkipCurrentState` (op57) — the client's
/// **"Ready"** press on a state it is done with (the loadout screen, the opponent
/// showcase). `dump.cs` `SkipCurrentStateMessage`; capture-proven c2s-only (it is in
/// the handshake set at [`is_noncombat_user_message`], and prod session 835 carries
/// one at 17:19:32 during a between-rounds `ChooseLoadout`).
///
/// The engine's answer is to emit the pending MatchState immediately instead of
/// waiting out its `hold_before` — see `MatchInstance::on_c2s_resolved`. Until
/// 2026-08-17 nothing read this GameMessageId at all.
pub fn is_skip_current_state(user_data: &[u8]) -> bool {
    user_message_gmid(user_data) == Some(GameMessageId::SkipCurrentState as u8)
}

/// True iff a carrier-`0x36` c2s frame is `PlayerLoadoutReady` (op36) — the client
/// reporting that its loadout selection is committed. Sent during round-start setup
/// AND after a between-rounds loadout change on the `ChooseLoadout` screen; the
/// between-rounds one is what makes the server re-broadcast the op54 PROFILE.
pub fn is_player_loadout_ready(user_data: &[u8]) -> bool {
    user_message_gmid(user_data) == Some(GameMessageId::PlayerLoadoutReady as u8)
}

/// The retail **ENet channel** a given decrypted `user_data` (`marker ‖ MessageType
/// ‖ body`) must be sent on, matching session 506 byte-for-byte. Blades' client
/// binds different NetTransport message classes to different ENet channels; if the
/// server sends a message on the wrong channel the client's per-channel receive
/// path never dispatches it (`NetObjectModule.OnUserMessage` doesn't fire) and it
/// hangs at "Connecting…".
///
/// Channel map (extracted from s506 round-start, both directions — ENet command
/// header byte +1 = channelID; client CONNECT negotiates `channelCount=7`, so
/// ch0–6 are all valid):
///   - **ch4** — the big `OpponentLoadout` profile (carrier 0x36, GMID 35,
///     ~20–30 KB, fragmented) and `MatchEndMatchMsg` (GMID 49). [s506 #3521912-ish
///     ch4 GMID 35 ×2, GMID 49 ×1]
///   - **ch1** — the per-player stat words: `PlayerStatsUpdate` (GMID 65) and
///     `PlayerDestroyedStatUpdate` (GMID 75). [s506 ch1 GMID 65 ×8, GMID 75 ×67]
///   - **ch6** — combat input (`PlayerCombatInputActivate`/`Position`, GMID 46/47);
///     c2s in retail, mapped for symmetry though the server doesn't emit them.
///   - **ch0** — EVERYTHING else: spawns (0x32), op55 (0x35/0x37), op58 clock
///     (0x3a), 0x33/0x39, and carrier-0x36 for all other GMIDs (PlayerWelcome 21,
///     SpawnAvatar 22, PlayerLoadoutReady 36, state changes 39/79/80, ReceiveDamage
///     50, …). [s506 ch0, the overwhelming majority both directions]
///
/// This replaces the old "route by ciphertext length (>1000 ⇒ ch4 else ch0)"
/// heuristic in `enet_host.rs`, which never used ch1 — so `PlayerStatsUpdate`
/// (small, <1000 B) wrongly went on ch0.
pub fn retail_channel(user_data: &[u8]) -> u8 {
    // Carrier-0x36 family: discriminate by the GameMessageId at propId 3.
    if user_data.get(1) == Some(&MSGTYPE_USERMESSAGE) {
        match user_message_gmid(user_data) {
            Some(35) | Some(49) => return 4, // OpponentLoadout profile / MatchEnd
            Some(65) | Some(75) => return 1, // PlayerStatsUpdate / PlayerDestroyedStatUpdate
            Some(46) | Some(47) => return 6, // combat input (c2s; symmetry only)
            _ => return 0,
        }
    }
    // All other carriers (spawns 0x32, op55 0x35/0x37, clock 0x3a, 0x33/0x39, …)
    // ride channel 0 in retail.
    0
}

/// Carrier-`0x36` GameMessageIds that are **round-start / round-transition handshake
/// or flow-control signals, NOT combat inputs** — the server must NOT resolve them
/// as a weapon swing or it injects phantom damage during setup / between rounds.
///
/// Capture-proven from s506's c2s carrier-`0x36` traffic (a live PvP match): the real
/// combat inputs are `RequestExecuteAbility`(37), `PlayerCombatInputActivate`(46) and
/// `PlayerCombatInputPosition`(47); everything else on this carrier is handshake —
/// `PlayerInfo`(20), `PlayerSpawnAvatar`(22), `PlayerLoadoutReady`(36),
/// `EquipAbilitiesAndConsumables`(56), `SkipCurrentState`(57),
/// `LoadoutClientBackendSynchronized`(61), `MatchStateChangeRequest`(79),
/// `MatchStateChangeAck`(80), emotes (72/73). [docs/arena-journey-log.md §7]
pub fn is_noncombat_user_message(user_data: &[u8]) -> bool {
    matches!(
        user_message_gmid(user_data),
        Some(
            // Shield / block raise (41) must never reach resolve_swing — belt-and-
            // suspenders alongside the dedicated `is_player_blocking_state_change`
            // early-return in `resolve::on_c2s_input`. If the GMID decode mismatches
            // on a live device, this fallback prevents the block frame from being
            // treated as a weapon swing and dealing damage. [spec bug 3]
            20 | 22 | 36 | 41 | 56 | 57 | 61 | 72 | 73 | 76 | 79 | 80
        )
    )
}

/// op58 (carrier `0x3a`) — the match CLOCK: two `Long` (.NET `DateTime.Ticks`,
/// 100 ns since year 1) at propIds 0/1. The retail server sends this **first** at
/// round-start; the client needs it to start the match timeline — without it the
/// client sits at "Connecting…" (the 2026-06-17 paired-match stall). s486 carried
/// the two values ~0.84 s apart (server clock vs match-start ref); both ≈ "now"
/// works. [RE'd byte-for-byte from s486 / docs §6.2.]
pub fn clock(tick_clock: i64, tick_match_start: i64) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.long(0, tick_clock).long(1, tick_match_start);
    frame(MSGTYPE_CLOCK, w.finish())
}

/// Carrier for a type-54 Match net-object **property update** (op `0x35`). The
/// client's `Match.OnObjectPropertiesChanged` applies the new NetData to the
/// already-spawned Match object — this is how the replicated `MatchState` advances.
pub const MSGTYPE_NETOBJ_UPDATE: u8 = 0x35; // 53/55 family — net-object property change

/// `MaxMatchRounds` — the Match net-object's propId8 (s506: 3, a best-of-3 arena).
pub const MATCH_MAX_ROUNDS: u8 = 3;
/// The Match net-object's propId3 — a constant `Int 21` in every s506 Match frame
/// (purpose unconfirmed; near-constant, not the binding gate). Kept verbatim.
const MATCH_PROP3: i32 = 21;

/// NetData for the single type-54 **Match** net object (s506 obj 123) — the object
/// whose **propId5 = `MatchState`** the client reads to bind its players and advance
/// the match. Capture-proven field layout (byte-diffed against s506 obj 123 across
/// its spawn + every op55 update): `{0:Int id · 1:Byte 54 (Match) · 2:Byte role ·
/// 3:Int 21 · 4:Byte playerCount · 5:Byte MatchState · 6:Float stateTimeoutSeconds ·
/// 7:Byte currentRound · 8:Byte maxRounds · 9:String gameSessionId}`.
///
/// This REPLACES the fork's old per-fighter "ability" type-54 object, which used the
/// same wire shape but hard-coded propId5 = 5 (`BackendMatchCreation`) and a per-
/// fighter ability UUID at propId9. That made the client jump `MatchState` Idle→5,
/// skip `WaitingForPlayers`(3)/`InitialPlayerSetup`(4), and never bind its players.
#[allow(clippy::too_many_arguments)]
fn match_netdata(
    net_object_id: i32,
    role: NetRole,
    player_count: u8,
    state: MatchState,
    state_timeout_secs: f32,
    current_round: u8,
    game_session_id: &str,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, net_object_id)
        .byte(1, NetObjectType::Match as u8)
        .byte(2, role as u8)
        .int(3, MATCH_PROP3)
        .byte(4, player_count)
        .byte(5, state as u8)
        .float(6, state_timeout_secs)
        .byte(7, current_round)
        .byte(8, MATCH_MAX_ROUNDS)
        .string(9, game_session_id);
    w.finish()
}

/// op50 SPAWN (carrier `0x32`) of the type-54 Match net object. Spawned at round
/// start with `MatchState::WaitingForPlayers`(3) so the client constructs its `Match`
/// object and begins binding the local/opponent `PvpPlayer` (s506: spawn role 2
/// Simulated, propId5 = 3, propId6 = 20s). Subsequent state changes use
/// [`update_match`].
#[allow(clippy::too_many_arguments)]
pub fn spawn_match(
    net_object_id: i32,
    player_count: u8,
    state: MatchState,
    state_timeout_secs: f32,
    current_round: u8,
    game_session_id: &str,
) -> Vec<u8> {
    frame(
        MSGTYPE_SPAWN,
        match_netdata(
            net_object_id,
            NetRole::Simulated,
            player_count,
            state,
            state_timeout_secs,
            current_round,
            game_session_id,
        ),
    )
}

/// op55 (carrier `0x35`) Match net-object **property update** — advances the
/// replicated `MatchState` (propId5) on the already-spawned Match object. s506
/// drives 3→4→5→6→7→11 with this; role flips to 1 (Authority) on updates.
#[allow(clippy::too_many_arguments)]
pub fn update_match(
    net_object_id: i32,
    player_count: u8,
    state: MatchState,
    state_timeout_secs: f32,
    current_round: u8,
    game_session_id: &str,
) -> Vec<u8> {
    frame(
        MSGTYPE_NETOBJ_UPDATE,
        match_netdata(
            net_object_id,
            NetRole::Authority,
            player_count,
            state,
            state_timeout_secs,
            current_round,
            game_session_id,
        ),
    )
}

/// op54-small (carrier `0x36`) — per-avatar stat/HP word:
/// `{0:Int avatar_id · 1:Byte 56 (Avatar) · 2:Byte 1 · 3:Byte 65 · 4:ULong (full
/// Health|Stamina|Magicka in hi32 | seq=1 lo32) · 5:ULong 1}`. Full at round-start.
/// [RE'd byte-exact from s486.]
pub fn stat_update(avatar_net_object_id: i32) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, avatar_net_object_id)
        .byte(1, 56)
        .byte(2, 1)
        .byte(3, 65)
        .ulong(4, 0x3FFF_FFFF_0000_0001)
        .ulong(5, 1);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// `PlayerStatsUpdate` (GMID 65, carrier `0x36`, **ENet channel 1**) — carries the
/// current Health/Stamina/Magicka fractions of an avatar as a packed ULong (same
/// layout as `ReceiveDamage` propId 4/5: `Health|Stamina<<10|Magicka<<20` in the
/// HIGH 32 bits, `seq` in the LOW 32 bits). Emitted after a regen tick, an ability
/// cost deduction, or a DoT/potion stat change so the HUD bars update. [s506 ch1]
///
/// `packed` is `Fighter::packed_stats()` for the avatar named at propId 0
/// (`_pvpThisActorStats`); `other_packed` is the same for that avatar's OPPONENT
/// (`_pvpOtherActorStats`, propId 5 — see the prop table in
/// [`super::messages_state`]).
///
/// propId 5 used to be the literal `1`. Because `PackedStats` puts the stat word in
/// the HIGH 32 bits and the sequence id in the LOW 32, `1` decodes to
/// `health 0 / stamina 0 / magicka 0, seq 1` — i.e. every op65 told both clients the
/// *other* fighter was at zero on all three pools. That is the same propId 4/5 pair
/// `receive_damage` and `player_channeling_state_change` already fill correctly, so
/// this was the one emitter in the family that shipped a placeholder.
pub fn player_stats_update(avatar_net_object_id: i32, packed: u64, other_packed: u64) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, avatar_net_object_id)
        .byte(1, super::state::NetObjectType::Avatar as u8)
        .byte(2, 1) // role byte (Authority=1 — same as stat_update round-start)
        .byte(3, 65)
        .ulong(4, packed)
        .ulong(5, other_packed);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// op21 `PlayerWelcome` (carrier `0x36`) on the viewer's OWN Player net object —
/// the FIRST carrier-`0x36` user-message of the round-start. The retail server
/// sends this right after the spawns; the client's `PvpPlayer` needs it to enter
/// the user-message / loadout-upload phase. Without it the client receives the
/// op50 spawns (and ACKs them) but `NetObjectModule.OnUserMessage` never fires →
/// it never uploads its loadout (op54) and hangs at "Connecting…".
///
/// NetData `{0:Int playerObj · 1:Byte 55 Player · 2:Byte 1 Authority · 3:Byte 21
/// (PlayerWelcome gmid) · 4:Byte param}`. Byte-for-byte vs s506 #3522332 (obj 120,
/// p4=21) / #3521912 (obj 116, p4=20). **p4 semantics UNCONFIRMED** — observed 20/21
/// across s506+s477, NOT correlated with obj id or level (so not the arena rank);
/// a small near-constant per-player arena-state byte. Defaulted to the most common
/// observed value (20); refine if a capture pins its meaning. [diffed 2026-06-19:
/// op21 is the carrier-0x36 message the fork was MISSING vs retail s506.]
pub const GMID_PLAYER_WELCOME: u8 = 21;
pub fn player_welcome(player_net_object_id: i32, param: u8) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, player_net_object_id)
        .byte(1, NetObjectType::Player as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GMID_PLAYER_WELCOME)
        .byte(4, param);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// A `CombatScreenInfo` (op55) — a lightweight per-net-object signal carrying
/// only NetObjectInfo (no payload). Emitted for the relevant player/avatar
/// objects as the combat screen comes up.
pub fn combat_screen_info(
    net_object_id: i32,
    net_object_type: NetObjectType,
    role: NetRole,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.net_object_info(net_object_id, net_object_type as u8, role as u8);
    frame(MSGTYPE_COMBAT_SCREEN, w.finish())
}

/// Carrier MessageType for a net-object **SPAWN** (op `0x32` = 50) — the generic
/// object-registration message the server sends at round start so the client can
/// construct each Player/Avatar/Match object. Decoded from two-sided + Taheen
/// captures; see `docs/arena-protocol-spec.md` §6.2 and `docs/arena-journey-log.md` §6.
pub const MSGTYPE_SPAWN: u8 = 0x32; // 50

/// `ControlPropIds` (`dump.cs:588076`) — the replicated properties of the **Control**
/// net object (type 57), the object `PvpControl.Initialize(INetObjectProxy)`
/// (`dump.cs:585831`) binds to and through which the client both receives op79
/// `MatchStateChangeRequest` and sends its c2s `PlayerInfo`.
///
/// Note what is **absent**: `BaseStaggerDuration`, `BlockOptimalTime`,
/// `OptimalBlockResetTime`, `InitialHealthMultiplier`, `PhysicalBlockMultiplier`,
/// `ElementalBlockMultiplier` and `StaminaReductionPerSwing` are settable properties
/// of `PvpClientManager` (`dump.cs:584713-720`) but have **no propId at all** — they
/// are not replicated. Retail's only wire path to them is the debug
/// `SetServerCheat` GameMessage (id 30, `dump.cs:588579`), whose string cheat ids
/// include `"base_stagger_duration"` / `"block_optimal_time"` /
/// `"optimal_block_reset_time"` — and gmid 30 occurs **zero** times in the whole
/// 1.37 M-frame decrypted capture corpus (`arena_udp_frames`, 2026-08-19 sweep), so
/// retail never sends it in a real match. The client sources those values locally.
pub mod control_prop {
    /// `ControlPropIds.LagCompensation` — `dump.cs:588079`.
    pub const LAG_COMPENSATION: u8 = 4;
    /// `ControlPropIds.ServerHitTime` — `dump.cs:588080`.
    pub const SERVER_HIT_TIME: u8 = 5;
    /// `ControlPropIds.InstantShieldBlock` — `dump.cs:588081`.
    pub const INSTANT_SHIELD_BLOCK: u8 = 6;
    /// `ControlPropIds.CombatDebugInfo` — `dump.cs:588082`.
    pub const COMBAT_DEBUG_INFO: u8 = 7;
    /// `ControlPropIds.InputManager` — `dump.cs:588083`.
    pub const INPUT_MANAGER: u8 = 8;
    /// `ControlPropIds.StatePrediction` — `dump.cs:588084`.
    pub const STATE_PREDICTION: u8 = 9;
    /// `ControlPropIds.PauseInroundTime` — `dump.cs:588085`.
    pub const PAUSE_INROUND_TIME: u8 = 10;
    /// `ControlPropIds.PauseLoadoutTime` — `dump.cs:588086`.
    pub const PAUSE_LOADOUT_TIME: u8 = 11;
    /// `ControlPropIds.PauseOpponentShowcaseTime` — `dump.cs:588087`.
    pub const PAUSE_OPPONENT_SHOWCASE_TIME: u8 = 12;
}

/// The retail baseline: all **38** Control spawns in the decrypted capture corpus
/// (15 distinct sessions, 2026-05-31 → 2026-06-29) carry a **single, byte-identical**
/// value tuple — there is no variation to model. [prod `arena_udp_frames`, sweep
/// 2026-08-19.]
///
/// **Three of these values intentionally do NOT match retail** — `LagCompensation`,
/// `InputManager` and `StatePrediction`, all forced `false` by tracker #35. Each is a
/// claim about what the **server** implements, not a client cosmetic toggle, and this
/// fork implements none of the three. Retail could honestly send `true`; we cannot.
/// Sending them `true` (PR #34, live 14:29 UTC 2026-08-17) routed manual swing, block
/// and shield into server paths that do not exist and broke live combat. See each
/// constant for the specific reasoning — and do **not** "restore fidelity" here
/// without first implementing the capability the prop advertises.
///
/// `LagCompensation = false` — **deliberate deviation from retail** (tracker #35).
///
/// Retail sent `true` because retail's server rewound actor positions to the
/// attacker's view-time when registering a hit. **This fork implements no such
/// rewind**: there is no position history, no per-client time offset, and
/// `gamedata::SERVER_HIT_TIME` is declared but never read on any resolution path —
/// hits resolve against present-tick state only. The client's
/// `PvpClientManager.HasLagCompensation` (`dump.cs:584710`) reads this prop, so
/// sending retail's `true` is a claim about a server capability we do not have, and
/// puts hit registration on a path the server never completes.
///
/// Byte-fidelity with the retail capture is *not* the goal for this prop: the prop
/// describes the **sender's** capabilities, and we are not retail. Note also that
/// `PvpDefaultSettings` (`dump.cs:427009`) has no entry for it, so before PR #34 —
/// when the fork spawned no Control object at all and manual combat worked — the
/// client ran on the field default `false`. This restores that.
const CONTROL_LAG_COMPENSATION: bool = false;
/// `ServerHitTime = 0.04 s` — 40 ms. Capture-only: `PvpDefaultSettings`
/// (`dump.cs:427008`) has no entry for it, so this is the observed retail value, not
/// a guess.
const CONTROL_SERVER_HIT_TIME: f32 = 0.04;
/// `InstantShieldBlock = true`. Agrees with `PvpDefaultSettings.INSTANT_SHIELD_BLOCK
/// = True` (`dump.cs:427017`) — two independent sources, same value. With the Control
/// object never spawned (the fork's behaviour before this change) the client falls
/// back to its own default and can apply a shield-raise delay the server does not
/// model.
const CONTROL_INSTANT_SHIELD_BLOCK: bool = true;
/// `CombatDebugInfo = false` — the on-screen combat debug overlay stays off.
const CONTROL_COMBAT_DEBUG_INFO: bool = false;
/// `InputManager = false` — **deliberate deviation from retail** (tracker #35).
///
/// Retail sent `true` because retail's server ran a server-side input manager that
/// accepted, ordered and applied the client's raw input stream. **This fork
/// implements none of that.** Telling the client `true` makes it hand manual input
/// (swing, block, shield raise) to a server path that does not exist, so those
/// inputs are swallowed and never resolve. Abilities and spells activate through a
/// different route and keep working — which is exactly the symptom split the owner
/// reported: "No shield. Cannot block or swing manually. Spells and skills are not
/// showing active but still work."
///
/// Sending retail's byte-exact value here is a **lie about our server**, not
/// fidelity. Set it back to `true` only together with an actual server-side input
/// manager.
const CONTROL_INPUT_MANAGER: bool = false;
/// `StatePrediction = false` — **deliberate deviation from retail** (tracker #35).
///
/// Retail sent `true` because retail's server supported client-side prediction of
/// actor state with server reconciliation. **This fork implements no reconciliation**
/// — it broadcasts authoritative actor-state transitions and never corrects a
/// client's predicted state. With `true` the client predicts locally and then waits
/// for a confirmation the server never sends, which is why locally-driven actions
/// (shield/block/swing) visibly die while server-driven ones survive.
///
/// Same rule as `CONTROL_INPUT_MANAGER`: this prop advertises a **server**
/// capability, so matching retail's byte would be a false claim. Flip it back only
/// alongside real state reconciliation.
const CONTROL_STATE_PREDICTION: bool = false;
/// `Pause{Inround,Loadout,OpponentShowcase}Time = false` — the three debug
/// timer-freeze toggles; retail ships them all off.
const CONTROL_PAUSE_TIME: bool = false;

/// op50 SPAWN (carrier `0x32`) of the type-57 **Control** net object — the PvP
/// settings block retail replicates to the client at the very start of a match.
///
/// **This is the FIRST net object retail spawns**, ~1 s ahead of the two Player
/// spawns and well ahead of the Avatars (capture: s293 obj 0 type 57 @19:01:00 → obj
/// 2 Player → obj 3 Match → obj 5/6 Avatar; s390 obj 477 type 57 → 478/479 Player →
/// 481/482 Avatar; s127 obj 560 type 57 → 561/563 Player). Role is **3 Autonomous**
/// on the spawn (the receiving client owns it).
///
/// `net_object_id` is the same id the op79/op80 flow messages address — capture-
/// proven: s127 spawns type 57 obj **560** and every subsequent op79
/// `MatchStateChangeRequest` / c2s op80 ack on that match carries obj **560**. So the
/// fork's `MatchCombat::flow_controller_id` is exactly this object, and the spawn
/// simply registers it before it is used.
///
/// NetData shape (byte-for-byte vs s127 #954698 and s616 #4413504):
/// `{0:Int id · 1:Byte 57 · 2:Byte 3 · 4:Bool · 5:Float · 6:Bool · 7:Bool · 8:Bool ·
/// 9:Bool · 10:Bool · 11:Bool · 12:Bool}` — note **propId 3 is absent**.
///
/// The *values* are retail's except for prop4 / prop8 / prop9, which tracker #35
/// forces `false`; see the `CONTROL_*` constants for why claiming those would be a
/// false statement about this server.
///
/// **NOT CURRENTLY CALLED — tracker #35.** `engine.rs::broadcast_spawns` no longer
/// emits this object. With it spawned, the client loses the shield and the manual
/// swing while server-driven actions (bash, spells) keep working; forcing the three
/// capability props to `false` (PR #36, live) changed nothing, so it is the
/// *presence* of the Control object the client reacts to, not its values. The
/// builder and its capture-fidelity tests below are kept because the evidence behind
/// them is sound (38 byte-identical retail spawns across 15 sessions, all nine
/// propIds proved) — something the client needs alongside the spawn is still
/// missing. Re-enable the call only with a way to test against a real client first.
pub fn spawn_control(net_object_id: i32) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, net_object_id)
        .byte(1, NetObjectType::Control as u8)
        .byte(2, NetRole::Autonomous as u8)
        .bool(control_prop::LAG_COMPENSATION, CONTROL_LAG_COMPENSATION)
        .float(control_prop::SERVER_HIT_TIME, CONTROL_SERVER_HIT_TIME)
        .bool(
            control_prop::INSTANT_SHIELD_BLOCK,
            CONTROL_INSTANT_SHIELD_BLOCK,
        )
        .bool(control_prop::COMBAT_DEBUG_INFO, CONTROL_COMBAT_DEBUG_INFO)
        .bool(control_prop::INPUT_MANAGER, CONTROL_INPUT_MANAGER)
        .bool(control_prop::STATE_PREDICTION, CONTROL_STATE_PREDICTION)
        .bool(control_prop::PAUSE_INROUND_TIME, CONTROL_PAUSE_TIME)
        .bool(control_prop::PAUSE_LOADOUT_TIME, CONTROL_PAUSE_TIME)
        .bool(
            control_prop::PAUSE_OPPONENT_SHOWCASE_TIME,
            CONTROL_PAUSE_TIME,
        );
    frame(MSGTYPE_SPAWN, w.finish())
}

/// Spawn a **Player** net-object (the per-player object the client renders + names).
/// `role`: [`NetRole::Autonomous`] (3) for the viewer's OWN player, [`NetRole::Simulated`]
/// (2) for the opponent. `rank_a`/`rank_b` are the two trailing ints (arena rank/index —
/// captured 72/72 for Taheen, 6/7 for flapdroid; exact meaning TBD, non-fatal to render).
/// Byte-verified against session-486 (Taheen) frame.
pub fn spawn_player(
    net_object_id: i32,
    role: NetRole,
    name: &str,
    character_uuid: &str,
    rank_a: i32,
    rank_b: i32,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, net_object_id)
        .byte(1, NetObjectType::Player as u8)
        .byte(2, role as u8)
        .string(3, name)
        .string(4, character_uuid)
        .int(5, rank_a)
        .int(6, rank_b);
    frame(MSGTYPE_SPAWN, w.finish())
}

/// Spawn an **Avatar** net-object (the in-arena fighter body). Sparse NetData
/// (props 0,1,2,4 — no display name); links to the character UUID for appearance/gear.
pub fn spawn_avatar(net_object_id: i32, role: NetRole, character_uuid: &str) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, role as u8)
        .string(4, character_uuid);
    frame(MSGTYPE_SPAWN, w.finish())
}

/// op54 (carrier `0x36`) — the per-player **PROFILE**: the full character + equipped
/// gear as JSON, so the client can construct the (opponent's) avatar — appearance,
/// gear, abilities, PvP stats. `equipped_items_json` = `{"equippedItems":{…}}`;
/// `character_json` = the character (`id`+`name`+`tagId`+`equippedAbilities`+
/// `abilities`+customization+PvP stats). Tens of KB → ENet fragments it (rusty_enet
/// auto-fragments a reliable packet). Decoded from the reassembled s486 op54
/// (docs/arena-protocol-spec.md §6.2). NetData: p0=player obj id, p1=55 Player,
/// p2=1 (Authority), p3=35 (the profile GameMessageId), p4/p5=the JSON, p6=Bool.
///
/// **p6 = `false`** — capture-proven from the reassembled s506 op54 PROFILE (the
/// last byte after the closing `}` of the character JSON is `0x00`). The original
/// implementation guessed `true`; retail sends `false`. [diffed 2026-06-19 against
/// s506 player B "Blank" profile (16 fragments, 20776 B).]
pub fn player_profile(
    player_net_object_id: i32,
    equipped_items_json: &str,
    character_json: &str,
    hide_helmet: bool,
) -> Vec<u8> {
    // op54 is opponent-only (a client is never sent its own profile), so the gear
    // here is always seen by ANOTHER player: a clone flagged `showToOthersAsBase`
    // (its packs still rolling out) goes out as its retail base. A client without
    // the clone's pack stalls building the avatar otherwise (2026-12-10, match
    // 453b9faa: Android never left Spawning). Done here, in the one builder, so
    // every op54 sender — round start, between-round refresh, AI copies — is
    // covered. Unflagged clones (the default) pass through unchanged.
    let equipped_items_json =
        blades_lib::game_data::newblades_content::clones_as_base_in_json(equipped_items_json);
    let mut w = NetDataWriter::new();
    w.int(0, player_net_object_id)
        .byte(1, NetObjectType::Player as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, 35) // the profile message's GameMessageId (propId 3)
        .string(4, equipped_items_json.into_owned())
        .string(5, character_json)
        // propId 6 = `OpponentLoadoutMessage.HideHelmet` (the message's only bool).
        // Hardcoding false here made every opponent render wearing their helmet
        // regardless of their own toggle.
        .bool(6, hide_helmet);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// Build a `ReceiveDamage` — the s2c authoritative damage event. Carrier
/// MessageType `0x36` (54); the real GameMessageId (50) lives at NetData propId 3
/// (carrier 54 is shared with swipe/ability/etc.). The message describes the
/// `damaged` actor: propId 4 = its packed pools post-hit, propId 5 = the
/// opponent's. `total_damage` is the sum of the health-affecting component values
/// (stat-drain types — Stamina/Magicka — are listed as components but excluded
/// from the total); the caller's `DamageModel` computes both. Byte-verified
/// against session-293 frame 1956589.
#[allow(clippy::too_many_arguments)]
pub fn receive_damage(
    damaged_net_object_id: i32,
    damaged_net_object_type: u8,
    damaged_packed_stats: u64,
    other_packed_stats: u64,
    source: DamageSource,
    flags: u8,
    total_damage: f32,
    combo: i16,
    active_side: ActiveSide,
    most_resisted: DamageType,
    components: &[(DamageType, f32)],
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.net_object_info(
        damaged_net_object_id,
        damaged_net_object_type,
        NetRole::Authority as u8,
    )
    .byte(3, 50) // gameMessageId = ReceiveDamage (the real discriminator)
    .ulong(4, damaged_packed_stats)
    .ulong(5, other_packed_stats)
    .byte(6, source as u8)
    .byte(7, flags)
    .float(8, total_damage)
    .int16(9, combo)
    .byte(10, active_side as u8)
    .byte(11, most_resisted as u8)
    .byte(12, components.len() as u8);
    for (k, (ty, val)) in components.iter().enumerate() {
        let base = 13 + 2 * k as u8;
        w.byte(base, *ty as u8).float(base + 1, *val);
    }
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// propId 7 of op51 — which KIND of thing applied the status.
///
/// `STATUS_SOURCE_ELEMENTAL` is sent for the four elemental conditions and
/// `STATUS_SOURCE_NONE` for everything else. Retail also uses `1` for an
/// alchemy effect, which additionally carries an `AlchemyInfo` block on propIds
/// 8..12; we do not emit alchemy effects, so we never send `1`.
///
/// Measured over 2,889 retail op51 messages in captures s615 + s616: 329 zeros,
/// and they are exactly Burning(4) 84 + Frozen(5) 163 + Enervated(6) 35 +
/// Poisoned(7) 47. Every other status is 255.
/// [`docs/arena-status-resistance-spec.md` §5.3a]
const STATUS_SOURCE_ELEMENTAL: u8 = 0;
const STATUS_SOURCE_ALCHEMY: u8 = 1;
const STATUS_SOURCE_NONE: u8 = 255;

/// Is this one of the four elemental conditions retail marks with propId 7 == 0?
///
/// Derived from the status rather than passed in by the caller. It used to be a
/// parameter, and every one of the ten call sites passed `0` — so we sent
/// "elemental" for Staggered, Paralyzed, Blind, Dodging and ElementalStormArmor,
/// where retail sends 255. The doc comment on this function stated the correct
/// rule the whole time; only the call sites were wrong. A value that is a pure
/// function of another argument should not be a parameter.
fn status_source_kind(status: StatusEffectType) -> u8 {
    match status {
        StatusEffectType::Burning
        | StatusEffectType::Frozen
        | StatusEffectType::Enervated
        | StatusEffectType::Poisoned => STATUS_SOURCE_ELEMENTAL,
        _ => STATUS_SOURCE_NONE,
    }
}

/// `ChangeCombatStatusEffect` (51) — a status effect (condition / buff) was applied or
/// removed on an actor. Carrier `0x36`, GMID at propId 3. Capture-proven layout
/// (`docs/arena-status-resistance-spec.md` §5.3/§5.3a, 2 889 messages): `{0:Int actorObj ·
/// 1:Byte 56 Avatar · 2:Byte 1 Authority · 3:Byte 51 · 4:Bool apply/remove · 5:Byte
/// StatusEffectType · 6:Float duration · 7:Byte statusSourceKind}`, plus
/// `8..12 AlchemyInfo` when propId 7 is 1 (see `change_combat_status_effect_alchemy`).
pub fn change_combat_status_effect(
    actor_net_object_id: i32,
    apply: bool,
    status: StatusEffectType,
    duration: f32,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, actor_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::ChangeCombatStatusEffect as u8)
        .bool(4, apply)
        .byte(5, status as u16 as u8)
        .float(6, duration)
        .byte(7, status_source_kind(status));
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// Alchemy-flavoured op51 `ChangeCombatStatusEffect` (propId7 == 1).
///
/// Retail uses this extended layout for AlchemyInfo-driven consumables: propIds 8..12
/// repeat the effect type and carry its magnitude, duration, charge count, and affected
/// damage type. Removes still use the plain op51 shape; the extra block is the
/// originating AlchemyInfo, not lifetime state.
pub fn change_combat_status_effect_alchemy(
    actor_net_object_id: i32,
    apply: bool,
    status: StatusEffectType,
    duration: f32,
    value: f32,
    charge_count: u8,
    affected_damage_type: DamageType,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, actor_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::ChangeCombatStatusEffect as u8)
        .bool(4, apply)
        .byte(5, status as u16 as u8)
        .float(6, duration)
        .byte(7, STATUS_SOURCE_ALCHEMY)
        .byte(8, status as u16 as u8)
        .float(9, value)
        .float(10, duration)
        .int(11, charge_count as i32)
        .byte(12, affected_damage_type as u8);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// The constant NetData propId 6 of every captured `PlayerChannelingStateChange` —
/// `4` in **all 1 182** de-duplicated prod op53 frames. Semantics unconfirmed (most
/// likely the `PlayerStateChange` base's `stateId`, i.e. the "channelling" actor
/// state); kept verbatim rather than guessed at.
const CHANNELING_STATE_ID: u8 = 4;

/// op53 `PlayerChannelingStateChange` (carrier `0x36`, GameMessageId at NetData
/// propId 3) — the caster's spell/ability CAST (channel) state change. This is what
/// drives the client's cast animation and channelling VFX; with it missing, spells
/// fire with no build-up. Retail sends it immediately after the
/// `PerformExecuteAbility` (38) echo (s127: c2s op37 #954963 → s2c op38 #954965 →
/// s2c op53 #954966).
///
/// **Capture-derived layout** — 1 182 de-duplicated prod frames (2 450 raw), every
/// one of them s2c and carrier `0x36` (NOT `0x35`: that carrier is the net-object
/// property update `MSGTYPE_NETOBJ_UPDATE`, a different family that older notes
/// conflated with op53). propIds and type nibbles are identical in all 1 182:
///
/// `{0:Int avatarObj · 1:Byte 56 Avatar · 2:Byte 1 Authority · 3:Byte 53 ·
///   4:ULong caster packed stats · 5:ULong opponent packed stats ·
///   6:Byte 4 Channeling · 7:ByteArray stateHistory · 8:Float <time, s> · 9:String abilityUuid}`
///
/// propId 4/5 carry the same packed-pool word as `ReceiveDamage`/`PlayerStatsUpdate`
/// (`Health|Stamina<<10|Magicka<<20` in the hi32, seq in the lo32) — decoding them
/// against the captures tracks the caster's and the opponent's bars draining.
///
/// **propId 7** is the caster's `PvpPlayerStateHistory` ring, `[count u8][firstIndex
/// u16-LE][count × stateId]` (`PvpPlayerStateHistory$$PackStateHistory@0x206e6c0`),
/// with `Channeling` (4) as its newest entry — the three captured blobs below decode
/// that way, tail 4. On the wire it is a `ByteArray` with a **u8** length prefix
/// (proven: with u8 all 1 182 frames parse to exactly their byte length, with u16 none
/// do). **It is required.** `PlayerStateChangeMessage$$Deserialize@0x206786c` always
/// reads propId 7 through `NetData$$GetPropertyByteArray@0x1ebc8d4`, which indexes a
/// `Dictionary<byte, NetDataProperty>` and throws on a missing key, and
/// `PvpPlayerStateHistory$$UnpackStateHistory@0x206e3ac` throws on a blob shorter than
/// 3 bytes. This builder used to omit it as "unmodelled", so the client dropped every
/// op53 we ever sent (combat-spec 12 §0.2 / 12-D1; the stuck cast pose of #113/#227).
///
/// **propId 8** — a float, always a multiple of 1/60 s. It is demonstrably **NOT**
///   the shipped `_channelDuration`: that value is rank-invariant per ability
///   (Fireball 0.9, Lightning Bolt 0.5, Poison Cloud 1.3, `cfee0b02…` 1.12) whereas
///   the captured floats spread widely for one ability (Lightning Bolt 0.15…1.27,
///   Fireball 0.03…1.83), and `4be1d681…` — which defines no `_channelDuration` at
///   all — still appears with 0.33/0.35/1.63. The deduped histogram peaks at
///   0.12…0.35 s, which reads like an elapsed/latency offset. We send the caster's
///   own shipped `_channelDuration` because that is the value with the right
///   *meaning* for a cast-animation length; the exact retail semantics stay open.
pub fn player_channeling_state_change(
    caster_avatar_net_object_id: i32,
    caster_packed_stats: u64,
    opponent_packed_stats: u64,
    channel_duration_secs: f32,
    ability_uuid: &str,
    state_blob: &[u8],
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, caster_avatar_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::PlayerChannelingStateChange as u8)
        .ulong(4, caster_packed_stats)
        .ulong(5, opponent_packed_stats)
        .byte(6, CHANNELING_STATE_ID)
        .put(7, arena_proto::NetDataValue::ByteArray(state_blob.to_vec()))
        .float(8, channel_duration_secs)
        .string(9, ability_uuid);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// op83 `ModifyAbilityCooldowns` — shift every equipped Spell/Maneuver cooldown of the
/// avatar at propId 0 by `cooldown_modification_secs` (positive = longer, negative =
/// a refund).
///
/// **The only way a PvP player's cooldowns move.** The local
/// `PvpPlayerActor$$ModifyCooldowns@0x1a32ad0` is a bare `ret`, so the client never
/// applies a Harrying Bash or Focusing Dodge cooldown change it simulates itself;
/// `PvpAvatar$$OnAbilityMessage@0x1793cc0` routes this message to
/// `Actor$$ForceModifyCooldowns@0x1c5a0dc` → `ModifyCooldownsInternal@0x1c59f84`
/// (combat-spec 07 §6.4). Without it the victim's HUD shows skills ready that the
/// server refuses, silently (#227).
///
/// Layout `{0:Int avatarObj · 1:Byte 56 Avatar · 2:Byte 1 Authority · 3:Byte 83 ·
/// 4:Float _cooldownModification}`. The class derives `GameMessage` directly, and
/// `ModifyAbilityCooldownsMessage$$Deserialize@0x1cecbbc` reads exactly one property
/// after the base `NetObjectUserMessage$$Deserialize@0x1ec16ec`, storing it as a float
/// at `+0x2c` (`_cooldownModification`). The first property after that base is propId
/// 4 — the same pattern as op51 `ChangeCombatStatusEffectMessage$$Deserialize@0x1ce2c0c`,
/// whose propId 4 is capture-proven. **No retail op83 frame is in the corpus**, so this
/// layout is read from the binary, not byte-diffed.
pub fn modify_ability_cooldowns(
    avatar_net_object_id: i32,
    cooldown_modification_secs: f32,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, avatar_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::ModifyAbilityCooldowns as u8)
        .float(4, cooldown_modification_secs);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// op58 `PlayerManeuverStateChange` — the MANEUVER ANIMATION frame, and the
/// maneuver's exact counterpart to op53 for a spell.
///
/// CAPTURE-PINNED against all 2,941 captured s2c frames, every one of which carries
/// exactly propIds 0..=10 and `NetObjectType::Avatar` / `NetRole::Authority`:
///
/// ```text
///   {0:Int avatarObj · 1:Byte 56 Avatar · 2:Byte 1 Authority · 3:Byte 58
///    · 4:ULong caster packed stats · 5:ULong opponent packed stats
///    · 6:Byte 11 ActorStateType::Maneuver · 7:ByteArray stateHistory
///    · 8:Float timeInState · 9:String abilityUuid · 10:Byte ActorAnimation}
/// ```
///
/// propId 6 is **11 (Maneuver) in all 2,941 frames** — the value that never appears
/// on gmid 39, which is why an actor-state search that omits 58 concludes retail
/// never sends `Maneuver` at all.
///
/// **Why this exists (report #24, "shield bashes had no animation").** The cast
/// echo splits cleanly by ability kind, measured over 60 decrypted sessions:
///
/// ```text
///   after a bash  op38 (n=788):   op58 in 785  (100%),  op53 in 0
///   after a spell op38 (n=1330):  op53 in 1324 (100%),  op58 in 0
/// ```
///
/// We sent op53 for both and never sent op58 at all, so a bash had no animation
/// frame on the wire — nothing for the client to play.
///
/// **propId 7** is the fighter's real `PvpPlayerStateHistory`: a variable-length blob
/// (6…23 B, 941 distinct values across the 2,941 frames). It is present in every
/// retail op58 and its newest entry is always `Maneuver` (11). Omitting it left the
/// client without the state transition that selects the animation, which made a
/// correctly classified Piercing Strikes cast look like a generic spell cast.
///
/// **propId 8** is `timeInState`, and at state ENTRY — the only moment we emit —
/// that is 0.0. Retail's spread (0.0 … 8.0 s, with genuine zeros in every ability:
/// 18/590, 16/485, 4/243) is consistent with elapsed time accruing on later frames
/// of the same state; we send one frame, at entry, so 0.0 is the honest value. The
/// exact retail semantics stay open, exactly as they do for op53's propId 8.
pub fn player_maneuver_state_change(
    caster_avatar_net_object_id: i32,
    caster_packed_stats: u64,
    opponent_packed_stats: u64,
    time_in_state_secs: f32,
    ability_uuid: &str,
    animation: ActorAnimation,
    state_blob: &[u8],
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, caster_avatar_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::PlayerManeuverStateChange as u8)
        .ulong(4, caster_packed_stats)
        .ulong(5, opponent_packed_stats)
        .byte(6, ActorStateType::Maneuver as u8)
        .put(7, arena_proto::NetDataValue::ByteArray(state_blob.to_vec()))
        .float(8, time_in_state_secs)
        .string(9, ability_uuid)
        .byte(10, animation as u8);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// op78 `PlayerPlayVFX` — "play this effect now".
///
/// CAPTURE-PINNED against all 284 captured s2c frames, every one carrying exactly
/// propIds 0..=8 and the same three trailing constants:
///
/// ```text
///   {0:Int avatarObj · 1:Byte 56 Avatar · 2:Byte 1 Authority · 3:Byte 78
///    · 4:String firstPersonVfx · 5:String thirdPersonVfx
///    · 6:Int 1 · 7:Int 1 · 8:Int 2}
/// ```
///
/// propId 4 is what the acting player sees and propId 5 what everyone else sees —
/// the game ships a first- and third-person variant of each effect and names both
/// in one message.
///
/// **Retail sends it only for a restoration payout**, never for a drink. The
/// uuids are the Regen health / magicka pair the potions also use, which first
/// read as "the drink visual", but every one of the 268 frames in the 46 decoded
/// sessions follows an Absorb, Adrenaline Dodge or Renewing Dodge cast by the same
/// avatar, and no potion drink without such a cast nearby is followed by one
/// (see `resolve::restoration_vfx_frames`). Our post-drink op78 is a deliberate
/// non-retail addition (#78).
///
/// Weapon glow is NOT this message — it does not appear in the corpus at all, and
/// is most likely client-side from the item's enchantment. Do not extend this to
/// cover it without evidence.
pub fn player_play_vfx(
    avatar_net_object_id: i32,
    first_person_vfx: &str,
    third_person_vfx: &str,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, avatar_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::PlayerPlayVFX as u8)
        .string(4, first_person_vfx)
        .string(5, third_person_vfx)
        // 1 / 1 / 2 in all 284 frames. Constant, so carried as constants rather
        // than modelled as fields whose meaning we would be guessing at. They are
        // the two `AbilityVFXTarget`s and the `AbilityVFXAnchor`, and retail writes
        // them as 4-byte Ints (type nibble 0), not Bytes: s293 #1958815, pinned by
        // `player_play_vfx_matches_capture`.
        .int(6, 1)
        .int(7, 1)
        .int(8, 2);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// op64 `PerformConsumeConsumable` (carrier `0x36`, GameMessageId at NetData propId
/// 3) — the server's authoritative confirmation that a fighter drank its equipped
/// consumable. Sent to BOTH players so each renders the drink animation.
///
/// Capture-derived layout (554 prod frames, all s2c, all carrier `0x36`, all this
/// exact shape): `{0:Int avatarObj · 1:Byte 56 Avatar · 2:Byte 1 Authority ·
/// 3:Byte 64 · 4:String consumableItemUuid}`. The UUIDs resolve against the capture
/// platform's `uuid_labels` to real items (`d826ea12…` = "Potion of Light Healing",
/// `819094ad…` = "Potion of Healing"), and match the UUID the same avatar declared
/// in its `EquipAbilitiesAndConsumables` (56) upload — see
/// [`super::input::parse_equip_consumables`]. Byte-for-byte vs s127 #962751.
pub fn perform_consume_consumable(avatar_net_object_id: i32, consumable_uuid: &str) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, avatar_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::PerformConsumeConsumable as u8)
        .string(4, consumable_uuid);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// `DamageNegated` (66) — a Ward/Absorb/Dodge pool fully ate a hit (no damage payload).
/// Carrier `0x36`, GMID at propId 3, on the defending Avatar. A bare NetObjectInfo +
/// GMID signal (the captured op66 carries no further fields — §3.3/§4.5). Emitted
/// INSTEAD of letting the hit reduce HP when a negation pool consumed the whole hit.
pub fn damage_negated(defender_net_object_id: i32) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, defender_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::DamageNegated as u8);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// `StopAbility` (60) — the server ends an ability step the client cannot end alone.
///
/// Carrier `0x36` on the CASTER's Avatar, GMID at propId 3, the ability's uuid at
/// propId 4 (`StopAbilityMessage._abilityId`, dump.cs:588914). Retail layout, every
/// Blizzard Armor break in the decoded corpus (s399, s517, s572):
/// `{0: casterObj, 1: 56 Avatar, 2: 1 Authority, 3: 60, 4: abilityUuid}`, sent in the
/// same millisecond as the op51 remove of `ElementalStormArmor` (16).
///
/// The storm armors need it: their client step (`AbilityDoStormArmor`) has no
/// duration — `GetRemainingDuration` returns `float.MaxValue` — so the armor's
/// animation runs until the server stops it (report #332).
pub fn stop_ability(avatar_net_object_id: i32, ability_uuid: &str) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, avatar_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::StopAbility as u8)
        .string(4, ability_uuid);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// Build a `RequestExecuteAbility` (gmid 37) c2s frame for `ability_uuid` on the
/// caster's actual Avatar net object.
///
/// Bots have no ENet peer and therefore no client to send this, but the cast path
/// (`resolve_ability_cast`) echoes the request bytes back as the op38 authoritative
/// perform. Rather than give bots a second, parallel cast implementation that could
/// drift from the human one, they synthesise the frame a client would have sent and
/// go through the identical path.
///
/// Layout is exactly what `input::parse_execute_ability` scans for. The apparent
/// `02 00 00` "separator" in captured low-numbered Avatar ids is actually bytes
/// 1..3 of propId 0's little-endian i32; preserving that distinction is what lets
/// this builder address any allocated Avatar instead of hard-coding captured id 565.
pub fn request_execute_ability(caster_avatar_net_object_id: i32, ability_uuid: &str) -> Vec<u8> {
    debug_assert_eq!(ability_uuid.len(), 36, "ability UUID must be 36 chars");
    let mut frame = Vec::with_capacity(2 + 6 + 8 + 36);
    frame.push(0x84); // c2s marker
    frame.push(0x36); // UserMessage carrier
    frame.extend_from_slice(&[0x04, 0x1F, 0x70, 0x77, 0x0A]); // NetData header
    frame.extend_from_slice(&caster_avatar_net_object_id.to_le_bytes());
    frame.extend_from_slice(&[
        0x38, // p1 type = Avatar
        0x03, // role = Autonomous
        0x25, // gmid = 37
        0x24, 0x00, // u16-LE length = 36
    ]);
    frame.extend_from_slice(ability_uuid.as_bytes());
    frame
}

/// `PlayerDeadStateChange` (29) — the addressed avatar died (the killing blow).
///
/// Carrier `0x36`, one of the avatar-state-change family on the Avatar net-object,
/// GameMessageId at propId 3. Layout, pinned across **196 deaths in 8 prod sessions**
/// (s615/s616 two-sided + 468/470/601/605/447/572):
///
/// ```text
/// 0:Int  deadAvatarObj        4:ULong PvpThisActorStats (dying: health ALWAYS 0)
/// 1:Byte 56 Avatar            5:ULong PvpOtherActorStats (the killer)
/// 2:Byte 1 Authority          6:Byte  ActorStateType = 3 Dead   (196/196)
/// 3:Byte 29                   7:ByteArray PvpPlayerStateHistory
///                             8:Float timeInPreviousState
///                             9,10:Bool ActorDeadState.Parameters (false in 196/196)
/// ```
///
/// **propId 6 is the ACTOR STATE, not the damage source.** The single s506 sample this
/// was originally modelled from read `p6 = 3` and that was interpreted as
/// `DamageSource::WeaponManeuver`, which is also 3 — an exact collision that made one
/// sample ambiguous. Across 196 deaths p6 is 3 regardless of what killed the fighter
/// (Attack 119, WeaponManeuver 52, StatusEffect 10, Revenge 9, Spell 3, …), so it is
/// `ActorStateType::Dead`. Passing a real DamageSource here would send `Attack`(1) as
/// state `Blocking`(1) on a sword kill.
///
/// **propIds 7-10 were missing entirely.** propId 7 matters beyond completeness: the
/// client picks the death animation from the pose the fighter was in when it died, and
/// that pose is the tail of this ring. Retail's spread over 196 deaths — Staggered 56,
/// Idle 40, Blocking 24, Charging 23, Recovery 21, Paralyzed 15, … — is what makes each
/// ragdoll look a little different. Sending no history leaves the client with nothing
/// to vary on.
///
/// The ragdoll itself is client-side: `OpponentDeadState` picks a 4-6 s dwell and takes
/// its force vectors from prefab constants, its direction from the killing blow's
/// `ActiveSide`, and its variant from that blow's `DamageSource`. Nothing in the death
/// window carries a seed — all 196 bodies parse with zero leftover bytes and every prop
/// maps to a named il2cpp field, so there is nowhere for one to hide.
pub fn player_dead(
    dead_avatar_net_object_id: i32,
    dead_packed_stats: u64,
    other_packed_stats: u64,
    state_history: &[u8],
    time_in_previous: f32,
) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, dead_avatar_net_object_id)
        .byte(1, NetObjectType::Avatar as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::PlayerDeadStateChange as u8)
        .ulong(4, dead_packed_stats)
        .ulong(5, other_packed_stats)
        .byte(6, ActorStateType::Dead as u8)
        .bytes(7, state_history)
        .float(8, time_in_previous)
        // `ActorDeadState.Parameters` is `{ShouldKneel, HasConceded, SpawnedDead}` in
        // il2cpp — three fields, two on this frame. ConcedeMatch's 1,302 captured
        // messages ride their own bare carrier and therefore do not reveal which
        // two ActorDead fields serialise; both are false in every observed death,
        // which is what we send.
        .bool(9, false)
        .bool(10, false);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// `MatchPostRoundInfoMsg` (48) — the round/match RESULT, sent at the PostRound
/// transition on the **Match** net-object. **This is the real retail "who won"
/// message** (s506 sends op48, never op49): the client reads it to show the
/// per-round result and to TALLY the running score.
///
/// **Field semantics (dump.cs `MatchPostRoundInfoMessage : MatchInfoMessage`, 589846):**
/// beyond the NetObjectInfo header + gmid, the message carries `RoundNumber` (which
/// round this result is for), `WinnerPlayerId`/`LoserPlayerId` (this round's result),
/// `MatchConceded`/`OpponentDisconnected`/`IsMatchEnded` bools, `MatchWinnerPlayerId`
/// (the OVERALL match winner — only meaningful once `IsMatchEnded`), and a trailing
/// telemetry id. **The client accumulates the score from the per-round Winner/Loser it
/// sees each round, and only closes the match when `IsMatchEnded` is true.**
///
/// **CAPTURE-PINNED 2026-07-30 — and it overturns two earlier claims.**
///
/// The previous comment said op48 "was never captured (0 rows in all prod sessions),
/// so this layout is dump.cs-derived, not byte-pinned". That is wrong: there are
/// **375 s2c op48 frames across 43 sessions**. Decoding all of them gives the exact
/// contract, with no exceptions:
///
/// ```text
///   {0:Int matchObj · 1:Byte 54 Match · 2:Byte 1 Authority · 3:Byte 48
///    · 4:Int 3                      <- CONSTANT, never the live round number
///    · 5,6   :String round-1 winner,loser
///    · 7,8   :String round-2 winner,loser  ("" until round 2 completes)
///    · 9,10  :String round-3 winner,loser  ("" until round 3 completes)
///    · 11:Byte  completedRounds - 1
///    · 12,13 :String most-recent round winner,loser
///    · 14:Bool MatchConceded · 15:Bool IsMatchEnded
///    · 16:String MatchWinnerPlayerId (non-empty iff IsMatchEnded)
///    · 17:Bool OpponentDisconnected · 18:String matchId}
/// ```
///
/// Observed combinations (375 frames): `pairs=1,p11=0,ended=false` ×45;
/// `pairs=2,p11=1,ended=false` ×6 (a 1-1 match going to round 3);
/// `pairs=2,p11=1,ended=true` ×271 (a 2-0 sweep); `pairs=3,p11=2,ended=true` ×53.
/// propId 11 is ALWAYS `pairs-1`, and propId 4 is ALWAYS 3.
///
/// So the message is **cumulative**: the client reads the whole round-by-round array
/// and tallies the score from it. That is why the earlier "bug-1 fix" made things
/// worse rather than better — it started sending the live round number at propId 4
/// (retail always sends 3) while still emitting a single result duplicated into the
/// round-2 slot with `11` hardcoded to 1. After round 1 the client therefore saw two
/// recorded rounds under a round number it did not expect; the reported symptoms were
/// "0-0 after round 1, then 3-0 or 0-3, and the third round labelled the 4th".
///
/// The `RoundInfo[]` the base class serializes IS representable after all — it is just
/// these three fixed (winner, loser) slot pairs.
#[allow(clippy::too_many_arguments)]
pub fn match_post_round_info(
    match_net_object_id: i32,
    // Cumulative per-round results, round 1 first: (winner_uuid, loser_uuid).
    round_results: &[(String, String)],
    match_id: &str,
    is_match_ended: bool,
    /* MatchConceded (propId 14). Capture-proven to be genuinely set: 4 of the 375
    captured op48 frames carry true. It was hardcoded false here, which the
    corpus disproves. */
    conceded: bool,
) -> Vec<u8> {
    let latest = round_results.last().map(|(w, l)| (w.as_str(), l.as_str()));
    let match_winner = match (is_match_ended, latest) {
        (true, Some((w, _))) => w,
        _ => "",
    };
    post_round_info(
        match_net_object_id,
        round_results,
        latest,
        match_id,
        is_match_ended,
        conceded,
        match_winner,
    )
}

/// op48 for a CONCESSION, as one recipient sees it. `round_results` is cumulative and
/// ends with the conceded round, (survivor, conceder).
///
/// The survivor's copy is [`match_post_round_info`] with `MatchConceded` and
/// `IsMatchEnded` set — W = survivor at 12, L = conceder at 13, p16 = survivor. It
/// matches both captured concessions field for field (s168 1039937, s394 2787937;
/// docs/client6-arena-review.md "C6-CONCEDE-CORPUS" in newblades-project).
///
/// The conceder's copy is the same frame with `WinnerPlayerId` (12) EMPTY. No capture
/// holds a conceder's copy, but retail's client only reaches its "Conceded!" branch
/// that way: `PvpHUDMenu$$OnMatchPostRound@0x18E5D84` shows state 14
/// (`PLAYER_CONCEDED_STRING`) for `MatchConceded` with an empty winner, and for the
/// survivor's frame it would show a lost round instead. 13, 14, 15 and 16 stay as the
/// survivor's, so the cumulative slots, the tally and the match winner agree.
pub fn match_post_conceded_info(
    match_net_object_id: i32,
    round_results: &[(String, String)],
    match_id: &str,
    to_conceder: bool,
) -> Vec<u8> {
    let (survivor, conceder) = round_results
        .last()
        .map(|(w, l)| (w.as_str(), l.as_str()))
        .unwrap_or(("", ""));
    let latest_w = if to_conceder { "" } else { survivor };
    post_round_info(
        match_net_object_id,
        round_results,
        Some((latest_w, conceder)),
        match_id,
        true,
        true,
        survivor,
    )
}

/// op48 for a REPLAYED double KO (AUTHORED; no retail capture has one): the round
/// happened but nobody won it. The cumulative array carries only the decided rounds,
/// and the most-recent pair at 12/13 is empty, which is how the client represents a
/// tied round (`MatchPostRoundInfoMessage$$IsTied@0x1cebbd0` = winner id and loser id
/// both empty). The client's tally therefore stays equal to the server's score.
pub fn match_post_tied_round_info(
    match_net_object_id: i32,
    decided_results: &[(String, String)],
    match_id: &str,
) -> Vec<u8> {
    post_round_info(
        match_net_object_id,
        decided_results,
        Some(("", "")),
        match_id,
        false,
        false,
        "",
    )
}

fn post_round_info(
    match_net_object_id: i32,
    round_results: &[(String, String)],
    latest: Option<(&str, &str)>,
    match_id: &str,
    is_match_ended: bool,
    conceded: bool,
    // MatchWinnerPlayerId (16): the OVERALL winner, non-empty in exactly the frames
    // where IsMatchEnded is true (271 + 53 captured frames, no exceptions).
    match_winner: &str,
) -> Vec<u8> {
    // The client tallies the displayed score from this cumulative array, so every
    // completed round must be present, in order. Slots are (5,6), (7,8), (9,10) —
    // three, because the match is best-of-3 — and unused slots are empty strings.
    let slot = |i: usize| -> (&str, &str) {
        round_results
            .get(i)
            .map(|(w, l)| (w.as_str(), l.as_str()))
            .unwrap_or(("", ""))
    };
    let (w1, l1) = slot(0);
    let (w2, l2) = slot(1);
    let (w3, l3) = slot(2);

    // propId 11 = index of the LAST filled slot (= completed rounds - 1). Exact in all
    // 375 captured frames: 1 round→0, 2→1, 3→2.
    let last_index = round_results.len().saturating_sub(1) as u8;

    // The most recent round's winner/loser is repeated at 12/13 in every capture.
    let (latest_w, latest_l) = latest.unwrap_or(("", ""));

    let mut w = NetDataWriter::new();
    w.int(0, match_net_object_id)
        .byte(1, NetObjectType::Match as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::MatchPostRoundInfoMsg as u8)
        // RoundNumber is a CONSTANT 3, not this round's index — it is 3 in all 375
        // captured frames, including mid-match ones. Sending the live round number
        // here is a deviation from retail (see the doc comment).
        .int(4, ROUND_NUMBER_CONST)
        .string(5, w1)
        .string(6, l1)
        .string(7, w2)
        .string(8, l2)
        .string(9, w3)
        .string(10, l3)
        .byte(11, last_index)
        .string(12, latest_w)
        .string(13, latest_l)
        .bool(14, conceded) // MatchConceded — see the corpus note above
        .bool(15, is_match_ended) // IsMatchEnded
        .string(16, match_winner) // MatchWinnerPlayerId — empty until the match ends
        .bool(17, false) // OpponentDisconnected
        .string(18, match_id);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// `RoundNumber` (op48 propId 4) is a fixed 3 on the wire — capture-pinned, 375/375.
pub const ROUND_NUMBER_CONST: i32 = 3;

/// The arena GOLD (soft) currency UUID — `reward.currencies[<this>]` is the per-match
/// gold the victory card animates. CONSTANT across all captured sessions (s506/503/504/
/// 486/167/127). [`docs/arena-match-end-spec.md` §3.1]
pub const ARENA_GOLD_CURRENCY_UUID: &str = "f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2";

/// `MatchEndMatchMsg` (49) — **the match-END message that drives the client's
/// victory/results CARD.** Carrier `0x36`, GMID at NetData propId 3, on the **Match**
/// net-object. Header MIRRORS op48 (`match_post_round_info`): the winner/loser char-UUID
/// quartet + the result_code at p4; op49 ADDS the per-recipient `ResultsJSON` at propId
/// 13 + the p14/p15/p16 trailer. ENet auto-fragments the ~4 KB body on ch4 (the same
/// channel as the op54 profile).
///
/// **Correction (`docs/arena-match-end-spec.md`):** op49 IS sent at match-end (the old
/// stub's "NOT sent by retail / rides 0xc2/0xc6" was WRONG — that was a misread of the
/// ENet fragment-frame header; the real carrier is `0x36` with GMID 49 at propId 3,
/// capture-proven in 6 sessions by reassembling the fragmented frame). [s506 #3523709]
///
/// Layout: `{0:Int matchObj · 1:Byte 54 Match · 2:Byte 1 Authority · 3:Byte 49 ·
/// 4:Int RoundInfos length (3) · 5..10:String RoundInfos[3] × (winner, loser) ·
/// 11:String WinnerPlayerId · 12:String LoserPlayerId · 13:String ResultsJSON ·
/// 14:Bool MatchConceded · 15:Byte DisconnectReason · 16:Int OpponentTrophyCount}`.
///
/// ## propId 16 IS load-bearing — it is the victory card's opponent-row cup count
///
/// Read off the client (`dump.cs` line ~589962): `MatchEndMatchMessage.OpponentTrophyCount`
/// (backing field `+0x58`) is the LAST property `Deserialize@0x1cea92c` stores into that
/// field — i.e. propId 16 — and `PvpVictoryMenu$$SetupOpponentInfo@0x17e90ec` reads it
/// straight onto the card's opponent row. Hardcoding 0 here is exactly why every victory
/// card showed "<opponent name> - 0" regardless of the real trophy swing. s506 sent `757`
/// to Flappety (755 cups post-match): that is her opponent Blank's own post-match trophy
/// count, not Flappety's. Callers must pass the RECIPIENT's OPPONENT's trophies AFTER this
/// match's update — `pvp_trophies`, the same number that opponent's own ResultsJSON
/// `character.pvpTrophies` carries. In a bot match that is the bot's drawn trophy count
/// (the matchmaker's "at level N / M trophies" pick), never 0.
///
/// ## propIds 5..10 are the ROUND-BY-ROUND results, not the match winner repeated
///
/// This was read off s506 — a 2-0 match — as "5/7/11 winner, 6/8/12 loser, 9/10
/// empty", and hardcoded to that shape. s506 is simply the case where the two
/// readings coincide: in a 2-0, the match winner did win both rounds.
///
/// Measured over all 99 captured op49 cards in 11 sessions, tagging each uuid as
/// the match Winner (W) or Loser (L):
///
/// ```text
///   W,L | W,L | -,-     n=72    2-0 — the only shape the old code could emit
///   L,W | W,L | W,L     n=14    the match winner LOST round 1
///   W,L | L,W | W,L     n=11    the match winner lost round 2
///   W,X | W,X | -,-     n=1     (a third uuid; not modelled here)
///   W,X | -,- | -,-     n=1
/// ```
///
/// So 25 of 99 retail cards — every 2-1 match — carry a per-round winner that
/// alternates, and we announced the match winner as having won rounds 1 and 2 and
/// round 3 as never played. propId 4 is the ARRAY LENGTH (3 in all 99 samples),
/// not the number of rounds played.
///
/// op48 already had this right (`match_post_round_info`, capture-pinned across 375
/// frames) and this message's header mirrors op48, so it takes the same array.
/// op49's ending trailer: propId 14 `MatchConceded` and propId 15 `DisconnectReason`
/// (`BGS.Game.Network.Shared.DisconnectReason`, dump.cs TypeDefIndex 12558).
///
/// Retail's client plays the `Pvp_VictoryScreen_Disconnected` card for the winner
/// when the reason is 24 `OtherPlayerTimedOut` or 25 `OtherPlayerQuit`
/// (`PvpVictoryMenu$$SetupWinner@0x17E92CC`). Across the corpus's 129 distinct op49
/// cards: 121 played-out matches send (false, 0); the 3 concessions in a round and
/// the 2 between rounds send (true, 0); the 5 departures send (false, 24) with an
/// empty `LoserPlayerId`. 25 never appears.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardEnding {
    pub match_conceded: bool,
    pub disconnect_reason: u8,
}

impl CardEnding {
    /// A match fought to its last round.
    pub const PLAYED_OUT: Self = Self { match_conceded: false, disconnect_reason: 0 };
    /// The loser pressed the exit button.
    pub const CONCEDED: Self = Self { match_conceded: true, disconnect_reason: 0 };
    /// The loser's connection went away: `DisconnectReason.OtherPlayerTimedOut`.
    pub const OPPONENT_DEPARTED: Self = Self { match_conceded: false, disconnect_reason: 24 };
}

#[allow(clippy::too_many_arguments)]
pub fn match_end_match(
    match_net_object_id: i32,
    // Cumulative per-round results, round 1 first: (winner_uuid, loser_uuid) —
    // the same array op48 carries. See the RoundInfos note above.
    round_results: &[(String, String)],
    winner_char_uuid: &str,
    loser_char_uuid: &str,
    result_code: i32,
    results_json: &str,
    // propId 16 `OpponentTrophyCount` — THIS RECIPIENT's opponent's trophies after
    // this match's update. See the propId-16 doc note above; 0 is wrong except in
    // the degenerate case where the opponent's post-match trophies really are 0.
    opponent_trophy_count: i64,
    // propIds 14 / 15 — see [`CardEnding`].
    ending: CardEnding,
) -> Vec<u8> {
    // propIds 5..10 are `RoundInfos[3]` — the per-round (winner, loser) pairs, in
    // order, with unused slots empty. Exactly op48's layout, which this message's
    // header mirrors.
    let slot = |i: usize| -> (&str, &str) {
        round_results
            .get(i)
            .map(|(w, l)| (w.as_str(), l.as_str()))
            .unwrap_or(("", ""))
    };
    let (w1, l1) = slot(0);
    let (w2, l2) = slot(1);
    let (w3, l3) = slot(2);

    let mut w = NetDataWriter::new();
    w.int(0, match_net_object_id)
        .byte(1, NetObjectType::Match as u8)
        .byte(2, NetRole::Authority as u8)
        .byte(3, GameMessageId::MatchEndMatchMsg as u8) // 49
        .int(4, result_code)
        .string(5, w1)
        .string(6, l1)
        .string(7, w2)
        .string(8, l2)
        .string(9, w3)
        .string(10, l3)
        .string(11, winner_char_uuid)
        .string(12, loser_char_uuid)
        .string(13, results_json)
        .bool(14, ending.match_conceded)
        .byte(15, ending.disconnect_reason)
        // p16 OpponentTrophyCount — this recipient's opponent's post-match trophies
        // (s506=757). Clamped into i32 range; real trophy counts never approach it.
        .int(
            16,
            opponent_trophy_count.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        );
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// The per-match reward + post-match PvP deltas for ONE recipient (the inputs to
/// [`results_json`]). The victory card animates `gold` + `character_xp`; the trophy/rank
/// deltas come from the post-match `pvp_trophies` / `challenge_rank` the client diffs
/// against its pre-match values. [`docs/arena-match-end-spec.md` §3]
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MatchEndChest {
    pub id: String,
    pub tier: u8,
    pub level: u16,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MatchEndStackableItem {
    pub item_template_id: String,
    pub count: u64,
}

#[derive(Debug, Clone)]
pub struct MatchEndReward {
    /// Gold granted this match (`reward.currencies[ARENA_GOLD_CURRENCY_UUID]`).
    pub gold: i64,
    /// XP granted this match (`reward.characterXp`).
    pub character_xp: i64,
    /// The recipient's gold WALLET balance AFTER crediting (`wallet[].balance`).
    pub wallet_gold: i64,
    /// Arena Gems granted this match (`reward.currencies[GEMS]`). An owner-approved
    /// deviation from retail (#390/#391, 2026-10-16): retail's card carried gold
    /// only, so 0 leaves the card byte-for-byte retail.
    pub gems: i64,
    /// The recipient's Gems balance AFTER crediting this match's Gems and any
    /// promotion Gems, when the match changed it. `None` keeps the retail
    /// gold-only `wallet`.
    pub wallet_gems: Option<i64>,
    /// Sigil granted this match (`reward.currencies[SIGIL]`): the December 2026
    /// Sigil-per-fight (tracker #499). 0 — every match outside that window —
    /// leaves the card exactly as it was.
    pub sigil: i64,
    /// The recipient's Sigil balance AFTER crediting, when the match paid one.
    /// `None` leaves the `wallet` array as it was.
    pub wallet_sigil: Option<i64>,
    /// Total character XP after crediting the match reward.
    pub character_experience: u64,
    /// Post-mutation inventory versions. Retail includes both even when only one
    /// side changed; the client uses them to decide whether a diff is current.
    pub backpack_version: u64,
    pub treasury_version: u64,
    /// Post-count stackables and newly-created chests in the match-end inventory
    /// change set. These are what trigger the visible promotion/chest arrivals.
    pub inventory_stackable_items: Vec<MatchEndStackableItem>,
    /// New instanced items in the backpack change set — a new arena's Blades
    /// piece(s) (#319). Retail's standard backpack `items` shape
    /// (`{id, itemTemplateId, temperingLevel, durability, ...}`), with the same ids
    /// the durable grant writes.
    pub inventory_items: Vec<blades_lib::economy::RewardItem>,
    pub inventory_chests: Vec<MatchEndChest>,
    /// The chests the MATCH itself paid — the PvP chest meter's chest(s) — as
    /// retail's `reward.chests`. Promotion chests are NOT here: they ride
    /// `rewardNewLevelArena.chests`. Every chest listed here is also in
    /// [`Self::inventory_chests`] under the same id.
    ///
    /// Capture-proven (#401): every retail card whose match completed the eight-round
    /// meter carries it here — s460 flapdroid `{"id":"4","tier":3,"level":8}` (next to
    /// promotion chests 2/3 in `rewardNewLevelArena`), s615 Flappety
    /// `{"id":"46","tier":3,"level":86}` and `{"id":"47","tier":2,"level":86}` with an
    /// empty `rewardNewLevelArena`. The card's chest-meter reward is drawn from it
    /// (`MatchParticipantEndDetails.MatchRewards.ChestRewardsList`); with the chest
    /// only in the inventory change set the meter chest landed in the treasury but
    /// never appeared on the card.
    pub reward_chests: Vec<MatchEndChest>,
    /// Instanced items the match paid, as `reward.items` — the same `reward` block
    /// shape every REST reward uses (chest `collect` answers carry `reward.items`).
    /// Each is also listed in the inventory change set's `backpack.items`. Only the
    /// owner-approved every-25th-fight weapon (#390/#391, #401) uses it; retail's
    /// match `reward` never carried items, so an empty list keeps the card retail.
    pub reward_items: Vec<blades_lib::economy::RewardItem>,
    /// The recipient's VISIBLE trophy count, post-match (`character.pvpTrophies`).
    pub pvp_trophies: i64,
    /// The matchmaking-internal trophies, post-match (`character.matchmakingPvpTrophies`).
    ///
    /// The 108 reassembled retail cards show this is the season **high-water mark**
    /// (monotone non-decreasing, `= max(pvpTrophies)`), and that it — not the live
    /// `pvpTrophies` — is what the arena ladder promotes on.
    pub matchmaking_pvp_trophies: i64,
    /// The recipient's challenge-season rank, post-match (`character.challengeSeason.rank`).
    pub challenge_rank: i64,
    /// `character.pvpChestMeter`, post-match. Counts **rounds won** (not matches)
    /// and wraps at `pvp_match_rewards.chest_meter_capacity` = 8. Capture-proven by
    /// diffing consecutive cards against `numberPvpMatchPlayed`.
    pub pvp_chest_meter: i64,
    /// `character.pvpWinningStreak`, post-match. Positive counts consecutive wins,
    /// negative consecutive losses; the sign is the card's own win/loss marker.
    pub pvp_winning_streak: i64,
    /// `character.numberPvpMatchPlayed`, post-match (pre-match + 1).
    pub number_pvp_match_played: i64,
    /// `character.highestArenaReached` — the ladder arena for the post-match
    /// high-water mark.
    pub highest_arena_reached: u64,
    /// `character.highestLevelArenaReached` — the ladder level within that arena.
    pub highest_level_arena_reached: u64,
    /// The `rewardNewLevelArena` block. `{}` on every ordinary match; populated
    /// only when this match crossed one or more ladder `required_trophy_count`
    /// thresholds. See `arena_ladder::PromotionRewards` for the three retail
    /// examples the shape is taken from.
    pub reward_new_level_arena: serde_json::Value,
}

impl Default for MatchEndReward {
    fn default() -> Self {
        MatchEndReward {
            gold: 0,
            character_xp: 0,
            wallet_gold: 0,
            gems: 0,
            wallet_gems: None,
            sigil: 0,
            wallet_sigil: None,
            character_experience: 0,
            backpack_version: 0,
            treasury_version: 0,
            inventory_stackable_items: Vec::new(),
            inventory_items: Vec::new(),
            inventory_chests: Vec::new(),
            reward_chests: Vec::new(),
            reward_items: Vec::new(),
            pvp_trophies: 0,
            matchmaking_pvp_trophies: 0,
            challenge_rank: 1,
            pvp_chest_meter: 0,
            pvp_winning_streak: 0,
            number_pvp_match_played: 0,
            highest_arena_reached: 1,
            highest_level_arena_reached: 1,
            // NOT `Value::Null` — the card's field is an empty OBJECT when there
            // was no promotion, which is what every non-promotion retail card has.
            reward_new_level_arena: serde_json::json!({}),
        }
    }
}

/// Build the op49 `ResultsJSON` (propId 13) — the victory-card payload
/// (`docs/arena-match-end-spec.md` §3). PER-RECIPIENT: `characterId`,
/// `reward.{currencies, characterXp}`, the recipient's compact post-match `character`
/// snapshot (with `pvpTrophies`/`matchmakingPvpTrophies`/`challengeSeason.rank` overlaid),
/// `inventory` (the op54 equipped snapshot), and the credited `wallet`.
///
/// `character_json` / `equipped_items_json` are the recipient's op54 PROFILE blobs (the
/// same source the transfer/profile path uses — `loadout.profile_character_json` /
/// `profile_equipped_json`); empty/unparseable falls back to a minimal `{id,name}`
/// character so a starter/bot still produces a valid card. `request_index` is the
/// player's REST request sequence (echo/idempotency; 0 is fine).
pub fn results_json(
    recipient_char_uuid: &str,
    character_json: &str,
    equipped_items_json: &str,
    reward: &MatchEndReward,
    request_index: i64,
) -> String {
    use serde_json::{Value, json};

    // Start from the recipient's op54 character record, then project it down to the
    // compact character snapshot retail puts in op49. These seven progression and
    // alternate-loadout fields belong in op54 / the REST profile, not in the result
    // card: retail s506's complete ResultsJSON is 4,002 bytes, while preserving them
    // made one real production card 41,154 bytes (pvpSeasonHistory alone was 23 KB).
    // Besides diverging from the captured shape, that made the client parse an entire
    // account history at the exact point where it should open the victory overlay.
    //
    // Keep this an explicit deny-list instead of an allow-list: the small scalar
    // character fields include card/menu state and have changed as more captured
    // behavior has been implemented.
    let mut character: Value = serde_json::from_str(character_json)
        .unwrap_or_else(|_| json!({ "id": recipient_char_uuid, "name": "" }));
    if let Some(obj) = character.as_object_mut() {
        for profile_only_field in [
            "abilities",
            "equippedAbilities",
            "completedQuests",
            "currentQuestDungeon",
            "globalShopOffers",
            "loadoutProfiles",
            "pvpSeasonHistory",
        ] {
            obj.remove(profile_only_field);
        }

        obj.insert("id".into(), json!(recipient_char_uuid));
        obj.insert("pvpTrophies".into(), json!(reward.pvp_trophies));
        obj.insert(
            "matchmakingPvpTrophies".into(),
            json!(reward.matchmaking_pvp_trophies),
        );
        // The rest of the post-match PvP block. Retail's card carries all of these
        // and the arena menu reads them straight back out of the snapshot, so
        // leaving them at their stale pre-match values made the chest meter and the
        // ladder position visibly rewind the moment the card appeared.
        obj.insert("pvpChestMeter".into(), json!(reward.pvp_chest_meter));
        obj.insert("pvpWinningStreak".into(), json!(reward.pvp_winning_streak));
        obj.insert(
            "numberPvpMatchPlayed".into(),
            json!(reward.number_pvp_match_played),
        );
        obj.insert("experience".into(), json!(reward.character_experience));
        obj.insert(
            "highestArenaReached".into(),
            json!(reward.highest_arena_reached),
        );
        obj.insert(
            "highestLevelArenaReached".into(),
            json!(reward.highest_level_arena_reached),
        );
        // challengeSeason.rank — create/overlay just the rank (the card reads it for the
        // rank delta); preserve any other season fields already present.
        let mut season = obj
            .get("challengeSeason")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let Some(s) = season.as_object_mut() {
            s.insert("rank".into(), json!(reward.challenge_rank));
        } else {
            season = json!({ "rank": reward.challenge_rank });
        }
        obj.insert("challengeSeason".into(), season);
    }

    // The inventory snapshot (the op54 equipped-items blob the menu re-syncs from).
    let loadout: Value =
        serde_json::from_str::<Value>(equipped_items_json).unwrap_or_else(|_| json!({}));
    let mut inventory = serde_json::Map::new();
    inventory.insert("backpackVersion".into(), json!(reward.backpack_version));
    inventory.insert("treasuryVersion".into(), json!(reward.treasury_version));
    inventory.insert("loadout".into(), loadout);
    let mut backpack = serde_json::Map::new();
    // The #401 card weapon first, then any promotion items shown on the card
    // (#319, behind ARENA_PROMOTION_ITEMS_ON_CARD) — one `items` list.
    let backpack_items = reward
        .reward_items
        .iter()
        .chain(reward.inventory_items.iter())
        .collect::<Vec<_>>();
    if !backpack_items.is_empty() {
        backpack.insert("items".into(), json!(backpack_items));
    }
    if !reward.inventory_stackable_items.is_empty() {
        backpack.insert(
            "stackableItems".into(),
            json!(reward.inventory_stackable_items),
        );
    }
    if !backpack.is_empty() {
        inventory.insert("backpack".into(), Value::Object(backpack));
    }
    if !reward.inventory_chests.is_empty() {
        inventory.insert(
            "treasury".into(),
            json!({ "chests": reward.inventory_chests }),
        );
    }

    // Arena Gems (#390/#391) ride the same `currencies` map and `wallet` array
    // every other reward block uses — the shape a global-gift claim answers with.
    let gems_currency = blades_lib::economy::GEMS.to_string();
    let mut currencies = serde_json::Map::new();
    currencies.insert(ARENA_GOLD_CURRENCY_UUID.into(), json!(reward.gold));
    if reward.gems > 0 {
        currencies.insert(gems_currency.clone(), json!(reward.gems));
    }
    let mut wallet =
        vec![json!({ "currencyId": ARENA_GOLD_CURRENCY_UUID, "balance": reward.wallet_gold })];
    if let Some(balance) = reward.wallet_gems {
        wallet.push(json!({ "currencyId": gems_currency, "balance": balance }));
    }
    // The December Sigil-per-fight (tracker #499), in the same two places.
    let sigil_currency = blades_lib::economy::SIGIL.to_string();
    if reward.sigil > 0 {
        currencies.insert(sigil_currency.clone(), json!(reward.sigil));
    }
    if let Some(balance) = reward.wallet_sigil {
        wallet.push(json!({ "currencyId": sigil_currency, "balance": balance }));
    }

    // Retail's match `reward`: currencies, the meter chest(s) when the meter
    // filled, and XP. `items` only for the owner-approved weapon gift.
    let mut match_reward = serde_json::Map::new();
    match_reward.insert("currencies".into(), Value::Object(currencies));
    if !reward.reward_chests.is_empty() {
        match_reward.insert("chests".into(), json!(reward.reward_chests));
    }
    if !reward.reward_items.is_empty() {
        match_reward.insert("items".into(), json!(reward.reward_items));
    }
    match_reward.insert("characterXp".into(), json!(reward.character_xp));

    json!({
        "characterId": recipient_char_uuid,
        "character": character,
        "reward": Value::Object(match_reward),
        "rewardNewLevelArena": reward.reward_new_level_arena,
        "currentRequestIndex": request_index,
        "inventory": Value::Object(inventory),
        "wallet": wallet,
    })
    .to_string()
}
/// **`PlayerChargingStateChange` (45) now lives in [`super::messages_state`].**
///
/// Removed rather than deprecated, for the same reason as the gmid-41 builder: it
/// wrote propId 7 as a `String` where the client reads a ByteArray, props 4/5 as
/// `Long` where retail sends `ULong`, and pinned propId 8 to 0.0 instead of the real
/// time spent in the previous state. Keeping it would keep a trap.
///
/// It was also only ever called from the carrier-`0x2e` op46 branch, and carrier
/// `0x2e` appears **zero** times in prod sessions 503/615/616 — so in practice the
/// server sent no charge frames at all. That, not the delivery path, is why an
/// opponent's swing had no visible wind-up.
///
/// See [`super::messages_state::player_charging_state_change`].

/// Constants retail put in every captured `PlayerBlockingStateChange` (41). Copied,
/// not derived: 400/400 decoded frames carry these exact values. See
/// [`player_blocking_state_change`].
const BLOCK_STATE_P4_P5: i64 = 4_611_686_014_132_420_712;
const BLOCK_STATE_P7: &str = "0300001c0001";
const BLOCK_STATE_P8: f32 = 2.500_160_7;

/// The s2c relay of a client's `PlayEmote` (72) — sent back as `PlayEmote` (72).
///
/// CAPTURE-PINNED 2026-07-30, and it corrects what was here before. The server does
/// NOT answer with `PlayerEmoteStateChange` (73): across 264,302 decoded retail
/// frames, gmid 73 appears ZERO times, while gmid 72 appears 1,230 times c2s and
/// 2,014 times s2c over 45 sessions. Retail echoes the SAME message id back, and
/// the s2c frame is shape-identical to the c2s one — every one of them 62 bytes
/// with the single prop set {0,1,2,3,4}:
///
///   marker 0xBE · carrier 0x36 · {0:Int emoterObj · 1:Byte 56 Avatar
///                                 · 2:Byte 3 Autonomous · 3:Byte 72 PlayEmote
///                                 · 4:String emoteId}
///
/// `emoteId` is a 36-char UUID (e.g. "a654c0e8-bef2-4d9e-8384-642a68eba019"), not a
/// symbolic name. There is NO ActorStateType/stateId property, and the string sits
/// at propId 4 — the previous shape put a stateId at 4 and the string at 5, under a
/// gmid the client never receives from retail, which is why pressing an emote
/// animated nothing for either player.
///
/// Note prop2 is Autonomous (3), not Authority (1): every captured s2c relay uses 3.
///
/// The old comment claimed the raw c2s PlayEmote frame was "not byte-decodable from
/// the retained ENet-framed captures". It is — the NetData frame begins at offset 10,
/// after the ENet header; parsing from there decodes cleanly.
///
/// Relayed to the emoter (so its own animation plays — the server is authoritative
/// over actor state) AND to the opponent (so it shows on the other screen).
/// `dump.cs:588944` (`PlayEmoteMessage`, single `string _emoteId`).
pub fn play_emote_relay(emoting_avatar_net_object_id: i32, emote_id: &str) -> Vec<u8> {
    let mut w = NetDataWriter::new();
    w.int(0, emoting_avatar_net_object_id)
        .byte(1, NetObjectType::Avatar as u8) // 56
        .byte(2, NetRole::Autonomous as u8) // 3 — NOT Authority; see below
        .byte(3, GameMessageId::PlayEmote as u8) // 72 — the SAME id the client sent
        .string(4, emote_id);
    frame(MSGTYPE_USERMESSAGE, w.finish())
}

/// **`PlayerBlockingStateChange` (41) now lives in [`super::messages_state`].**
///
/// The builder that used to sit here is gone rather than deprecated, because keeping it
/// would keep a trap: it wrote propId 7 as a `String` where the client reads a
/// ByteArray, propIds 4/5 as `Long` where retail sends `ULong`, and it froze props
/// 4/5/7/8 to one round's captured constants — including a stats sequence id that is
/// really a live per-round counter.
///
/// It also took a `blocking: bool` for propId 10 on the belief that `false` lowers the
/// guard. The dump names that field `OptimalBlockAllowed` (dump.cs:597108), and the
/// captures agree it is not an on/off switch: all 248 decoded gmid-41 frames carry
/// propId 6 = Blocking, and a guard comes DOWN via a gmid 39 carrying stateId 0 (Idle).
/// Sending `41 { p10: false }` to lower a shield would have told the client "this block
/// cannot be an optimal block" and left it guarding.
///
/// See [`super::messages_state::player_blocking_state_change`].

/// Read the `emoteId` string a client's `PlayEmote` (72) carries. `PlayEmoteMessage`
/// (`dump.cs:588944`) has a single `string _emoteId`; on the wire that is the first
/// string property of the carrier-0x36 body. We don't know the exact propId the
/// client serializes it at across the NetObjectInfo header, so scan for the FIRST
/// string-typed property after propId 3 (the GameMessageId) and return it. `None`
/// if the frame isn't a `PlayEmote` or carries no string. (Best-effort decode of an
/// un-capture-pinned c2s frame; the relay degrades to an empty emoteId if absent.)
pub fn play_emote_id(user_data: &[u8]) -> Option<String> {
    if user_message_gmid(user_data) != Some(GameMessageId::PlayEmote as u8) {
        return None;
    }
    let nd = arena_proto::parse_netdata(user_data.get(2..)?);
    // CAPTURE-PINNED: the emoteId is a String at propId 4 (a 36-char UUID). All
    // 1,230 captured c2s PlayEmote frames carry exactly the prop set {0,1,2,3,4}.
    if let Some(s) = nd.string(4) {
        return Some(s.to_string());
    }
    // Fall back to the first string above the GameMessageId, then to empty — a
    // PlayEmote we can't fully decode should still relay rather than vanish.
    let mut keys: Vec<&u8> = nd.props.keys().filter(|k| **k > 3).collect();
    keys.sort();
    for k in keys {
        if let Some(s) = nd.string(*k) {
            return Some(s.to_string());
        }
    }
    Some(String::new())
}

/// True iff a carrier-0x36 c2s frame is the client's `PlayEmote` (72).
pub fn is_play_emote(user_data: &[u8]) -> bool {
    user_message_gmid(user_data) == Some(GameMessageId::PlayEmote as u8)
}

/// True iff a carrier-0x36 c2s frame is a `PlayerBlockingStateChange` (41) — the
/// client raising/lowering its guard. `dump.cs:590637`
/// (`PlayerBlockingStateChangeMessage : PlayerStateChangeMessage`). The server reads
/// it to put the fighter into / out of the Blocking actor-state (so incoming hits
/// are reduced — see `damage::block_outcome`); it is NOT a swing.
pub fn is_player_blocking_state_change(user_data: &[u8]) -> bool {
    user_message_gmid(user_data) == Some(GameMessageId::PlayerBlockingStateChange as u8)
}

/// Read the `ActiveSide` (guard side) a `PlayerBlockingStateChange` (41) carries, if
/// present — the `PlayerStateChange` family puts a small side/param byte after the
/// GameMessageId. Returns the first byte-typed property > 3 (the block side). `None`
/// when absent → caller defaults to a generic (Middle) guard.
pub fn blocking_active_side(user_data: &[u8]) -> Option<ActiveSide> {
    if user_message_gmid(user_data) != Some(GameMessageId::PlayerBlockingStateChange as u8) {
        return None;
    }
    active_side_of_state_change(user_data)
}

/// Read `ActiveSide` from any member of the PlayerStateChange family — propId **9**.
///
/// CAPTURE-PINNED 2026-07-30. The family (39, 41, 43, 44, 45, 52) shares one frame:
///
/// ```text
///   {0:Int actorObj · 1:Byte 56 Avatar · 2:Byte 1 Authority · 3:Byte gmid
///    · 4,5:Long packed stats · 6:Byte ActorStateType · 7:ByteArray stateHistory
///    · 8:Single timeInState · 9:Byte ActiveSide}   (+ per-message tail at 10)
/// ```
///
/// propId 6 is the STATE ID and is constant per message type — Blocking=1,
/// Charging=2, Recovery=16, FollowThrough=17, AutoAttack=19 — while gmid 39, the
/// generic member, varies it (0/5/13/27/28; 13=Paralyzed, 28=Emote). propId 9 is
/// the side: constant **1 (Middle)** across all 6,643 captured op41 blocks, and
/// {2,3} = Left/Right across the swing family (43/44/45/52). Only 1/2/3 ever
/// appear, which is exactly `ActiveSide` minus `None`.
///
/// THE BUG THIS REPLACES: the previous reader took "the first int-typed property
/// above 3", which is **propId 4 — a packed-stats u64**. That never matches 1/2/3,
/// so it fell through to `ActiveSide::None` for EVERY block ever received. Block
/// side was therefore never actually decoded.
/// CAVEAT on direction: the pinned shape above is the SERVER's broadcast — all
/// 6,643 captured op41 frames are s2c and retail shows **zero** c2s op41 (the
/// client signals a guard some other way, most likely gmid 46
/// `PlayerCombatInputActivate`, 17,817 c2s frames). So propId 9 is authoritative
/// for s2c, and unverified for anything inbound. Hence: prefer propId 9, and for a
/// frame that lacks it fall back to a scan — but one that SKIPS propIds 4 and 5,
/// the packed-stat words whose accidental capture was the original bug.
pub fn active_side_of_state_change(user_data: &[u8]) -> Option<ActiveSide> {
    let nd = arena_proto::parse_netdata(user_data.get(2..)?);
    let to_side = |v: i64| match v {
        1 => Some(ActiveSide::Middle),
        2 => Some(ActiveSide::Left),
        3 => Some(ActiveSide::Right),
        _ => None,
    };
    if let Some(side) = nd.int(9).and_then(to_side) {
        return Some(side);
    }
    // Fallback for un-pinned (inbound / short) shapes: the first property above 3
    // whose value is actually in range. An ActiveSide is only ever 1..=3, so the
    // packed-stat u64s at 4/5 are excluded BY VALUE and the scan simply continues.
    // The original bug was not that it looked at propId 4 — it was that it
    // *returned* `_ => None` on the first non-matching value instead of skipping it.
    let mut keys: Vec<u8> = nd.props.keys().copied().filter(|k| *k > 3).collect();
    keys.sort_unstable();
    keys.into_iter().find_map(|k| nd.int(k).and_then(to_side))
}

/// The `ActorStateType` a PlayerStateChange-family frame carries (propId 6).
pub fn state_change_actor_state(user_data: &[u8]) -> Option<i64> {
    arena_proto::parse_netdata(user_data.get(2..)?).int(6)
}

/// `PerformExecuteAbility` (38) — the s2c echo of a `RequestExecuteAbility` (37).
/// Byte-identical to the request except the s2c marker (`0xBE`), NetRole=Authority,
/// and gameMessageId=38 (`arena-combat-reference.md` §op37/38). Built by patching
/// the client's OWN request bytes, so it faithfully mirrors whatever NetObjectInfo
/// framing the client sent. `role_offset` is located structurally by
/// [`super::input::parse_execute_ability`].
pub fn perform_execute_ability(request_user_data: &[u8], role_offset: usize) -> Vec<u8> {
    let mut echo = request_user_data.to_vec();
    if let Some(b) = echo.first_mut() {
        *b = MARKER_S2C;
    }
    if role_offset + 1 < echo.len() {
        echo[role_offset] = NetRole::Authority as u8;
        echo[role_offset + 1] = GameMessageId::PerformExecuteAbility as u8;
    }
    echo
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Byte-for-byte vs session-293 frame 1955434 (s2c BackendMatchCreated):
    /// user_data = `BE 36 04 1F 7077 0A B4010000 39 00 4F 1300 "BackendMatchCreated"`.
    #[test]
    fn flow_state_matches_capture() {
        let got = flow_state(436, FlowState::BackendMatchCreated).unwrap();
        let mut want = vec![
            0xBE, 0x36, // marker + UserMessage carrier
            0x04, 0x1F, // maxPropId=4, bitmap {0,1,2,3,4}
            0x70, 0x77, 0x0A, // type nibbles [Int,Byte,Byte,Byte,String]
            0xB4, 0x01, 0x00, 0x00, // prop0 Int = 436 (flow controller)
            0x39, // prop1 Byte = 57 (Control)
            0x00, // prop2 Byte = 0 (NetRole::None)
            0x4F, // prop3 Byte = 0x4F (stateName selector, s2c)
            0x13, 0x00, // prop4 String len = 19
        ];
        want.extend_from_slice(b"BackendMatchCreated");
        assert_eq!(got, want);
    }

    /// Vs the real retail **Control** net-object SPAWN — prod `arena_udp_frames`
    /// #954698 (session 127, s2c, 39 B plaintext, obj 560). Strip the 10-byte ENet
    /// header and retail's frame is exactly these 29 bytes.
    ///
    /// **This is deliberately NOT byte-identical to retail any more.** Three bools
    /// differ — prop4 `LagCompensation`, prop8 `InputManager`, prop9 `StatePrediction`
    /// — which retail sent `true` and we send `false`. Every other byte, including the
    /// frame shape, the propId bitmap, the type nibbles and prop6
    /// `InstantShieldBlock = true`, still matches the capture exactly, which is what
    /// this test is really guarding.
    ///
    /// **Do not "fix" these three back to the captured `0x01`.** Doing so is what
    /// tracker #35 was: those props advertise *server* capabilities this fork does not
    /// implement, the client believes the claim, and manual swing/block/shield stop
    /// working while abilities keep working. Byte-fidelity with retail is the right
    /// default for wire *shape*; it is wrong for a prop that describes the sender.
    /// See the `CONTROL_*` constants for the per-prop reasoning.
    ///
    /// All 38 Control spawns in the corpus share one value tuple; #4413504 (session
    /// 616, obj 725, 27 days later) is asserted below to be the same frame with only
    /// the id changed — that invariant survives this deviation, since we deviate
    /// identically on every spawn.
    #[test]
    fn spawn_control_matches_s127_capture() {
        let got = spawn_control(560);
        let want = [
            0xBE, 0x32, // marker + SPAWN carrier (50)
            0x0C, // maxPropId = 12
            0xF7, 0x1F, // bitmap {0,1,2,4,5,6,7,8,9,10,11,12} — propId 3 ABSENT
            // type nibbles: [Int,Byte,Byte,Bool,Float,Bool,Bool,Bool,Bool,Bool,Bool,Bool]
            0x70, 0x67, 0x65, 0x66, 0x66, 0x66, //
            0x30, 0x02, 0x00, 0x00, // prop0  Int   = 560 (the Control / flow-controller id)
            0x39, // prop1  Byte  = 57 (NetObjectType::Control)
            0x03, // prop2  Byte  = 3  (NetRole::Autonomous)
            0x00, // prop4  Bool  = false LagCompensation  <- retail 0x01, see #35
            0x0A, 0xD7, 0x23, 0x3D, // prop5  Float = 0.04  ServerHitTime
            0x01, // prop6  Bool  = true  InstantShieldBlock (matches retail)
            0x00, // prop7  Bool  = false CombatDebugInfo    (matches retail)
            0x00, // prop8  Bool  = false InputManager       <- retail 0x01, see #35
            0x00, // prop9  Bool  = false StatePrediction    <- retail 0x01, see #35
            0x00, // prop10 Bool  = false PauseInroundTime
            0x00, // prop11 Bool  = false PauseLoadoutTime
            0x00, // prop12 Bool  = false PauseOpponentShowcaseTime
        ];
        assert_eq!(got, want);
    }

    /// The same builder must reproduce a *different* captured session — #4413504
    /// (session 616, obj 725 = 0x2D5). Only the propId0 id differs from s127, which is
    /// the whole claim: the Control settings block is constant across sessions.
    ///
    /// Like the s127 test above, this expectation carries the **intentional** tracker
    /// #35 deviation: prop4 / prop8 / prop9 are `00` here where retail's capture had
    /// `01`. The hex below was recomputed from the capture bytes by flipping exactly
    /// those three offsets (17, 24, 25 of the 29-byte frame) — not hand-edited nibble
    /// by nibble — and the surrounding bytes are unchanged from the capture.
    /// Reverting them to `01` re-breaks manual combat; see `CONTROL_INPUT_MANAGER`.
    #[test]
    fn spawn_control_matches_s616_capture() {
        let got = spawn_control(725);
        let want: Vec<u8> = hex_bytes("BE320CF71F706765666666D50200003903000AD7233D01000000000000");
        assert_eq!(got, want);
    }

    /// **Tracker #35 — do not flip these back without building the feature.**
    ///
    /// PR #34 shipped the retail Control spawn with retail's byte-exact prop tuple,
    /// which told the client `InputManager = true` and `StatePrediction = true`. Live
    /// report from the owner: *"No shield. Cannot block or swing manually. Spells and
    /// skills are not showing active but still work."*
    ///
    /// The split is the diagnosis. Manual swing / block / shield are routed through
    /// the client's server-input + prediction path; abilities and spells activate by a
    /// different route. Claiming the two capabilities sends manual input into a server
    /// path this fork never implemented, so only the manual half dies.
    ///
    /// `LagCompensation` is pinned for the same reason: it advertises server-side hit
    /// rewind, and this fork has no position history — `gamedata::SERVER_HIT_TIME` is
    /// declared and never read.
    ///
    /// These constants may become `true` only in the same change that implements the
    /// capability they advertise. Until then a byte-fidelity argument is not a reason
    /// to change them: a capability flag describes the sender, and we are not retail.
    #[test]
    fn control_capability_props_are_not_claimed() {
        assert!(
            !CONTROL_INPUT_MANAGER,
            "tracker #35: no server-side input manager exists, so claiming one \
             disables the client's manual swing/block/shield path"
        );
        assert!(
            !CONTROL_STATE_PREDICTION,
            "tracker #35: no server-side state reconciliation exists, so claiming \
             prediction leaves the client waiting on a confirmation we never send"
        );
        assert!(
            !CONTROL_LAG_COMPENSATION,
            "tracker #35: no hit rewind / position history exists on this server"
        );
        // The counterpart: InstantShieldBlock is a client *behaviour* flag backed by
        // PvpDefaultSettings.INSTANT_SHIELD_BLOCK = True, not a server-capability
        // claim. It is the setting PR #34 actually wanted and it stays on.
        assert!(
            CONTROL_INSTANT_SHIELD_BLOCK,
            "InstantShieldBlock is a client behaviour flag and must stay true"
        );
    }

    /// Decode the built frame back through `parse_netdata` and assert each value
    /// against the *source of truth* rather than the byte pattern: the propIds are
    /// `ControlPropIds` (`dump.cs:588076-88`), `InstantShieldBlock` matches
    /// `PvpDefaultSettings.INSTANT_SHIELD_BLOCK = True` (`dump.cs:427017`).
    ///
    /// The three server-capability props (`LagCompensation`, `InputManager`,
    /// `StatePrediction`) are asserted `false` on purpose — tracker #35. `dump.cs`
    /// tells us the propId and the type; it does not oblige us to claim a capability
    /// we have not built. `PvpDefaultSettings` carries no entry for any of the three,
    /// so `false` is also the client's own fallback.
    #[test]
    fn spawn_control_props_match_dump_cs() {
        let f = spawn_control(560);
        assert_eq!(f[1], MSGTYPE_SPAWN, "carrier must be op50 SPAWN 0x32");
        let nd = arena_proto::parse_netdata(&f[2..]);
        assert!(
            nd.ok && nd.consumed == f.len() - 2,
            "frame parses and consumes exactly"
        );
        assert_eq!(nd.int(1), Some(57), "prop1 = NetObjectType::Control");
        assert_eq!(nd.int(2), Some(3), "prop2 = NetRole::Autonomous");
        assert_eq!(nd.int(0), Some(560), "prop0 = the Control net-object id");
        assert!(
            nd.get(3).is_none(),
            "propId 3 is not a ControlPropId and must stay absent"
        );

        use control_prop as p;
        for (prop, want) in [
            // false, NOT retail's true: no rewind on this server (tracker #35).
            (p::LAG_COMPENSATION, false),
            (p::INSTANT_SHIELD_BLOCK, true), // PvpDefaultSettings.INSTANT_SHIELD_BLOCK
            (p::COMBAT_DEBUG_INFO, false),
            // false, NOT retail's true: no server-side input manager (tracker #35).
            (p::INPUT_MANAGER, false),
            // false, NOT retail's true: no state reconciliation (tracker #35).
            (p::STATE_PREDICTION, false),
            (p::PAUSE_INROUND_TIME, false),
            (p::PAUSE_LOADOUT_TIME, false),
            (p::PAUSE_OPPONENT_SHOWCASE_TIME, false),
        ] {
            assert_eq!(
                nd.int(prop),
                Some(i64::from(want)),
                "Control propId {prop} (bool) must be {want}"
            );
        }
        // ServerHitTime is the only non-bool setting: 0.04 s, capture-sourced.
        assert_eq!(
            nd.get(p::SERVER_HIT_TIME),
            Some(&arena_proto::NetDataValue::Float(0.04)),
            "Control propId {} = ServerHitTime 0.04 s",
            p::SERVER_HIT_TIME
        );
    }

    /// `BaseStaggerDuration` has **no** Control propId and is not replicated by any
    /// other net object either. This test pins that negative result so a future agent
    /// does not "helpfully" invent an id: writing a wrong propId would overwrite a
    /// live client setting. The only wire path retail defines is `SetServerCheat`
    /// (GameMessageId 30) with cheatId `"base_stagger_duration"`, which occurs zero
    /// times in the capture corpus.
    #[test]
    fn base_stagger_duration_is_not_a_control_prop() {
        use control_prop as p;
        let ids = [
            p::LAG_COMPENSATION,
            p::SERVER_HIT_TIME,
            p::INSTANT_SHIELD_BLOCK,
            p::COMBAT_DEBUG_INFO,
            p::INPUT_MANAGER,
            p::STATE_PREDICTION,
            p::PAUSE_INROUND_TIME,
            p::PAUSE_LOADOUT_TIME,
            p::PAUSE_OPPONENT_SHOWCASE_TIME,
        ];
        assert_eq!(
            ids,
            [4, 5, 6, 7, 8, 9, 10, 11, 12],
            "ControlPropIds dump.cs:588076"
        );
        let f = spawn_control(1);
        let nd = arena_proto::parse_netdata(&f[2..]);
        // 2.5 s never appears as a value: the server keeps BASE_STAGGER_DURATION_SECS
        // authoritative and tells the client nothing about it, exactly like retail.
        for prop in 0..=12u8 {
            if let Some(arena_proto::NetDataValue::Float(v)) = nd.get(prop) {
                assert_ne!(
                    *v,
                    super::super::state::BASE_STAGGER_DURATION_SECS,
                    "no Control prop may carry BASE_STAGGER_DURATION (propId {prop})"
                );
            }
        }
        assert_eq!(
            super::super::state::BASE_STAGGER_DURATION_SECS,
            2.5,
            "server-side stagger stays 2.5 s (PvpDefaultSettings.BASE_STAGGER_DURATION)"
        );
    }

    /// Byte-for-byte vs s486 round-start op58 (after `BE 3A`): two Longs
    /// (.NET DateTime.Ticks) at propIds 0/1 — `01 03 33` then the two LE i64s.
    #[test]
    fn clock_matches_s486_capture() {
        let got = clock(0x08DE_CB13_D7F6_FE1C, 0x08DE_CB13_D807_9C22);
        let want = [
            0xBE, 0x3A, // marker + clock carrier (58)
            0x01, 0x03, 0x33, // maxPropId=1, bitmap {0,1}, type nibbles [Long,Long]
            0x1C, 0xFE, 0xF6, 0xD7, 0x13, 0xCB, 0xDE, 0x08, // prop0 Long (server clock)
            0x22, 0x9C, 0x07, 0xD8, 0x13, 0xCB, 0xDE, 0x08, // prop1 Long (match-start ref)
        ];
        assert_eq!(got, want);
    }

    /// Byte-for-byte vs s506 #3522332 — the type-54 **Match** net-object SPAWN (after
    /// `BE 32`): obj 123, role 2 (Simulated), p3 Int 21, p4 Byte 1 (PlayerCount),
    /// **p5 Byte 3 (MatchState::WaitingForPlayers)**, p6 Float 20.0 (timeout), p7
    /// Byte 0 (round), p8 Byte 3 (maxRounds), p9 String gameSessionId. This is the
    /// object whose propId5 the client reads to bind its players — the gate the old
    /// per-fighter "ability" spawn broke by hard-coding p5 = 5.
    #[test]
    fn spawn_match_matches_s506() {
        let got = spawn_match(
            123,
            1,
            MatchState::WaitingForPlayers,
            20.0,
            0,
            "5b764e61-8851-4703-8fea-3d8e589ed24f",
        );
        let mut want = vec![
            0xBE, 0x32, // marker + SPAWN carrier (op50)
            0x09, 0xFF, 0x03, // maxPropId 9, bitmap {0..9}
            0x70, 0x07, 0x77, 0x75,
            0xA7, // type nibbles [Int,Byte,Byte,Int,Byte,Byte,Float,Byte,Byte,String]
            0x7B, 0x00, 0x00, 0x00, // p0 Int = 123 (Match obj)
            0x36, // p1 Byte = 54 (Match)
            0x02, // p2 Byte = 2 (Simulated)
            0x15, 0x00, 0x00, 0x00, // p3 Int = 21
            0x01, // p4 Byte = 1 (PlayerCount)
            0x03, // p5 Byte = 3 (MatchState::WaitingForPlayers)
            0x00, 0x00, 0xA0, 0x41, // p6 Float = 20.0 (timeout)
            0x00, // p7 Byte = 0 (round)
            0x03, // p8 Byte = 3 (maxRounds)
            0x24, 0x00, // p9 String len = 36
        ];
        want.extend_from_slice(b"5b764e61-8851-4703-8fea-3d8e589ed24f");
        assert_eq!(
            got, want,
            "Match spawn must byte-match s506 obj 123 (p5=WaitingForPlayers)"
        );
    }

    /// Byte-for-byte vs s506 #3522339 — the Match net-object **property UPDATE** (op55,
    /// after `BE 35`) that advances `MatchState` to InitialPlayerSetup(4): obj 123,
    /// role 1 (Authority), p5 Byte 4, p6 Float 30.0 (timeout). Same NetData shape as
    /// the spawn; only the carrier (0x35), role, p5 and p6 differ.
    #[test]
    fn update_match_matches_s506() {
        let got = update_match(
            123,
            2,
            MatchState::InitialPlayerSetup,
            30.0,
            0,
            "5b764e61-8851-4703-8fea-3d8e589ed24f",
        );
        let mut want = vec![
            0xBE, 0x35, // marker + net-object UPDATE carrier (op55)
            0x09, 0xFF, 0x03, // maxPropId 9, bitmap {0..9}
            0x70, 0x07, 0x77, 0x75, 0xA7, // type nibbles
            0x7B, 0x00, 0x00, 0x00, // p0 Int = 123
            0x36, // p1 Byte = 54 (Match)
            0x01, // p2 Byte = 1 (Authority — updates flip to Authority)
            0x15, 0x00, 0x00, 0x00, // p3 Int = 21
            0x02, // p4 Byte = 2 (PlayerCount)
            0x04, // p5 Byte = 4 (MatchState::InitialPlayerSetup)
            0x00, 0x00, 0xF0, 0x41, // p6 Float = 30.0 (timeout)
            0x00, // p7 Byte = 0
            0x03, // p8 Byte = 3
            0x24, 0x00, // p9 String len = 36
        ];
        want.extend_from_slice(b"5b764e61-8851-4703-8fea-3d8e589ed24f");
        assert_eq!(
            got, want,
            "Match update must byte-match s506 obj 123 (p5=InitialPlayerSetup)"
        );
    }

    /// Byte-for-byte vs s506 #3522332 (s2c op21 PlayerWelcome, player B): the
    /// viewer's own Player obj 120, role Authority, gmid 21, p4=21.
    #[test]
    fn player_welcome_matches_s506() {
        let got = player_welcome(120, 21);
        let want = [
            0xBE, 0x36, // marker + UserMessage carrier
            0x04, 0x1F, // maxPropId=4, bitmap {0,1,2,3,4}
            0x70, 0x77, 0x07, // type nibbles [Int,Byte,Byte,Byte,Byte]
            0x78, 0x00, 0x00, 0x00, // p0 Int = 120 (player obj)
            0x37, // p1 Byte = 55 (Player)
            0x01, // p2 Byte = 1 (Authority)
            0x15, // p3 Byte = 21 (PlayerWelcome gmid)
            0x15, // p4 Byte = 21 (param)
        ];
        assert_eq!(got, want);
        // Player A's variant (obj 116, p4=20) — same shape, different values.
        let got_a = player_welcome(116, 20);
        assert_eq!(&got_a[7..11], &[0x74, 0x00, 0x00, 0x00], "p0 = 116");
        assert_eq!(got_a[14], 0x14, "p4 = 20");
    }

    /// Byte-for-byte vs s486 round-start op54-small (after `BE 36`).
    #[test]
    fn stat_update_matches_s486() {
        let got = stat_update(88);
        let want = [
            0xBE, 0x36, // marker + UserMessage carrier
            0x05, 0x3F, // maxPropId 5, bitmap {0..5}
            0x70, 0x77, 0x22, // types [Int,Byte,Byte,Byte,ULong,ULong]
            0x58, 0x00, 0x00, 0x00, // p0 Int = 88
            0x38, 0x01, 0x41, // p1 Byte 56, p2 Byte 1, p3 Byte 65
            0x01, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x3F, // p4 ULong full stats
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // p5 ULong 1
        ];
        assert_eq!(got, want);
    }

    /// The retail ENet channel map, locked to s506. A carrier-0x36 user-message
    /// with a small NetData body carrying propId3 = the GameMessageId; assert each
    /// GMID routes to the channel s506 used.
    /// #568 timing log: the profile and the avatar spawn are recognised (with the
    /// profile's HideHelmet flag), and nothing else is.
    #[test]
    fn timing_frame_classifies_profile_and_avatar_spawn_only() {
        assert_eq!(
            timing_frame(&player_profile(7, "{}", "{}", true)),
            Some(TimingFrame::Profile {
                player_obj: 7,
                hide_helmet: Some(true)
            })
        );
        assert_eq!(
            timing_frame(&player_profile(9, "{}", "{}", false)),
            Some(TimingFrame::Profile {
                player_obj: 9,
                hide_helmet: Some(false)
            })
        );
        assert_eq!(
            timing_frame(&spawn_avatar(116, NetRole::Simulated, "x")),
            Some(TimingFrame::AvatarSpawn {
                avatar_obj: 116,
                role: NetRole::Simulated as u8
            })
        );
        assert_eq!(timing_frame(&stat_update(88)), None);
        assert_eq!(timing_frame(&player_welcome(120, 21)), None);
        assert_eq!(timing_frame(&[]), None);
        assert_eq!(timing_frame(&[0xBE]), None);
    }

    /// #568: op20 HideHelmet is read from both the carrier-0x36 and the flat shape,
    /// only from a genuine Bool at propId 20, and never from other frames.
    #[test]
    fn player_info_hide_helmet_reads_both_shapes_and_only_a_bool() {
        let op20 = |carrier: u8, p20: Option<bool>, p20_as_int: bool| {
            let mut w = NetDataWriter::new();
            w.int(0, 115)
                .byte(1, 57)
                .byte(2, 3)
                .byte(3, 20)
                .string(4, "Bob");
            match (p20, p20_as_int) {
                (Some(b), false) => {
                    w.bool(20, b);
                }
                (Some(b), true) => {
                    w.int(20, i32::from(b));
                }
                (None, _) => {}
            }
            frame(carrier, w.finish())
        };
        assert_eq!(
            player_info_hide_helmet(&op20(MSGTYPE_USERMESSAGE, Some(true), false)),
            Some(true)
        );
        assert_eq!(
            player_info_hide_helmet(&op20(20, Some(true), false)),
            Some(true),
            "flat shape"
        );
        assert_eq!(
            player_info_hide_helmet(&op20(20, Some(false), false)),
            Some(false)
        );
        assert_eq!(
            player_info_hide_helmet(&op20(20, None, false)),
            None,
            "no p20"
        );
        assert_eq!(
            player_info_hide_helmet(&op20(20, Some(true), true)),
            None,
            "p20 not a Bool"
        );
        assert_eq!(player_info_hide_helmet(&stat_update(88)), None);
        assert_eq!(player_info_hide_helmet(&[]), None);
        assert!(is_player_info(&op20(20, None, false)));
        assert!(!is_player_info(&stat_update(88)));
    }

    #[test]
    fn retail_channel_matches_s506_map() {
        // Helper: build a carrier-0x36 frame whose propId3 (Byte) = `gmid`.
        let user_msg = |gmid: u8| -> Vec<u8> {
            let mut w = NetDataWriter::new();
            w.int(0, 1).byte(1, 55).byte(2, 1).byte(3, gmid);
            frame(MSGTYPE_USERMESSAGE, w.finish())
        };

        // ch4: the big OpponentLoadout profile (GMID 35) + MatchEnd (GMID 49).
        assert_eq!(retail_channel(&user_msg(35)), 4, "OpponentLoadout → ch4");
        assert_eq!(retail_channel(&user_msg(49)), 4, "MatchEndMatchMsg → ch4");
        // The real profile builder (large, fragmented) must also land on ch4.
        assert_eq!(retail_channel(&player_profile(7, "{}", "{}", false)), 4);

        // ch1: the per-player stat words.
        assert_eq!(retail_channel(&user_msg(65)), 1, "PlayerStatsUpdate → ch1");
        assert_eq!(
            retail_channel(&stat_update(88)),
            1,
            "stat_update (GMID 65) → ch1"
        );
        assert_eq!(
            retail_channel(&user_msg(75)),
            1,
            "PlayerDestroyedStatUpdate → ch1"
        );

        // ch6: combat input (c2s in retail; mapped for symmetry).
        assert_eq!(retail_channel(&user_msg(46)), 6);
        assert_eq!(retail_channel(&user_msg(47)), 6);

        // ch0: every other carrier-0x36 GMID + every non-0x36 carrier.
        assert_eq!(
            retail_channel(&player_welcome(120, 21)),
            0,
            "PlayerWelcome (GMID 21) → ch0"
        );
        assert_eq!(retail_channel(&user_msg(36)), 0, "PlayerLoadoutReady → ch0");
        assert_eq!(retail_channel(&user_msg(50)), 0, "ReceiveDamage → ch0");
        assert_eq!(
            retail_channel(&user_msg(79)),
            0,
            "MatchStateChangeRequest → ch0"
        );
        assert_eq!(
            retail_channel(&clock(0, 0)),
            0,
            "op58 clock (carrier 0x3a) → ch0"
        );
        assert_eq!(
            retail_channel(&combat_screen_info(
                437,
                NetObjectType::Player,
                NetRole::Simulated
            )),
            0,
            "op55 CombatScreenInfo (carrier 0x37) → ch0"
        );
        assert_eq!(
            retail_channel(&spawn_avatar(116, NetRole::Simulated, "x")),
            0,
            "spawn (carrier 0x32) → ch0"
        );
    }

    #[test]
    fn flow_state_other_states_build() {
        for (st, name) in [
            (FlowState::StateTimeout, "StateTimeout"),
            (FlowState::NextState, "NextState"),
            (FlowState::RoundEnd, "RoundEnd"),
        ] {
            let m = flow_state(436, st).unwrap();
            assert_eq!(&m[0..2], &[0xBE, 0x36]);
            // the stateName string is present at the tail
            assert!(m.ends_with(name.as_bytes()));
        }
        assert!(flow_state(436, FlowState::Connecting).is_none());
    }

    /// Byte-for-byte vs session-293 frame 1955386's first command (c2s
    /// CombatScreenInfo): user_data = `BE 37 02 07 7007 B5010000 37 02`
    /// (NetObjectInfo id=437, type=55 Player, role=2 Simulated).
    #[test]
    fn combat_screen_info_matches_capture() {
        let got = combat_screen_info(437, NetObjectType::Player, NetRole::Simulated);
        assert_eq!(
            got,
            &[
                0xBE, 0x37, 0x02, 0x07, 0x70, 0x07, 0xB5, 0x01, 0x00, 0x00, 0x37, 0x02
            ]
        );
    }

    /// Byte-for-byte vs session-486 (Taheen) op50 Player spawn: net_obj 197,
    /// role Autonomous(3), name "Taheen", char bee74bea-…, ranks 72/72.
    #[test]
    fn spawn_player_matches_capture() {
        let got = spawn_player(
            197,
            NetRole::Autonomous,
            "Taheen",
            "bee74bea-1ab5-46c0-9eb5-f81e6e25ac05",
            72,
            72,
        );
        let mut want = vec![
            0xBE, 0x32, // marker + SPAWN carrier (50)
            0x06, // maxPropId = 6
            0x7F, // bitmap: props 0..6 present
            0x70, 0xA7, 0x0A, 0x00, // type nibbles [Int,Byte,Byte,String,String,Int,Int]
            0xC5, 0x00, 0x00, 0x00, // p0 netObjectId = 197
            0x37, // p1 = 55 (Player)
            0x03, // p2 = 3 (Autonomous = self)
            0x06, 0x00, // p3 String len = 6
        ];
        want.extend_from_slice(b"Taheen");
        want.extend_from_slice(&[0x24, 0x00]); // p4 String len = 36
        want.extend_from_slice(b"bee74bea-1ab5-46c0-9eb5-f81e6e25ac05");
        want.extend_from_slice(&[0x48, 0, 0, 0, 0x48, 0, 0, 0]); // p5,p6 = 72,72
        assert_eq!(got, want);
    }

    /// op50 Avatar spawn is sparse (props 0,1,2,4 — no name). s486 net_obj 200.
    #[test]
    fn spawn_avatar_is_sparse() {
        let got = spawn_avatar(
            200,
            NetRole::Autonomous,
            "bee74bea-1ab5-46c0-9eb5-f81e6e25ac05",
        );
        assert_eq!(&got[0..2], &[0xBE, 0x32], "marker + spawn carrier");
        assert_eq!(got[2], 0x04, "maxPropId = 4");
        assert_eq!(got[3], 0x17, "bitmap = props {{0,1,2,4}}");
        assert_eq!(
            &got[4..6],
            &[0x70, 0xA7],
            "type nibbles [Int,Byte,Byte,String]"
        );
        assert!(got.ends_with(b"bee74bea-1ab5-46c0-9eb5-f81e6e25ac05"));
    }

    /// op54 profile carries the two JSON blobs at p4/p5 + the structural fields.
    #[test]
    fn player_profile_structure() {
        let eq = r#"{"equippedItems":{}}"#;
        let ch = r#"{"id":"x","name":"Taheen"}"#;
        let got = player_profile(197, eq, ch, false);
        assert_eq!(&got[0..2], &[0xBE, 0x36], "marker + UserMessage carrier");
        let nd = arena_proto::parse_netdata(&got[2..]);
        assert_eq!(nd.int(0), Some(197), "p0 player obj id");
        assert_eq!(nd.int(1), Some(55), "p1 Player");
        assert_eq!(nd.int(3), Some(35), "p3 profile gameMessageId");
        assert_eq!(nd.string(4), Some(eq), "p4 equippedItems json");
        assert_eq!(nd.string(5), Some(ch), "p5 character json");
        // p6 == false here because this fixture passes false. Retail s506's captured
        // profile also carried false — and that is CONSISTENT with the capturing
        // client's own op61 reporting HideHelmet=true (x10): op61 is what a client
        // says about ITSELF, while the profile it receives describes its OPPONENT,
        // who was not hiding. See `profile_relays_the_senders_hide_helmet`.
        assert_eq!(
            nd.props.get(&6),
            Some(&arena_proto::NetDataValue::Bool(false)),
            "p6 Bool must be false (retail s506), not true"
        );
        assert_eq!(
            *got.last().unwrap(),
            0x00,
            "final wire byte is the p6=false bool"
        );
    }

    /// Byte-for-byte vs session-293 frame 1956589 (s2c ReceiveDamage): an Attack
    /// on the Left side, total 85.172 = Slashing 60.731 + Shock 24.441, with an
    /// equal Magicka drain (excluded from the total). Uses the exact captured f32
    /// bit patterns so the encode is provably identical to the retail client's.
    #[test]
    fn receive_damage_matches_capture() {
        let total = f32::from_le_bytes([0x12, 0x58, 0xAA, 0x42]); // 85.172
        let slashing = f32::from_le_bytes([0x8A, 0xEC, 0x72, 0x42]); // 60.731
        let shock = f32::from_le_bytes([0x36, 0x87, 0xC3, 0x41]); // 24.441
        let magicka = shock; // mirrored drain
        let got = receive_damage(
            65,
            NetObjectType::Avatar as u8,
            0x39df_ff92_0000_0024, // this(damaged): stat word in hi32 (→ Health 914), seq 36 in lo32
            0x3fff_ffff_0000_0024, // other(attacker): stat word 0x3fffffff (Health 1023, full)
            DamageSource::Attack,
            0x03, // ShowDamage | HasAttacker
            total,
            0,
            ActiveSide::Left,
            DamageType::None,
            &[
                (DamageType::Slashing, slashing),
                (DamageType::Shock, shock),
                (DamageType::Magicka, magicka),
            ],
        );
        let want: &[u8] = &[
            0xBE, 0x36, // marker + UserMessage carrier (54)
            0x12, // maxPropId = 18
            0xFF, 0xFF, 0x07, // bitmap: props 0..18 present
            0x70, 0x77, 0x22, 0x77, 0x85, 0x77, 0x77, 0x75, 0x75, 0x05, // type nibbles
            0x41, 0x00, 0x00, 0x00, // p0 netObjectId = 65
            0x38, // p1 type = 56 (Avatar)
            0x01, // p2 role = 1 (Authority)
            0x32, // p3 gameMessageId = 50
            0x24, 0x00, 0x00, 0x00, 0x92, 0xFF, 0xDF, 0x39, // p4 thisStats
            0x24, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x3F, // p5 otherStats
            0x01, // p6 damageSource = Attack
            0x03, // p7 flags
            0x12, 0x58, 0xAA, 0x42, // p8 totalDamage = 85.172
            0x00, 0x00, // p9 comboCount = 0
            0x02, // p10 activeSide = Left
            0x00, // p11 mostResisted = None
            0x03, // p12 numDamageTypes = 3
            0x01, 0x8A, 0xEC, 0x72, 0x42, // p13/14 Slashing 60.731
            0x06, 0x36, 0x87, 0xC3, 0x41, // p15/16 Shock 24.441
            0x09, 0x36, 0x87, 0xC3, 0x41, // p17/18 Magicka 24.441
        ];
        assert_eq!(got, want);
    }

    /// Byte-for-byte vs s506 #3522385 (s2c MatchStateChangeRequest, op79): the flow
    /// controller (obj 119, type 57 Control, role 0 None) with trigger
    /// "BackendMatchCreated". This is the SAME bytes `flow_state` emits — op79 IS the
    /// MatchState advance on the wire (no numeric enum).
    #[test]
    fn match_state_change_request_matches_s506() {
        let got = match_state_change_request(119, "BackendMatchCreated");
        let mut want = vec![
            0xBE, 0x36, // marker + UserMessage carrier
            0x04, 0x1F, // maxPropId=4, bitmap {0,1,2,3,4}
            0x70, 0x77, 0x0A, // type nibbles [Int,Byte,Byte,Byte,String]
            0x77, 0x00, 0x00, 0x00, // p0 Int = 119 (flow controller)
            0x39, // p1 Byte = 57 (Control)
            0x00, // p2 Byte = 0 (NetRole::None)
            0x4F, // p3 Byte = 79 (MatchStateChangeRequest)
            0x13, 0x00, // p4 String len = 19
        ];
        want.extend_from_slice(b"BackendMatchCreated");
        assert_eq!(got, want);
        // flow_state delegates to it → identical bytes for the same trigger.
        assert_eq!(
            flow_state(119, FlowState::BackendMatchCreated).unwrap(),
            got
        );
    }

    /// Byte-for-byte vs s506 #3522389 (c2s MatchStateChangeAck, op80): same controller,
    /// role 3 (Autonomous), gmid 80, same trigger string.
    #[test]
    fn match_state_change_ack_matches_s506() {
        let got = match_state_change_ack(119, "BackendMatchCreated");
        let mut want = vec![
            0xBE, 0x36, 0x04, 0x1F, 0x70, 0x77, 0x0A, //
            0x77, 0x00, 0x00, 0x00, // p0 = 119
            0x39, // p1 = 57 (Control)
            0x03, // p2 = 3 (Autonomous — client echo)
            0x50, // p3 = 80 (MatchStateChangeAck)
            0x13, 0x00, // p4 len 19
        ];
        want.extend_from_slice(b"BackendMatchCreated");
        assert_eq!(got, want);
    }

    /// Byte-for-byte vs s506 #3523229 (c2s op61 LoadoutClientBackendSynchronized):
    /// Player obj 120, role 3 (Autonomous), gmid 61, HideHelmet=true.
    #[test]
    fn loadout_backend_synchronized_matches_s506() {
        let got = loadout_client_backend_synchronized(120, NetRole::Autonomous, true);
        let want = [
            0xBE, 0x36, // marker + UserMessage carrier
            0x04, 0x1F, // maxPropId=4, bitmap {0,1,2,3,4}
            0x70, 0x77, 0x06, // type nibbles [Int,Byte,Byte,Byte,Bool]
            0x78, 0x00, 0x00, 0x00, // p0 Int = 120 (Player obj)
            0x37, // p1 Byte = 55 (Player)
            0x03, // p2 Byte = 3 (Autonomous)
            0x3D, // p3 Byte = 61 (LoadoutClientBackendSynchronized)
            0x01, // p4 Bool = true (HideHelmet)
        ];
        assert_eq!(got, want);
    }

    /// Byte-for-byte vs a REAL captured death: prod s616 frame 4410663.
    ///
    /// **This test previously pinned props 0-6 and was wrong.** Its own comment cited
    /// the captured header `0a ff 07 70 77 22 d7` while asserting `06 7f …` — and
    /// `0a ff 07` is maxPropId=10 with an eleven-bit bitmap, i.e. props 0..10. The
    /// expected bytes described our truncated builder, not the wire it named, so the
    /// test stayed green while we shipped a death message four properties short.
    ///
    /// The frame below is the whole message, marker to end, taken verbatim from the
    /// packet (`parse_netdata` consumes all 63 NetData bytes with nothing trailing).
    #[test]
    fn player_dead_matches_s616_frame_4410663() {
        let captured: Vec<u8> = {
            const HEX: &str = "be360aff07707722d765063202000038011dbd01000094210000bd010000ca01802203171445000001000213110500010500040001000213110503728a883c0000";
            (0..HEX.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&HEX[i..i + 2], 16).unwrap())
                .collect()
        };

        // The propId-7 ring and propId-8 float, read back out of that same capture so
        // the inputs are not hand-transcribed.
        let parsed = arena_proto::parse_netdata(&captured[2..]);
        let ring = match parsed.get(7) {
            Some(arena_proto::NetDataValue::ByteArray(b)) => b.clone(),
            other => panic!("propId 7 must be a ByteArray, got {other:?}"),
        };
        let time_in_prev = match parsed.get(8) {
            Some(arena_proto::NetDataValue::Float(f)) => *f,
            other => panic!("propId 8 must be a Float, got {other:?}"),
        };
        assert_eq!(
            ring.len(),
            ring[0] as usize + 3,
            "ring framing: len == count + 3"
        );
        assert_eq!(
            *ring.last().unwrap(),
            3,
            "the ring must end in the state the frame reports"
        );

        let got = player_dead(
            562,
            36_919_538_876_861,
            2_485_988_961_403_535_805,
            &ring,
            time_in_prev,
        );
        assert_eq!(got, captured, "op29 must byte-match s616 frame 4410663");
    }

    /// op48 `MatchPostRoundInfoMsg` — pinned against ALL 375 captured s2c frames.
    ///
    /// The two things this guards, both of which were wrong before and produced the
    /// reported "0-0 after round 1, then 3-0, and the third round labelled the 4th":
    ///   1. propId 4 is a CONSTANT 3 (375/375), never the live round number.
    ///   2. the message is CUMULATIVE — slots (5,6),(7,8),(9,10) hold rounds 1..3 in
    ///      order and propId 11 is `completedRounds - 1`.
    #[test]
    fn match_post_round_info_is_cumulative_and_pins_round_number() {
        let a = "1131a037-716c-49cc-b165-32d8ddc14f49"; // player A char uuid
        let b = "38c987fd-c42b-4ea6-b869-c8d4c03055f9"; // player B char uuid
        let mid = "88e9347a-f060-40d6-b796-a61b8c4d233e";
        let pair = |w: &str, l: &str| (w.to_string(), l.to_string());

        // ---- after round 1 (A won), match still live ----
        let r1 = match_post_round_info(123, &[pair(a, b)], mid, false, false);
        assert_eq!(&r1[0..2], &[0xBE, 0x36], "marker + UserMessage carrier");
        let nd = arena_proto::parse_netdata(&r1[2..]);
        assert_eq!(nd.int(0), Some(123), "p0 Match obj id");
        assert_eq!(nd.int(1), Some(54), "p1 Match");
        assert_eq!(nd.int(2), Some(1), "p2 Authority");
        assert_eq!(nd.int(3), Some(48), "p3 gmid");
        assert_eq!(
            nd.int(4),
            Some(3),
            "p4 is a CONSTANT 3 in every captured frame"
        );
        assert_eq!(nd.string(5), Some(a), "p5 round-1 winner");
        assert_eq!(nd.string(6), Some(b), "p6 round-1 loser");
        assert_eq!(nd.string(7), Some(""), "p7 round-2 slot still empty");
        assert_eq!(nd.string(8), Some(""), "p8 round-2 slot still empty");
        assert_eq!(nd.string(9), Some(""), "p9 round-3 slot empty");
        assert_eq!(nd.string(10), Some(""), "p10 round-3 slot empty");
        assert_eq!(nd.int(11), Some(0), "p11 = completedRounds-1 = 0");
        assert_eq!(nd.string(12), Some(a), "p12 latest winner");
        assert_eq!(nd.string(13), Some(b), "p13 latest loser");
        assert_eq!(
            nd.props.get(&15),
            Some(&arena_proto::NetDataValue::Bool(false)),
            "p15 not ended"
        );
        assert_eq!(nd.string(16), Some(""), "p16 empty until the match ends");
        assert_eq!(nd.string(18), Some(mid), "p18 matchId");

        // ---- after round 2, B won it: 1-1, match goes to round 3 (captured ×6) ----
        let r2 = match_post_round_info(123, &[pair(a, b), pair(b, a)], mid, false, false);
        let nd2 = arena_proto::parse_netdata(&r2[2..]);
        assert_eq!(nd2.int(4), Some(3), "p4 still 3");
        assert_eq!(nd2.string(5), Some(a), "round 1 preserved");
        assert_eq!(nd2.string(7), Some(b), "round 2 winner in the second slot");
        assert_eq!(nd2.string(8), Some(a), "round 2 loser in the second slot");
        assert_eq!(nd2.int(11), Some(1), "p11 = 1");
        assert_eq!(nd2.string(12), Some(b), "p12 tracks the LATEST round");
        assert_eq!(
            nd2.props.get(&15),
            Some(&arena_proto::NetDataValue::Bool(false))
        );

        // ---- 2-0 sweep: ends at round 2 (the most common captured frame, ×271) ----
        let sweep = match_post_round_info(123, &[pair(a, b), pair(a, b)], mid, true, false);
        let nds = arena_proto::parse_netdata(&sweep[2..]);
        assert_eq!(nds.int(11), Some(1), "p11 = 1 for a two-round match");
        assert_eq!(
            nds.props.get(&15),
            Some(&arena_proto::NetDataValue::Bool(true)),
            "p15 ended"
        );
        assert_eq!(nds.string(16), Some(a), "p16 = overall winner once ended");

        // ---- went the distance: 3 rounds (captured ×53) ----
        let full =
            match_post_round_info(123, &[pair(a, b), pair(b, a), pair(a, b)], mid, true, false);
        let ndl = arena_proto::parse_netdata(&full[2..]);
        assert_eq!(ndl.int(4), Some(3), "p4 constant 3");
        assert_eq!(
            ndl.string(9),
            Some(a),
            "round 3 winner fills the third slot"
        );
        assert_eq!(
            ndl.string(10),
            Some(b),
            "round 3 loser fills the third slot"
        );
        assert_eq!(ndl.int(11), Some(2), "p11 = 2 for a three-round match");
        assert_eq!(ndl.string(16), Some(a), "overall winner");

        // MatchConceded (p14) is a real, capture-proven flag — 4 of the 375 frames
        // carry true — and was previously hardcoded false.
        let normal = arena_proto::parse_netdata(&sweep[2..]);
        assert_eq!(
            normal.props.get(&14),
            Some(&arena_proto::NetDataValue::Bool(false)),
            "a death-ended match is not conceded"
        );
        let conceded = match_post_round_info(123, &[pair(a, b)], mid, true, true);
        let ndc = arena_proto::parse_netdata(&conceded[2..]);
        assert_eq!(
            ndc.props.get(&14),
            Some(&arena_proto::NetDataValue::Bool(true)),
            "a conceded match must set MatchConceded"
        );
        assert_eq!(ndc.int(4), Some(3), "p4 still the constant 3");
        assert_eq!(
            ndc.string(16),
            Some(a),
            "the non-conceding player is the winner"
        );
    }

    /// C6-CONCEDE-CORPUS: a concession's op48 per recipient. The survivor's copy is
    /// the captured frame (s394 2787937: 1-1 into round 2, W = survivor, L = conceder,
    /// conceded, ended, p16 = survivor); the conceder's copy differs ONLY in an empty
    /// `WinnerPlayerId` (12), which is what retail's `OnMatchPostRound` needs to show
    /// "Conceded!" rather than a lost round.
    #[test]
    fn a_concession_op48_empties_the_winner_only_for_the_conceder() {
        let opp = "7a94001c-0000-0000-0000-000000000000"; // conceder (won round 1)
        let me = "00749910-0000-0000-0000-000000000000"; // survivor
        let mid = "88e9347a-f060-40d6-b796-a61b8c4d233e";
        let rounds = [
            (opp.to_string(), me.to_string()),
            (me.to_string(), opp.to_string()),
        ];
        let survivor = match_post_conceded_info(123, &rounds, mid, false);
        let conceder = match_post_conceded_info(123, &rounds, mid, true);

        // The survivor's copy is byte-identical to the generic conceded frame.
        assert_eq!(
            survivor,
            match_post_round_info(123, &rounds, mid, true, true),
            "the survivor's op48 is unchanged"
        );
        let s = arena_proto::parse_netdata(&survivor[2..]);
        assert_eq!(s.string(5), Some(opp));
        assert_eq!(s.string(6), Some(me));
        assert_eq!(s.string(7), Some(me));
        assert_eq!(s.string(8), Some(opp));
        assert_eq!(s.int(11), Some(1));
        assert_eq!(s.string(12), Some(me), "survivor: p12 = survivor");
        assert_eq!(s.string(13), Some(opp));
        assert_eq!(s.int(14), Some(1));
        assert_eq!(s.int(15), Some(1));
        assert_eq!(s.string(16), Some(me));
        assert_eq!(s.int(17), Some(0));

        let c = arena_proto::parse_netdata(&conceder[2..]);
        assert_eq!(c.string(12), Some(""), "conceder: p12 WinnerPlayerId empty");
        assert_eq!(c.string(13), Some(opp), "conceder: p13 still the conceder");
        assert_eq!(c.int(14), Some(1), "conceder: MatchConceded");
        assert_eq!(c.int(15), Some(1), "conceder: IsMatchEnded");
        assert_eq!(c.string(16), Some(me), "conceder: p16 still the survivor");
        // Every other prop agrees with the survivor's copy.
        for p in (0..=18u8).filter(|&p| p != 12) {
            assert_eq!(s.props.get(&p), c.props.get(&p), "prop {p} differs");
        }
    }

    /// The carrier-`0x36` GameMessageId reader + the combat/non-combat split that
    /// keeps round-transition handshake frames from being resolved as swings.
    #[test]
    fn user_message_gmid_and_noncombat_split() {
        // op61 (the s506 c2s bytes, marker patched to the c2s 0x84 — byte 0 unused).
        let op61 = {
            let mut f = loadout_client_backend_synchronized(120, NetRole::Autonomous, true);
            f[0] = 0x84;
            f
        };
        assert_eq!(user_message_gmid(&op61), Some(61));
        assert!(is_loadout_backend_synchronized(&op61));
        assert!(
            is_noncombat_user_message(&op61),
            "op61 is handshake, not a swing"
        );

        // op80 MatchStateChangeAck + op36 PlayerLoadoutReady are non-combat too.
        assert!(is_noncombat_user_message(&match_state_change_ack(
            119,
            "StateTimeout"
        )));
        let op36 = {
            let mut w = NetDataWriter::new();
            w.int(0, 120).byte(1, 55).byte(2, 3).byte(3, 36);
            frame(MSGTYPE_USERMESSAGE, w.finish())
        };
        assert!(
            is_noncombat_user_message(&op36),
            "PlayerLoadoutReady is handshake"
        );

        // A real combat swing/ability is NOT classified as non-combat.
        // op37 RequestExecuteAbility (real cast) — must fall through to resolution.
        let mut op37 = vec![
            0xBE, 0x36, 0x04, 0x1F, 0x70, 0x77, 0x0A, 0x35, 0x02, 0x00, 0x00, 0x38, 0x03, 0x25,
            0x24, 0x00,
        ];
        op37.extend_from_slice(b"7fc15804-1637-40a9-8dcc-3ea1eb0f778d");
        assert!(
            !is_noncombat_user_message(&op37),
            "an ability cast is combat, not handshake"
        );
        // A bare swipe body (no decodable propId 3) is NOT non-combat → resolves as a swing.
        assert_eq!(user_message_gmid(&[0x84, 0x36]), None);
        assert!(!is_noncombat_user_message(&[0x84, 0x36]));
        // Non-0x36 carriers are never user-messages.
        assert_eq!(user_message_gmid(&[0x84, 0x3a, 0x00]), None);
    }

    /// The s2c emote relay must be byte-shaped like RETAIL's, which echoes gmid 72
    /// — not gmid 73. Pinned against the capture corpus (2026-07-30): gmid 73 occurs
    /// 0 times in 264,302 decoded frames; gmid 72 occurs 2,014 times s2c across 45
    /// sessions, always with the prop set {0,1,2,3,4} and the emoteId String at 4.
    ///
    /// This is the regression guard for "pressing an emote animates nothing": the
    /// previous shape sent gmid 73 with a stateId at 4 and the string at 5, which the
    /// client never receives from retail and therefore ignored.
    #[test]
    fn emote_relay_matches_retail_shape() {
        let emote_uuid = "a654c0e8-bef2-4d9e-8384-642a68eba019";
        let got = play_emote_relay(565, emote_uuid);
        assert_eq!(&got[0..2], &[0xBE, 0x36], "marker + UserMessage carrier");
        let nd = arena_proto::parse_netdata(&got[2..]);
        assert_eq!(nd.int(0), Some(565), "p0 emoter obj");
        assert_eq!(nd.int(1), Some(56), "p1 Avatar");
        assert_eq!(
            nd.int(2),
            Some(3),
            "p2 Autonomous — retail never uses Authority here"
        );
        assert_eq!(nd.int(3), Some(72), "p3 must be PlayEmote(72), NOT 73");
        assert_eq!(nd.string(4), Some(emote_uuid), "p4 emoteId (a UUID)");
        assert_eq!(nd.int(5), None, "no stateId/extra prop — retail stops at 4");

        // The relay is shape-identical to a client frame, so our own c2s decoder
        // must read it back. (Retail's s2c frames are byte-identical in structure.)
        assert!(is_play_emote(&got));
        assert_eq!(play_emote_id(&got).as_deref(), Some(emote_uuid));
    }

    /// A real captured c2s PlayEmote decodes to the pinned prop set. Bytes are the
    /// NetData frame from session 127 (offset 10 onward, past the ENet header).
    #[test]
    fn decodes_a_real_captured_play_emote() {
        let mut f = vec![0xBEu8, 0x36];
        f.extend_from_slice(&hex_bytes(
            "041F70770A35020000380348240061363534633065382D626566322D346439652D383338342D363432613638656261303139",
        ));
        assert!(
            is_play_emote(&f),
            "captured frame must classify as PlayEmote"
        );
        assert_eq!(
            play_emote_id(&f).as_deref(),
            Some("a654c0e8-bef2-4d9e-8384-642a68eba019"),
            "emoteId is the 36-char UUID at propId 4"
        );
    }

    fn hex_bytes(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    /// ActiveSide lives at propId 9, capture-pinned across the whole
    /// PlayerStateChange family. Regression for a reader that scanned "first int
    /// prop > 3" and so returned the packed-stats u64 at propId 4 — which matches
    /// no ActiveSide arm, making EVERY block decode as `None`.
    #[test]
    fn active_side_reads_prop9_not_the_packed_stats() {
        // A realistic op41: propIds 4/5 are huge packed-stat words, 6 is the state
        // id (Blocking=1), 9 is the side. Values taken from the captured shape.
        let build = |side: u8| {
            let mut w = NetDataWriter::new();
            w.int(0, 312)
                .byte(1, NetObjectType::Avatar as u8)
                .byte(2, NetRole::Authority as u8)
                .byte(3, GameMessageId::PlayerBlockingStateChange as u8)
                .long(4, 1_078_416_444_930_130_123_i64)
                .long(5, 4_530_621_220_839_751_883_i64)
                .byte(6, 1) // ActorStateType Blocking — NOT the side
                .string(7, "0300001c0001")
                .float(8, 0.533_377_3)
                .byte(9, side);
            let mut f = frame(MSGTYPE_USERMESSAGE, w.finish());
            f[0] = 0x84;
            f
        };

        // The captured constant: every one of the 6,643 op41 frames has side = 1.
        assert_eq!(blocking_active_side(&build(1)), Some(ActiveSide::Middle));
        assert_eq!(blocking_active_side(&build(2)), Some(ActiveSide::Left));
        assert_eq!(blocking_active_side(&build(3)), Some(ActiveSide::Right));

        // The bug: prop 4 is a packed-stats word and must never be read as a side.
        let nd = arena_proto::parse_netdata(&build(2)[2..]);
        assert!(
            nd.int(4).unwrap() > 1_000_000,
            "prop4 is a packed-stats word — the old reader took THIS as the side"
        );
        assert_eq!(nd.int(6), Some(1), "prop6 is the state id, not the side");

        // The state id is exposed separately now.
        assert_eq!(state_change_actor_state(&build(2)), Some(1));
    }

    /// The c2s PlayEmote (72) / PlayerBlockingStateChange (41) classifiers + their
    /// payload extractors. A PlayEmote's string is read back; a non-emote returns None.
    #[test]
    fn play_emote_and_block_decode() {
        // c2s PlayEmote (72): {0:obj · 1:55 · 2:role · 3:72 · 4:String id}.
        let emote = {
            let mut w = NetDataWriter::new();
            w.int(0, 120)
                .byte(1, 55)
                .byte(2, 3)
                .byte(3, 72)
                .string(4, "emote_wave");
            let mut f = frame(MSGTYPE_USERMESSAGE, w.finish());
            f[0] = 0x84;
            f
        };
        assert!(is_play_emote(&emote));
        assert_eq!(play_emote_id(&emote).as_deref(), Some("emote_wave"));
        assert!(!is_player_blocking_state_change(&emote));

        // c2s PlayerBlockingStateChange (41), Right side (3).
        let block = {
            let mut w = NetDataWriter::new();
            w.int(0, 120).byte(1, 55).byte(2, 3).byte(3, 41).byte(4, 3);
            let mut f = frame(MSGTYPE_USERMESSAGE, w.finish());
            f[0] = 0x84;
            f
        };
        assert!(is_player_blocking_state_change(&block));
        assert_eq!(blocking_active_side(&block), Some(ActiveSide::Right));
        assert!(!is_play_emote(&block));

        // A real swing (no propId 3) is neither.
        assert!(!is_play_emote(&[0x84, 0x36]));
        assert!(!is_player_blocking_state_change(&[0x84, 0x36]));
        assert_eq!(play_emote_id(&[0x84, 0x36]), None);
    }

    /// op72/73 emotes are classified as non-combat (so the resolve fallback never
    /// treats one as a swing); the engine intercepts op72 for the relay before resolve.
    #[test]
    fn emote_is_noncombat() {
        let emote = {
            let mut w = NetDataWriter::new();
            w.int(0, 120)
                .byte(1, 55)
                .byte(2, 3)
                .byte(3, 72)
                .string(4, "x");
            frame(MSGTYPE_USERMESSAGE, w.finish())
        };
        assert!(
            is_noncombat_user_message(&emote),
            "PlayEmote (72) is non-combat"
        );
    }

    /// PerformExecuteAbility (38) is the request (37) with the marker, role, and
    /// gameMessageId patched — everything else (incl. the ability UUID) preserved.
    #[test]
    fn perform_execute_ability_echoes_request() {
        let mut req = vec![
            0xBE, 0x36, 0x04, 0x1F, 0x70, 0x77, 0x0A, 0x35, // marker+carrier + NetObjectInfo
            0x02, 0x00, 0x00, // remaining LE bytes of p0 = 565
            0x38, 0x03, 0x25, 0x24, 0x00, // type, role=3, gmid=37, len=36
        ];
        req.extend_from_slice(b"7fc15804-1637-40a9-8dcc-3ea1eb0f778d");
        let echo = perform_execute_ability(&req, 12);
        assert_eq!(echo[0], 0xBE, "s2c marker");
        assert_eq!(echo[12], NetRole::Authority as u8, "role → Authority");
        assert_eq!(echo[13], 38, "gameMessageId → PerformExecuteAbility");
        assert_eq!(
            &echo[16..],
            b"7fc15804-1637-40a9-8dcc-3ea1eb0f778d",
            "UUID preserved"
        );
        assert_eq!(echo.len(), req.len());
    }

    /// op49 `MatchEndMatchMsg` header byte-shape vs s506 #3523709 (`docs/arena-match-end-spec.md`
    /// §2): carrier 0x36 on the Match obj, GMID 49 at propId 3, result_code at p4, the
    /// ResultsJSON at p13, and the p14/p15/p16 trailer. The JSON body itself is
    /// per-recipient (not asserted byte-for-byte).
    ///
    /// **s506 is a 2-0 match**, so its RoundInfos are (winner, loser) twice with the
    /// third slot empty — which is why the old hardcoded shape matched it. Feeding the
    /// real round array must still reproduce s506 byte-for-byte, so the array is passed
    /// explicitly here rather than assumed.
    #[test]
    fn match_end_match_matches_s506() {
        let winner = "1131a037-716c-49cc-b165-32d8ddc14f49";
        let loser = "38c987fd-c42b-4ea6-b869-c8d4c03055f9";
        let rj = r#"{"characterId":"38c987fd-c42b-4ea6-b869-c8d4c03055f9","reward":{"currencies":{"f8d27767-a85e-4fd6-a5bb-bf8a13d0daa2":4047},"characterXp":280}}"#;
        // s506: the winner took rounds 1 and 2.
        let rounds = [
            (winner.to_string(), loser.to_string()),
            (winner.to_string(), loser.to_string()),
        ];
        let got = match_end_match(123, &rounds, winner, loser, 3, rj, 757, CardEnding::PLAYED_OUT);

        assert_eq!(
            &got[0..2],
            &[0xBE, 0x36],
            "carrier 0x36 (NOT 0xc2/0xc6 — that was a fragment-header misread)"
        );
        let nd = arena_proto::parse_netdata(&got[2..]);
        assert_eq!(nd.int(0), Some(123), "p0 Match obj id");
        assert_eq!(nd.int(1), Some(54), "p1 Match");
        assert_eq!(nd.int(2), Some(1), "p2 Authority");
        assert_eq!(
            nd.int(3),
            Some(49),
            "p3 MatchEndMatchMsg gmid (op49 IS sent)"
        );
        assert_eq!(nd.int(4), Some(3), "p4 result code = 3");
        for p in [5, 7, 11] {
            assert_eq!(nd.string(p), Some(winner), "p{p} = winner char UUID");
        }
        for p in [6, 8, 12] {
            assert_eq!(nd.string(p), Some(loser), "p{p} = loser char UUID");
        }
        assert_eq!(nd.string(9), Some(""), "p9 empty");
        assert_eq!(nd.string(10), Some(""), "p10 empty");
        assert_eq!(nd.string(13), Some(rj), "p13 = the ResultsJSON");
        assert_eq!(
            nd.props.get(&14),
            Some(&arena_proto::NetDataValue::Bool(false)),
            "p14 false"
        );
        assert_eq!(nd.int(15), Some(0), "p15 Byte 0");
        assert_eq!(
            nd.int(16),
            Some(757),
            "p16 OpponentTrophyCount = the recipient's opponent's post-match trophies (s506)"
        );

        // It routes on ENet ch4 (the big fragmented channel) like the op54 profile.
        assert_eq!(
            retail_channel(&got),
            4,
            "op49 → ch4 (fragmented, like op54)"
        );
    }

    /// A 2-1 MATCH MUST REPORT WHO ACTUALLY WON EACH ROUND.
    ///
    /// The old builder hardcoded s506's 2-0 shape — (winner, loser), (winner, loser),
    /// ("", "") — for every match. Measured over all 99 captured op49 cards, 25 carry
    /// a per-round winner that alternates:
    ///
    /// ```text
    ///   W,L | W,L | -,-   n=72   2-0
    ///   L,W | W,L | W,L   n=14   the match winner LOST round 1
    ///   W,L | L,W | W,L   n=11   the match winner lost round 2
    /// ```
    ///
    /// So a quarter of real cards announced the wrong round-1 or round-2 winner and
    /// claimed round 3 never happened.
    #[test]
    fn a_two_one_match_reports_the_real_per_round_winners() {
        let a = "1131a037-716c-49cc-b165-32d8ddc14f49"; // the match winner
        let b = "38c987fd-c42b-4ea6-b869-c8d4c03055f9";
        // The `L,W | W,L | W,L` shape: A lost round 1, then took rounds 2 and 3.
        let rounds = [
            (b.to_string(), a.to_string()),
            (a.to_string(), b.to_string()),
            (a.to_string(), b.to_string()),
        ];
        let got = match_end_match(123, &rounds, a, b, 3, "{}", 0, CardEnding::PLAYED_OUT);
        let nd = arena_proto::parse_netdata(&got[2..]);

        assert_eq!(nd.string(5), Some(b), "round 1 was won by B");
        assert_eq!(nd.string(6), Some(a), "…and lost by A");
        assert_eq!(nd.string(7), Some(a), "round 2 was won by A");
        assert_eq!(nd.string(8), Some(b));
        assert_eq!(nd.string(9), Some(a), "round 3 was played and won by A");
        assert_eq!(nd.string(10), Some(b));

        // The OVERALL winner/loser still ride at 11/12, independent of the array.
        assert_eq!(nd.string(11), Some(a), "p11 = the match winner");
        assert_eq!(nd.string(12), Some(b), "p12 = the match loser");
        // p4 is the array LENGTH — 3 in all 99 captured cards, whatever the score.
        assert_eq!(nd.int(4), Some(3));
    }

    /// THE CONTROL. A builder that simply echoed its round array back would pass the
    /// test above while breaking the 2-0 case that s506 pins. A one-round match must
    /// fill ONLY slot 1 and leave slots 2 and 3 empty — unused slots are empty
    /// strings, never the match winner repeated.
    #[test]
    fn unused_round_slots_stay_empty() {
        let a = "1131a037-716c-49cc-b165-32d8ddc14f49";
        let b = "38c987fd-c42b-4ea6-b869-c8d4c03055f9";
        let rounds = [(a.to_string(), b.to_string())];
        let got = match_end_match(123, &rounds, a, b, 3, "{}", 0, CardEnding::PLAYED_OUT);
        let nd = arena_proto::parse_netdata(&got[2..]);

        assert_eq!(nd.string(5), Some(a));
        assert_eq!(nd.string(6), Some(b));
        for p in [7, 8, 9, 10] {
            assert_eq!(
                nd.string(p),
                Some(""),
                "p{p} must be empty — round never played"
            );
        }
        assert_eq!(
            nd.string(11),
            Some(a),
            "the match winner is still named at p11"
        );
    }

    /// The op49 `ResultsJSON` (propId 13) carries the victory-card fields the client
    /// reads (`docs/arena-match-end-spec.md` §3): `characterId`, the gold currency reward
    /// + characterXp, the credited wallet, and the post-match
    /// pvpTrophies/matchmakingPvpTrophies/challengeSeason.rank overlaid on the char.
    #[test]
    fn results_json_has_card_fields() {
        let reward = MatchEndReward {
            gold: 4047,
            character_xp: 280,
            wallet_gold: 65_039_050,
            pvp_trophies: 755,
            matchmaking_pvp_trophies: 817,
            challenge_rank: 1,
            ..Default::default()
        };
        let char_json = r#"{"id":"old","name":"Flappety","level":86,"experience":291458}"#;
        let equipped = r#"{"equippedItems":{}}"#;
        let out = results_json(
            "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            char_json,
            equipped,
            &reward,
            789104,
        );
        let v: serde_json::Value = serde_json::from_str(&out).expect("ResultsJSON must parse");

        assert_eq!(v["characterId"], "38c987fd-c42b-4ea6-b869-c8d4c03055f9");
        // reward.currencies[<gold uuid>] == gold; reward.characterXp == xp.
        assert_eq!(v["reward"]["currencies"][ARENA_GOLD_CURRENCY_UUID], 4047);
        assert_eq!(v["reward"]["characterXp"], 280);
        // wallet credited with the gold currency.
        assert_eq!(v["wallet"][0]["currencyId"], ARENA_GOLD_CURRENCY_UUID);
        assert_eq!(v["wallet"][0]["balance"], 65_039_050i64);
        // character snapshot: id replaced + post-match PvP fields overlaid; name preserved.
        assert_eq!(v["character"]["id"], "38c987fd-c42b-4ea6-b869-c8d4c03055f9");
        assert_eq!(v["character"]["name"], "Flappety");
        assert_eq!(v["character"]["pvpTrophies"], 755);
        assert_eq!(v["character"]["matchmakingPvpTrophies"], 817);
        assert_eq!(v["character"]["challengeSeason"]["rank"], 1);
        // rewardNewLevelArena empty (no promotion); currentRequestIndex echoed.
        assert_eq!(v["rewardNewLevelArena"], serde_json::json!({}));
        assert_eq!(v["currentRequestIndex"], 789104);
        // No arena Gems → the retail gold-only shape, unchanged.
        assert_eq!(v["reward"]["currencies"].as_object().unwrap().len(), 1);
        assert_eq!(v["wallet"].as_array().unwrap().len(), 1);
    }

    /// Owner-approved arena Gems (#390/#391): the card shows the Gems in the same
    /// `reward.currencies` map as the gold, and the credited Gems balance beside
    /// the gold balance, so the client sees the update without a resync.
    #[test]
    fn results_json_carries_the_arena_gems() {
        let gems = blades_lib::economy::GEMS.to_string();
        let reward = MatchEndReward {
            gold: 4047,
            wallet_gold: 10_000,
            gems: 6,
            wallet_gems: Some(1_206),
            ..Default::default()
        };
        let out = results_json(
            "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            "{}",
            "{}",
            &reward,
            1,
        );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["reward"]["currencies"][ARENA_GOLD_CURRENCY_UUID], 4047);
        assert_eq!(v["reward"]["currencies"][gems.as_str()], 6);
        assert_eq!(v["wallet"][0]["currencyId"], ARENA_GOLD_CURRENCY_UUID);
        assert_eq!(v["wallet"][1]["currencyId"], gems.as_str());
        assert_eq!(v["wallet"][1]["balance"], 1_206);
    }

    /// The December Sigil-per-fight (tracker #499) rides the card exactly as the
    /// arena Gems do: one more entry in `reward.currencies`, one more in `wallet`
    /// with the credited balance.
    #[test]
    fn results_json_carries_the_fight_sigil() {
        let gems = blades_lib::economy::GEMS.to_string();
        let sigil = blades_lib::economy::SIGIL.to_string();
        let reward = MatchEndReward {
            gold: 4047,
            wallet_gold: 10_000,
            gems: 6,
            wallet_gems: Some(1_206),
            sigil: 1,
            wallet_sigil: Some(43),
            ..Default::default()
        };
        let out = results_json(
            "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            "{}",
            "{}",
            &reward,
            1,
        );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["reward"]["currencies"][sigil.as_str()], 1);
        assert_eq!(v["reward"]["currencies"][gems.as_str()], 6);
        assert_eq!(v["reward"]["currencies"][ARENA_GOLD_CURRENCY_UUID], 4047);
        let wallet = v["wallet"].as_array().unwrap();
        assert_eq!(wallet.len(), 3);
        assert_eq!(wallet[2]["currencyId"], sigil.as_str());
        assert_eq!(wallet[2]["balance"], 43);
    }

    /// CONTROL: a match that pays no Sigil — every match outside December 2026
    /// — produces the very same card, byte for byte, as before the field existed.
    #[test]
    fn a_card_without_a_sigil_is_unchanged() {
        let sigil = blades_lib::economy::SIGIL.to_string();
        let reward = MatchEndReward {
            gold: 4047,
            wallet_gold: 10_000,
            gems: 6,
            wallet_gems: Some(1_206),
            ..Default::default()
        };
        let out = results_json(
            "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            "{}",
            "{}",
            &reward,
            1,
        );
        assert!(!out.contains(&sigil), "no Sigil anywhere on the card");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["wallet"].as_array().unwrap().len(), 2);
        assert_eq!(v["reward"]["currencies"].as_object().unwrap().len(), 2);
    }

    /// Retail op49 carries a compact post-match character snapshot, not the full
    /// op54 profile. Production report #163 caught the regression this distinction
    /// matters for: a veteran character's card grew to 41,154 bytes, then the client
    /// remained behind the avatar instead of opening the victory overlay. The seven
    /// omitted fields are profile/history data; the card fields and other small
    /// scalar character state must survive the projection.
    #[test]
    fn results_json_omits_profile_only_history_from_the_victory_card() {
        let character = serde_json::json!({
            "id": "old",
            "name": "Sheogorath",
            "level": 61,
            "experience": 123_456,
            "treasuryLevel": 10,
            "abilities": { "ability": "x".repeat(1_600) },
            "equippedAbilities": { "0": "ability" },
            "completedQuests": { "quests": "x".repeat(4_900) },
            "currentQuestDungeon": null,
            "globalShopOffers": [{ "offer": "x" }],
            "loadoutProfiles": [{ "loadout": "x".repeat(7_300) }],
            "pvpSeasonHistory": { "history": "x".repeat(23_000) },
        })
        .to_string();
        let reward = MatchEndReward {
            character_experience: 123_736,
            pvp_trophies: 760,
            matchmaking_pvp_trophies: 800,
            ..Default::default()
        };

        let out = results_json(
            "85f4a4d6-e4e3-439a-a598-b3c3b1e78c3b",
            &character,
            r#"{"equippedItems":{}}"#,
            &reward,
            1,
        );
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        let card_character = value["character"].as_object().unwrap();

        for profile_only_field in [
            "abilities",
            "equippedAbilities",
            "completedQuests",
            "currentQuestDungeon",
            "globalShopOffers",
            "loadoutProfiles",
            "pvpSeasonHistory",
        ] {
            assert!(
                !card_character.contains_key(profile_only_field),
                "{profile_only_field} belongs in the profile, not the victory card"
            );
        }
        assert_eq!(card_character["name"], "Sheogorath");
        assert_eq!(card_character["level"], 61);
        assert_eq!(card_character["treasuryLevel"], 10);
        assert_eq!(card_character["experience"], 123_736);
        assert_eq!(card_character["pvpTrophies"], 760);
        assert!(
            out.len() < 4_002,
            "profile-only history must not make this minimal card larger than retail s506: {} bytes",
            out.len()
        );
    }

    /// The rest of the post-match PvP block (Phase 5.2). Retail's cards carry
    /// `pvpChestMeter` / `pvpWinningStreak` / `numberPvpMatchPlayed` /
    /// `highestArenaReached` / `highestLevelArenaReached`, and the arena menu reads
    /// them back out of this snapshot.
    ///
    /// The values below are Flappety's real card from prod session **s615 at
    /// 2026-06-27 21:18:21** — the winner half of the two-sided s615/s616 pair.
    #[test]
    fn results_json_carries_the_full_post_match_pvp_block() {
        let reward = MatchEndReward {
            gold: 14961,
            character_xp: 691,
            wallet_gold: 65_808_256,
            pvp_trophies: 773,
            matchmaking_pvp_trophies: 847,
            challenge_rank: 1,
            pvp_chest_meter: 7,
            pvp_winning_streak: 1,
            number_pvp_match_played: 138,
            highest_arena_reached: 2,
            highest_level_arena_reached: 7,
            reward_new_level_arena: serde_json::json!({}),
            ..Default::default()
        };
        let char_json = r#"{"id":"old","name":"Flappety","level":86,"pvpChestMeter":5}"#;
        let out = results_json(
            "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            char_json,
            "{}",
            &reward,
            789416,
        );
        let v: serde_json::Value = serde_json::from_str(&out).expect("ResultsJSON must parse");

        assert_eq!(v["reward"]["currencies"][ARENA_GOLD_CURRENCY_UUID], 14961);
        assert_eq!(v["reward"]["characterXp"], 691);
        assert_eq!(v["wallet"][0]["balance"], 65_808_256i64);
        assert_eq!(v["character"]["pvpTrophies"], 773);
        assert_eq!(v["character"]["matchmakingPvpTrophies"], 847);
        // The stale pre-match meter (5) must be overwritten by the post-match 7.
        assert_eq!(v["character"]["pvpChestMeter"], 7);
        assert_eq!(v["character"]["pvpWinningStreak"], 1);
        assert_eq!(v["character"]["numberPvpMatchPlayed"], 138);
        assert_eq!(v["character"]["highestArenaReached"], 2);
        assert_eq!(v["character"]["highestLevelArenaReached"], 7);
        assert_eq!(v["currentRequestIndex"], 789416);
    }

    /// A promotion card. The shape is capture-derived, not authored: prod s168
    /// (flapdroid L5 crossing 50 trophies into arena 1 level 2, `chest_rarity` 3)
    /// carried exactly `{"chests":[{"id":"1","tier":3,"level":5}],"characterXp":0}`.
    #[test]
    fn results_json_carries_a_populated_reward_new_level_arena_on_promotion() {
        let reward = MatchEndReward {
            gold: 1170,
            character_xp: 42,
            pvp_trophies: 51,
            matchmaking_pvp_trophies: 51,
            pvp_chest_meter: 2,
            pvp_winning_streak: 1,
            number_pvp_match_played: 3,
            highest_arena_reached: 1,
            highest_level_arena_reached: 2,
            backpack_version: 225,
            treasury_version: 29,
            inventory_chests: vec![MatchEndChest {
                id: "1".into(),
                tier: 3,
                level: 5,
            }],
            reward_new_level_arena: serde_json::json!({
                "chests": [ { "id": "1", "tier": 3, "level": 5 } ],
                "characterXp": 0,
            }),
            ..Default::default()
        };
        let out = results_json(
            "aaaaaaaa-0000-0000-0000-000000000000",
            "{}",
            "{}",
            &reward,
            1,
        );
        let v: serde_json::Value = serde_json::from_str(&out).expect("ResultsJSON must parse");
        assert_eq!(v["rewardNewLevelArena"]["chests"][0]["tier"], 3);
        assert_eq!(v["rewardNewLevelArena"]["chests"][0]["level"], 5);
        assert_eq!(v["rewardNewLevelArena"]["characterXp"], 0);
        assert_eq!(v["inventory"]["backpackVersion"], 225);
        assert_eq!(v["inventory"]["treasuryVersion"], 29);
        assert_eq!(v["inventory"]["treasury"]["chests"][0]["id"], "1");
        assert_eq!(v["character"]["highestLevelArenaReached"], 2);
    }

    /// Retail s460 crossed the 100- and 150-cup rungs on the same 2-0 win that
    /// filled its eight-round meter. The promotion object carried ids 2/3, the
    /// match `reward` carried the meter chest id 4 (`reward.chests`, #401), and
    /// the inventory change set carried all three. Omitting that inventory delta
    /// suppresses all three arrival animations; omitting `reward.chests` leaves
    /// the meter chest off the card.
    #[test]
    fn promotion_and_meter_chests_share_exact_ids_in_the_inventory_diff() {
        let promotion_chests = vec![
            MatchEndChest {
                id: "2".into(),
                tier: 2,
                level: 8,
            },
            MatchEndChest {
                id: "3".into(),
                tier: 2,
                level: 8,
            },
        ];
        let mut inventory_chests = promotion_chests.clone();
        let meter_chest = MatchEndChest {
            id: "4".into(),
            tier: 3,
            level: 8,
        };
        inventory_chests.push(meter_chest.clone());
        let reward = MatchEndReward {
            reward_chests: vec![meter_chest],
            gold: 1263,
            character_xp: 58,
            wallet_gold: 12_345,
            character_experience: 456,
            backpack_version: 226,
            treasury_version: 30,
            inventory_stackable_items: vec![MatchEndStackableItem {
                item_template_id: "b81952e0-c3c8-4a5c-92c0-8215d3eb71af".into(),
                count: 17,
            }],
            inventory_chests,
            reward_new_level_arena: serde_json::json!({
                "stackableItems": { "b81952e0-c3c8-4a5c-92c0-8215d3eb71af": 10 },
                "chests": promotion_chests,
                "characterXp": 0,
            }),
            ..Default::default()
        };
        let value: serde_json::Value = serde_json::from_str(&results_json(
            "aaaaaaaa-0000-0000-0000-000000000000",
            r#"{"experience":398}"#,
            r#"{"equippedItems":{}}"#,
            &reward,
            91,
        ))
        .unwrap();

        assert_eq!(value["rewardNewLevelArena"]["chests"][0]["id"], "2");
        assert_eq!(value["rewardNewLevelArena"]["chests"][1]["id"], "3");
        assert_eq!(value["inventory"]["treasury"]["chests"][0]["id"], "2");
        assert_eq!(value["inventory"]["treasury"]["chests"][1]["id"], "3");
        assert_eq!(value["inventory"]["treasury"]["chests"][2]["id"], "4");
        // Retail s460, verbatim: the meter chest in the MATCH reward only.
        assert_eq!(
            value["reward"]["chests"],
            serde_json::json!([{ "id": "4", "tier": 3, "level": 8 }])
        );
        assert_eq!(
            value["rewardNewLevelArena"]["chests"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(value["inventory"]["backpackVersion"], 226);
        assert_eq!(value["inventory"]["treasuryVersion"], 30);
        assert_eq!(
            value["inventory"]["backpack"]["stackableItems"][0]["count"],
            17
        );
        assert_eq!(value["character"]["experience"], 456);
        assert_eq!(value["currentRequestIndex"], 91);
    }

    /// #319: a new arena's Blades piece arrives in the backpack change set, in
    /// retail's backpack `items` shape, beside any stackables.
    #[test]
    fn promotion_items_ride_the_backpack_change_set() {
        let character = uuid::Uuid::from_u128(0x319);
        let gauntlets = crate::arena::arena_ladder::promotion_reward_item(
            character,
            uuid::Uuid::from_u128(0x5ea5),
            &crate::arena::arena_ladder::PROMOTION_ITEMS[0],
        );
        let reward = MatchEndReward {
            backpack_version: 12,
            inventory_items: vec![gauntlets.clone()],
            ..Default::default()
        };
        let value: serde_json::Value = serde_json::from_str(&results_json(
            "aaaaaaaa-0000-0000-0000-000000000000",
            r#"{"experience":1}"#,
            r#"{"equippedItems":{}}"#,
            &reward,
            1,
        ))
        .unwrap();
        let items = &value["inventory"]["backpack"]["items"];
        assert_eq!(items[0]["id"], gauntlets.id.to_string());
        assert_eq!(
            items[0]["itemTemplateId"],
            "2e1fd199-7d1e-4ac1-b6a1-c51d3a92389b"
        );
        assert_eq!(items[0]["temperingLevel"], 0);
        assert_eq!(items[0]["durability"], 325.0);
        assert!(
            value["inventory"]["backpack"]
                .get("stackableItems")
                .is_none()
        );
        // An ordinary match still sends no backpack block at all.
        let plain: serde_json::Value = serde_json::from_str(&results_json(
            "aaaaaaaa-0000-0000-0000-000000000000",
            r#"{"experience":1}"#,
            r#"{"equippedItems":{}}"#,
            &MatchEndReward::default(),
            1,
        ))
        .unwrap();
        assert!(plain["inventory"].get("backpack").is_none());
    }

    /// Retail s615 (Flappety, frame 4936655): a meter-only fill, no promotion. The
    /// card's `reward` and `inventory` blocks, verbatim apart from the gold amount
    /// and the omitted loadout/backpack items, so the shape is pinned to retail's.
    #[test]
    fn a_meter_only_card_matches_retail_s615() {
        let chest = MatchEndChest {
            id: "47".into(),
            tier: 2,
            level: 86,
        };
        let reward = MatchEndReward {
            gold: 12_999,
            character_xp: 499,
            backpack_version: 385_264,
            treasury_version: 24_501,
            inventory_chests: vec![chest.clone()],
            reward_chests: vec![chest],
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::from_str(&results_json(
            "38c987fd-c42b-4ea6-b869-c8d4c03055f9",
            "{}",
            r#"{"equippedItems":{}}"#,
            &reward,
            0,
        ))
        .unwrap();
        assert_eq!(
            v["reward"],
            serde_json::json!({
                "currencies": { ARENA_GOLD_CURRENCY_UUID: 12_999 },
                "chests": [{ "id": "47", "tier": 2, "level": 86 }],
                "characterXp": 499,
            })
        );
        assert_eq!(v["rewardNewLevelArena"], serde_json::json!({}));
        assert_eq!(
            v["inventory"]["treasury"],
            serde_json::json!({ "chests": [{ "id": "47", "tier": 2, "level": 86 }] })
        );
        assert_eq!(v["inventory"]["treasuryVersion"], 24_501);
    }

    /// The weapon gift (#401) rides `reward.items` and the backpack change set as
    /// one instance, next to any promotion stackables; with no weapon the card has
    /// neither key (retail's match reward never carried items).
    #[test]
    fn a_reward_item_rides_reward_items_and_the_backpack_diff() {
        let weapon = crate::arena::arena_fight_gift::weapon_instance(
            uuid::Uuid::from_u128(77),
            0,
            crate::arena::weapon_gift_classes::WeaponGiftClasses::ALL,
        );
        let reward = MatchEndReward {
            backpack_version: 10,
            reward_items: vec![weapon.clone()],
            inventory_stackable_items: vec![MatchEndStackableItem {
                item_template_id: "b81952e0-c3c8-4a5c-92c0-8215d3eb71af".into(),
                count: 3,
            }],
            ..Default::default()
        };
        let v: serde_json::Value =
            serde_json::from_str(&results_json("a", "{}", "{}", &reward, 0)).unwrap();
        let shown = serde_json::to_value(&weapon).unwrap();
        assert_eq!(v["reward"]["items"], serde_json::json!([shown.clone()]));
        assert_eq!(
            v["inventory"]["backpack"]["items"],
            serde_json::json!([shown])
        );
        assert_eq!(v["inventory"]["backpack"]["stackableItems"][0]["count"], 3);

        let plain: serde_json::Value = serde_json::from_str(&results_json(
            "a",
            "{}",
            "{}",
            &MatchEndReward::default(),
            0,
        ))
        .unwrap();
        assert!(plain["reward"].get("items").is_none() && plain["reward"].get("chests").is_none());
        assert!(plain["inventory"].get("backpack").is_none());
    }

    /// op51 `ChangeCombatStatusEffect` byte shape (`docs/arena-status-resistance-spec.md`
    /// §5.3): carrier 0x36 on the Avatar, GMID 51, apply bool, status byte, duration,
    /// statusSourceKind byte. A Poisoned(4.89s) apply — an elemental condition, so 0.
    #[test]
    fn change_combat_status_effect_shape() {
        let got = change_combat_status_effect(125, true, StatusEffectType::Poisoned, 4.89);
        assert_eq!(&got[0..2], &[0xBE, 0x36], "carrier 0x36");
        let nd = arena_proto::parse_netdata(&got[2..]);
        assert_eq!(nd.int(0), Some(125), "p0 actor obj");
        assert_eq!(nd.int(1), Some(56), "p1 Avatar");
        assert_eq!(nd.int(2), Some(1), "p2 Authority");
        assert_eq!(nd.int(3), Some(51), "p3 ChangeCombatStatusEffect gmid");
        assert_eq!(
            nd.props.get(&4),
            Some(&arena_proto::NetDataValue::Bool(true)),
            "p4 apply=true"
        );
        assert_eq!(nd.int(5), Some(7), "p5 StatusEffectType Poisoned(7)");
        assert_eq!(
            nd.int(7),
            Some(0),
            "p7 statusSourceKind 0 (elemental condition)"
        );

        // A Paralyzed(3.1s) apply rides the same shape (status byte 9).
        let par = change_combat_status_effect(125, true, StatusEffectType::Paralyzed, 3.1);
        assert_eq!(
            arena_proto::parse_netdata(&par[2..]).int(5),
            Some(9),
            "Paralyzed = StatusEffectType 9"
        );
    }

    /// propId 7 is 0 for the four elemental conditions and 255 for everything
    /// else — measured over 2,889 retail op51 messages in s615 + s616, where the
    /// 329 zeros are exactly Burning 84 + Frozen 163 + Enervated 35 +
    /// Poisoned 47. [`docs/arena-status-resistance-spec.md` §5.3a]
    ///
    /// THE BUG THIS PINS: propId 7 used to be a parameter, and all ten call
    /// sites passed 0. So every Staggered, Paralyzed, Blind and Dodging we sent
    /// claimed to be an elemental condition. Deriving it from the status makes
    /// that unwriteable; this test makes sure it stays derived correctly.
    #[test]
    fn status_source_kind_is_elemental_only_for_the_four_conditions() {
        let kind = |st| {
            let f = change_combat_status_effect(1, true, st, 1.0);
            arena_proto::parse_netdata(&f[2..]).int(7)
        };

        for st in [
            StatusEffectType::Burning,
            StatusEffectType::Frozen,
            StatusEffectType::Enervated,
            StatusEffectType::Poisoned,
        ] {
            assert_eq!(kind(st), Some(0), "{st:?} is an elemental condition");
        }

        // The five we were getting wrong, plus Blocking for good measure.
        for st in [
            StatusEffectType::Staggered,
            StatusEffectType::Paralyzed,
            StatusEffectType::Blind,
            StatusEffectType::Dodging,
            StatusEffectType::ElementalStormArmor,
            StatusEffectType::Blocking,
        ] {
            assert_eq!(kind(st), Some(255), "{st:?} is not an elemental condition");
        }
    }

    /// Three REAL prod `PlayerChannelingStateChange` (53) frames, stored as their exact
    /// decrypted `user_data` hex. Each is `marker 0xBE ‖ carrier 0x36 ‖ NetData`.
    ///   * s127 #954966 — Lightning Bolt, propId-7 blob 7 B, propId 8 = 1.35024
    ///   * s127 #961429 — Fireball, blob 9 B, propId 8 = 1.21714
    ///   * s168 #1041484 — `cfee0b02…`, blob 7 B, propId 8 = 2.78354
    const OP53_S127_954966: &str = "be3609ff03707722d7a5350200003801351f000000f4216d251f000000ffffff3f04\
0704000000\
1c000483d4ac3f240037666331353830342d313633372d343061392d386463632d336561316562306637373864";
    const OP53_S127_961429: &str = "be3609ff03707722d7a53b020000380135340000006ffe6f3e34000000ffffff3f04\
09060000001c0001000439cb9b3f240064303761386433302d396131632d343962302d383636642d393761386161313533346366";
    const OP53_S168_1041484: &str = "be3609ff03707722d7a5140000003801351400000080feff3f14000000ffffff3f04\
07040000001c00044b253240240063666565306230322d366439312d346433342d383639632d613765353433323930363064";

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// **Byte-differential**: rebuild three real captured op53 frames from their decoded
    /// field values and assert byte-for-byte equality with the capture. This pins the
    /// carrier (`0x36`, NOT `0x35`), the propId set, the type nibbles, the ULong
    /// packed-stat pair, the constant propId 6 = 4, the u8-length `ByteArray` at propId
    /// 7, the float, and the trailing ability UUID string.
    #[test]
    fn player_channeling_state_change_matches_capture() {
        struct Case {
            hex: &'static str,
            obj: i32,
            caster: u64,
            opponent: u64,
            blob: &'static [u8],
            secs: f32,
            uuid: &'static str,
        }
        let cases = [
            Case {
                hex: OP53_S127_954966,
                obj: 565,
                caster: 0x256D_21F4_0000_001F,
                opponent: 0x3FFF_FFFF_0000_001F,
                blob: &[0x04, 0x00, 0x00, 0x00, 0x1C, 0x00, 0x04],
                secs: f32::from_bits(0x3FAC_D483),
                uuid: "7fc15804-1637-40a9-8dcc-3ea1eb0f778d",
            },
            Case {
                hex: OP53_S127_961429,
                obj: 571,
                caster: 0x3E6F_FE6F_0000_0034,
                opponent: 0x3FFF_FFFF_0000_0034,
                blob: &[0x06, 0x00, 0x00, 0x00, 0x1C, 0x00, 0x01, 0x00, 0x04],
                secs: f32::from_bits(0x3F9B_CB39),
                uuid: "d07a8d30-9a1c-49b0-866d-97a8aa1534cf",
            },
            Case {
                hex: OP53_S168_1041484,
                obj: 20,
                caster: 0x3FFF_FE80_0000_0014,
                opponent: 0x3FFF_FFFF_0000_0014,
                blob: &[0x04, 0x00, 0x00, 0x00, 0x1C, 0x00, 0x04],
                secs: f32::from_bits(0x4032_254B),
                uuid: "cfee0b02-6d91-4d34-869c-a7e54329060d",
            },
        ];
        for (i, c) in cases.iter().enumerate() {
            let want = unhex(c.hex);
            let got =
                player_channeling_state_change(c.obj, c.caster, c.opponent, c.secs, c.uuid, c.blob);
            assert_eq!(
                hex_of(&got),
                hex_of(&want),
                "op53 case {i} must be byte-identical to the capture"
            );
            // The retail carrier is the UserMessage one; op53 is NOT a 0x35 net-object update.
            assert_eq!(got[1], MSGTYPE_USERMESSAGE, "op53 rides carrier 0x36");
            assert_eq!(user_message_gmid(&got), Some(53), "gmid 53 at propId 3");
            assert_eq!(retail_channel(&got), 0, "op53 rides ENet channel 0");
        }
    }

    /// **12-D1 — op53 must carry propId 7.** `PlayerStateChangeMessage$$Deserialize@0x206786c`
    /// reads propId 7 unconditionally (`NetData$$GetPropertyByteArray@0x1ebc8d4` throws on
    /// a missing key) and `PvpPlayerStateHistory$$UnpackStateHistory@0x206e3ac` throws on
    /// fewer than 3 bytes. This test used to assert the property was ABSENT; that pinned
    /// the bug. Expected shape from the spec (12 §6.2): a ByteArray `[count][firstIndex
    /// u16-LE][count × stateId]` whose tail is Channeling (4), as in all three captured
    /// blobs above.
    #[test]
    fn player_channeling_state_change_carries_the_state_history() {
        // A caster that went Idle → Charging → Idle → Channeling this round.
        let ring = [4u8, 0x00, 0x00, 0, 2, 0, 4];
        let f = player_channeling_state_change(
            565,
            0x256D_21F4_0000_001F,
            0x3FFF_FFFF_0000_001F,
            0.9,
            "d07a8d30-9a1c-49b0-866d-97a8aa1534cf",
            &ring,
        );
        assert_eq!(&f[0..2], &[0xBE, 0x36]);
        let nd = arena_proto::parse_netdata(&f[2..]);
        assert!(nd.ok, "a well-formed NetData stream");
        assert_eq!(nd.int(0), Some(565));
        assert_eq!(nd.int(1), Some(56), "Avatar");
        assert_eq!(nd.int(2), Some(1), "Authority");
        assert_eq!(nd.int(3), Some(53));
        assert_eq!(nd.int(6), Some(CHANNELING_STATE_ID as i64));
        match nd.props.get(&7) {
            Some(arena_proto::NetDataValue::ByteArray(b)) => {
                assert!(b.len() >= 3, "UnpackStateHistory throws below 3 bytes");
                assert_eq!(b[0] as usize, b.len() - 3, "count byte matches the entries");
                assert_eq!(b.last().copied(), Some(4), "newest entry is Channeling");
            }
            other => panic!("op53 propId 7 must be a ByteArray, got {other:?}"),
        }
        // Control: the neighbouring fields are unchanged.
        assert_eq!(
            nd.props.get(&8),
            Some(&arena_proto::NetDataValue::Float(0.9))
        );
        assert_eq!(nd.string(9), Some("d07a8d30-9a1c-49b0-866d-97a8aa1534cf"));
    }

    /// op83 `ModifyAbilityCooldowns`, byte-for-byte against real retail frames (prod
    /// `arena_udp_frames` 4426376, session 616, and 4395170, session 615). Both went to
    /// the harried player right after the opponent's Harrying Bash op38; the floats are
    /// the shipped `_cooldownIncrease` of ranks 3 (4.5) and 6 (6.5).
    #[test]
    fn modify_ability_cooldowns_matches_capture() {
        let cases: [(&str, i32, f32); 2] = [
            ("be36041f707705ef02000038015300009040", 0x2EF, 4.5),
            ("be36041f707705ae0100003801530000d040", 0x1AE, 6.5),
        ];
        for (want, obj, secs) in cases {
            let got = modify_ability_cooldowns(obj, secs);
            assert_eq!(
                hex_of(&got),
                want,
                "op83 must be byte-identical to the capture"
            );
            assert_eq!(user_message_gmid(&got), Some(83));
            assert_eq!(retail_channel(&got), 0);
        }
        // A refund is the same frame with a negative float.
        let nd = arena_proto::parse_netdata(&modify_ability_cooldowns(7, -1.25)[2..]);
        assert_eq!(
            nd.props.get(&4),
            Some(&arena_proto::NetDataValue::Float(-1.25))
        );
    }

    /// **Byte-differential**: op64 `PerformConsumeConsumable` vs the real prod frame
    /// s127 #962751 (avatar 571 drinking "Potion of Light Healing").
    #[test]
    fn perform_consume_consumable_matches_capture() {
        let want = unhex(
            "be36041f70770a3b0200003801402400\
64383236656131322d653538332d343763312d613530662d346465363038323831373335",
        );
        let got = perform_consume_consumable(571, "d826ea12-e583-47c1-a50f-4de608281735");
        assert_eq!(
            hex_of(&got),
            hex_of(&want),
            "op64 must be byte-identical to the capture"
        );
        assert_eq!(user_message_gmid(&got), Some(64));
        assert_eq!(retail_channel(&got), 0, "op64 rides ENet channel 0");
    }

    /// **Byte-differential**: op78 `PlayerPlayVFX` vs s293 #1958815, the health
    /// restoration pair an Absorb (op38 `4e760726…`) paid out on avatar 66.
    #[test]
    fn player_play_vfx_matches_capture() {
        let want = unhex(
            "be3608ff017077aa0000420000003801\
4e240037313339366163642d316361612d343134622d613234392d353765333565316536396236\
240030666566306566652d353762352d343663312d383134612d343732313131303361363733\
010000000100000002000000",
        );
        let got = player_play_vfx(
            66,
            "71396acd-1caa-414b-a249-57e35e1e69b6",
            "0fef0efe-57b5-46c1-814a-47211103a673",
        );
        assert_eq!(
            hex_of(&got),
            hex_of(&want),
            "op78 must be byte-identical to the capture"
        );
        assert_eq!(user_message_gmid(&got), Some(78));
    }

    fn hex_of(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// op66 `DamageNegated` is a bare NetObjectInfo + GMID signal (no damage payload) on
    /// the defending Avatar — the Ward/Absorb full-negation path (§4.5). Routes on ch0.
    #[test]
    fn damage_negated_shape() {
        let got = damage_negated(125);
        assert_eq!(&got[0..2], &[0xBE, 0x36], "carrier 0x36");
        let nd = arena_proto::parse_netdata(&got[2..]);
        assert_eq!(nd.int(0), Some(125), "p0 defender obj");
        assert_eq!(nd.int(1), Some(56), "p1 Avatar");
        assert_eq!(nd.int(3), Some(66), "p3 DamageNegated gmid");
    }
}

#[cfg(test)]
mod concede_wire_form_tests {
    use super::*;

    /// A real client concede: carrier `0x36`, id at NetData propId 3.
    fn concede_frame() -> Vec<u8> {
        let mut w = NetDataWriter::new();
        w.int(0, 1)
            .byte(1, NetObjectType::Player as u8)
            .byte(2, NetRole::Authority as u8)
            .byte(3, GameMessageId::ConcedeMatch as u8);
        frame(MSGTYPE_USERMESSAGE, w.finish())
    }

    /// THE regression. Every one of the 34 ConcedeMatch frames in the corpus rides
    /// carrier `0x36`; a carrier histogram over the c2s traffic of the four sessions
    /// containing a concede shows `BE36` 5003 times and `BE1C` not once — while
    /// `BE41`, `BE69` and `BE37` all appear, so a bare carrier was detectable.
    /// Testing `user_data[1] == 28` therefore never fired on a real frame, and the
    /// exit button did nothing (report #153).
    #[test]
    fn the_wire_form_the_client_actually_sends_is_a_concede() {
        let f = concede_frame();
        assert_eq!(f[1], MSGTYPE_USERMESSAGE, "the client rides carrier 0x36");
        assert_ne!(
            f[1],
            GameMessageId::ConcedeMatch as u8,
            "byte 1 is the CARRIER, never the GameMessageId — the old check read this"
        );
        assert!(
            is_concede_match(&f),
            "a real client concede must be recognised"
        );
    }

    /// The bare-carrier form stays accepted: the debug injector emits it and the
    /// cost is one comparison.
    #[test]
    fn the_bare_carrier_form_is_still_accepted() {
        assert!(is_concede_match(&[
            MARKER_S2C,
            GameMessageId::ConcedeMatch as u8
        ]));
    }

    /// The control, and the one that matters most: the OTHER carrier-0x36 frames
    /// the client sends constantly between rounds must NOT read as a concede.
    /// Widening the check until it matched would have ended matches at random.
    #[test]
    fn the_neighbouring_handshake_frames_are_not_concedes() {
        for (name, gmid) in [
            ("PlayerLoadoutReady", GameMessageId::PlayerLoadoutReady),
            (
                "LoadoutClientBackendSynchronized",
                GameMessageId::LoadoutClientBackendSynchronized,
            ),
            ("PlayerWelcome", GameMessageId::PlayerWelcome),
        ] {
            let mut w = NetDataWriter::new();
            w.int(0, 1)
                .byte(1, NetObjectType::Player as u8)
                .byte(2, NetRole::Authority as u8)
                .byte(3, gmid as u8);
            let f = frame(MSGTYPE_USERMESSAGE, w.finish());
            assert!(!is_concede_match(&f), "{name} must not read as a concede");
        }
    }

    /// A short or empty frame must not panic or match.
    #[test]
    fn a_truncated_frame_is_not_a_concede() {
        assert!(!is_concede_match(&[]));
        assert!(!is_concede_match(&[MARKER_S2C]));
    }
}

/// 2026-12-10, match 453b9faa: Flappety wore "Flappety's Dragonbone Cuirass", an
/// `itemClones` template only the iOS pack taught. Pogagoga's Android client got
/// it in the op54 opponent profile and never left Spawning. A clone flagged
/// `showToOthersAsBase` must reach opponents as its retail base; unflagged (the
/// default, and the cuirass now its packs are live) everyone sees the clone. The
/// owner's own views always keep the clone.
#[cfg(test)]
mod clone_shown_as_base_tests {
    use super::*;
    use blades_lib::game_data::newblades_content as nc;
    use std::collections::HashMap;

    const BASE: &str = "b0af182d-d15f-4fed-8be5-b09a3ee02eb2";
    const CLONE: &str = "d63185ce-5616-4eec-aa56-e9be159ca82a";
    const SWORD: &str = "03b1e366-3d2a-48b8-99f2-f06be005e207";

    fn shipped() -> nc::NewbladesContent {
        serde_json::from_str(include_str!(
            "../../../../deploy/static/newblades_content.json"
        ))
        .unwrap()
    }

    fn flag_on() -> HashMap<String, String> {
        HashMap::from([(CLONE.to_string(), BASE.to_string())])
    }

    /// `{"equippedItems":{slot:{...cuirass...}, slot2:{...retail sword...}}}`.
    fn equipped_with_cuirass() -> String {
        format!(
            r#"{{"equippedItems":{{"897a600c-91d6-4449-af09-173da88a907e":{{"id":"11111111-1111-4111-8111-111111111111","itemTemplateId":"{CLONE}","temperingLevel":5,"durability":650.0,"properties":{{}},"slot":"897a600c-91d6-4449-af09-173da88a907e"}},"e273a4d7-fb87-4f7e-8f1e-398be59afbcb":{{"id":"22222222-2222-4222-8222-222222222222","itemTemplateId":"{SWORD}","temperingLevel":5,"durability":650.0,"properties":{{}},"slot":"e273a4d7-fb87-4f7e-8f1e-398be59afbcb"}}}}}}"#
        )
    }

    /// The flag parses, defaults to false, and the shipped cuirass has it OFF
    /// (its Android + iOS packs are live): CONTROL for the tests below.
    #[test]
    fn the_flag_defaults_off_and_the_shipped_cuirass_is_shown_as_itself() {
        let reg = shipped();
        assert_eq!(
            reg.clone_bases()
                .get(&uuid::Uuid::parse_str(CLONE).unwrap())
                .map(|u| u.to_string()),
            Some(BASE.to_string()),
            "the shipped content declares this clone of this base"
        );
        assert!(
            !reg.shown_as_base().contains_key(CLONE),
            "the shipped cuirass is not flagged"
        );
        let flagged: nc::NewbladesContent = serde_json::from_str(&format!(
            r#"{{"content":[{{"id":"t","status":"live","itemClones":[{{"templateId":"{CLONE}","baseTemplateId":"{BASE}","name":"x","showToOthersAsBase":true}}]}}]}}"#
        ))
        .unwrap();
        assert_eq!(flagged.shown_as_base(), flag_on());
    }

    #[test]
    fn flag_on_the_opponent_gets_the_base_never_the_clone() {
        let eq = equipped_with_cuirass();
        let sent = nc::clones_as_base_in_json_with(&eq, &flag_on());
        assert!(
            !sent.contains(CLONE),
            "clone id leaked to the opponent: {sent}"
        );
        assert!(sent.contains(BASE), "base id missing: {sent}");
        // Nothing else changed: same length, and swapping back restores it exactly.
        assert_eq!(sent.len(), eq.len());
        assert_eq!(sent.replace(BASE, CLONE), eq);
        assert!(sent.contains(SWORD), "retail items untouched");
    }

    #[test]
    fn flag_off_everyone_gets_the_clone() {
        let eq = equipped_with_cuirass();
        let sent = nc::clones_as_base_in_json_with(&eq, &HashMap::new());
        assert_eq!(sent, eq.as_str());
        assert!(matches!(sent, std::borrow::Cow::Borrowed(_)));
    }

    /// The real op54 builder with the SHIPPED switches (cuirass flag off): the
    /// opponent sees the actual cuirass, byte for byte.
    #[test]
    fn the_op54_profile_with_shipped_data_carries_the_clone() {
        // The shared fixture (committed registry + test-only clones, through the
        // production loader): the switches are process-wide and first-call-wins,
        // so installing the shipped file alone here would starve the other clone
        // tests of their test-only clones.
        super::super::clone_registry_fixture::install();
        let eq = equipped_with_cuirass();
        let frame = player_profile(568, &eq, r#"{"id":"x","name":"Flappety"}"#, true);
        let nd = arena_proto::parse_netdata(&frame[2..]);
        assert_eq!(nd.string(4), Some(eq.as_str()));
    }

    /// The Happy Hour trophies (#731) ship flagged: until the packs that teach
    /// them are live on every platform, an opponent's op54 carries each one's
    /// retail Dragonbone-tier base, which every client knows, and never the clone.
    #[test]
    fn the_happy_hour_trophies_reach_opponents_as_their_bases() {
        use blades_lib::game_data::newblades_content::happy_hour_trophies as hh;
        let reg = shipped();
        let flagged = reg.shown_as_base();
        let bases = [
            (hh::HEROS_KNIFE, "03b1e366-3d2a-48b8-99f2-f06be005e207"),
            (hh::HEROS_CLAYMORE, "dad106ff-62e9-4d23-b7a7-e897b554bd5d"),
            (hh::HEROS_BLADE, "c4e077d7-2a55-4b4d-a5b8-bcec9121d3d6"),
            (hh::HEROS_HELM, "a7630f30-40c4-4485-afee-eeeb95fb397d"),
            (hh::CHAMPIONS_BREASTPLATE, BASE),
        ];
        for (clone, base) in bases {
            assert_eq!(
                flagged.get(clone).map(String::as_str),
                Some(base),
                "{clone}"
            );
        }
        // The real op54 builder with the process-wide switches (installed from
        // the shipped file, as at startup).
        // The shared fixture (committed registry + test-only clones, through the
        // production loader): the switches are process-wide and first-call-wins,
        // so installing the shipped file alone here would starve the other clone
        // tests of their test-only clones.
        super::super::clone_registry_fixture::install();
        let items: Vec<String> = bases
            .iter()
            .enumerate()
            .map(|(i, (clone, _))| {
                format!(
                    r#""00000000-0000-4000-8000-00000000000{i}":{{"id":"11111111-1111-4111-8111-11111111111{i}","itemTemplateId":"{clone}","temperingLevel":10,"durability":650.0,"properties":{{}},"arcaneTier":2,"slot":"00000000-0000-4000-8000-00000000000{i}"}}"#
                )
            })
            .collect();
        let eq = format!(r#"{{"equippedItems":{{{}}}}}"#, items.join(","));
        let frame = player_profile(568, &eq, r#"{"id":"x","name":"Arwald"}"#, false);
        let nd = arena_proto::parse_netdata(&frame[2..]);
        let sent = nd.string(4).unwrap();
        for (clone, base) in bases {
            assert!(
                !sent.contains(clone),
                "{clone} leaked to the opponent: {sent}"
            );
            assert!(sent.contains(base), "{base} missing: {sent}");
        }
        // The owner's own results card keeps every clone.
        let rj = results_json(
            "30581f3e-75f5-41cf-a309-653f9802b56b",
            r#"{"id":"30581f3e-75f5-41cf-a309-653f9802b56b","name":"Arwald"}"#,
            &eq,
            &MatchEndReward::default(),
            0,
        );
        for (clone, _) in bases {
            assert!(rj.contains(clone), "owner lost {clone}");
        }
    }

    /// The owner's own op49 card re-syncs their inventory loadout from the same
    /// blob: it must keep the real clone whatever the flag, or the owner's client
    /// would see the cuirass turn back into plain Dragonplate.
    #[test]
    fn the_owners_own_results_card_keeps_the_clone() {
        let eq = equipped_with_cuirass();
        let rj = results_json(
            "30581f3e-75f5-41cf-a309-653f9802b56b",
            r#"{"id":"30581f3e-75f5-41cf-a309-653f9802b56b","name":"Flappety"}"#,
            &eq,
            &MatchEndReward::default(),
            0,
        );
        assert!(rj.contains(CLONE), "owner lost their clone: {rj}");
        assert!(!rj.contains(BASE));
    }
}
