// @generated automatically by Diesel CLI.

diesel::table! {
    arena_ai_mimic_control (singleton) {
        singleton -> Bool,
        managed -> Bool,
    }
}

diesel::table! {
    arena_ai_mimics (character_id) {
        character_id -> Uuid,
        enabled_at -> Timestamptz,
    }
}

diesel::table! {
    arena_credentials (username) {
        username -> Text,
        user_id -> Uuid,
        password_hash -> Text,
        created_at -> Int8,
        updated_at -> Int8,
    }
}

diesel::table! {
    arena_h2h_ratings (character_id, alt_key) {
        character_id -> Uuid,
        alt_key -> Uuid,
        rating -> Int4,
        wins -> Int4,
        losses -> Int4,
        ties -> Int4,
        matches -> Int4,
        last_match_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    arena_h2h_season_ratings (season_id, character_id, alt_key) {
        season_id -> Uuid,
        character_id -> Uuid,
        alt_key -> Uuid,
        rating -> Int4,
        wins -> Int4,
        losses -> Int4,
        ties -> Int4,
        matches -> Int4,
        last_match_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    arena_match_results (id) {
        id -> Uuid,
        character_id -> Uuid,
        opponent_character_id -> Nullable<Uuid>,
        game_session_id -> Nullable<Uuid>,
        win -> Bool,
        rounds_won -> Int4,
        rounds_lost -> Int4,
        gold -> Int8,
        character_xp -> Int8,
        trophy_delta -> Int8,
        trophies_after -> Int8,
        matchmaking_trophies_after -> Int8,
        arena -> Int4,
        arena_level -> Int4,
        chest_meter -> Int8,
        recorded_at -> Timestamptz,
        is_h2h -> Bool,
        /// The alt that played this match. NULL = recorded before alts were
        /// tracked; read as the alt live now.
        source_alt_uuid -> Nullable<Uuid>,
        /// d54: what the classic rule paid. NULL = `trophy_delta` is classic.
        classic_trophy_delta -> Nullable<Int8>,
        /// #660: the weapon template this side fought with. NULL = unknown.
        weapon_template_id -> Nullable<Uuid>,
    }
}

diesel::table! {
    arena_matches (ticket_id) {
        ticket_id -> Uuid,
        user_id -> Uuid,
        status -> Text,
        game_session_id -> Nullable<Uuid>,
        paired -> Bool,
        recorded_at -> Timestamptz,
        resolved_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    arena_ranking_config (id) {
        id -> Uuid,
        version -> Int4,
        config -> Jsonb,
        updated_by -> Nullable<Text>,
        updated_at -> Timestamptz,
        note -> Nullable<Text>,
    }
}

diesel::table! {
    arena_season_awards (id) {
        id -> Uuid,
        season_id -> Uuid,
        character_id -> Uuid,
        kind -> Text,
        rank -> Int4,
        tier -> Text,
        payload -> Jsonb,
        granted_at -> Nullable<Int8>,
        created_at -> Int8,
        /// The alt that earned this award. NULL = legacy, claimable by any alt.
        source_alt_uuid -> Nullable<Uuid>,
    }
}

diesel::table! {
    arena_season_guild_standings (season_id, guild_id) {
        season_id -> Uuid,
        guild_id -> Text,
        rank -> Int4,
        trophies -> Int8,
        members -> Int4,
        recorded_at -> Int8,
    }
}

diesel::table! {
    arena_season_standings (season_id, character_id) {
        season_id -> Uuid,
        character_id -> Uuid,
        rank -> Int4,
        trophies -> Int8,
        matches -> Int4,
        wins -> Int4,
        guild_id -> Nullable<Text>,
        recorded_at -> Int8,
        /// The alt this standing belongs to. NULL = legacy (pre alt tracking).
        source_alt_uuid -> Nullable<Uuid>,
    }
}

diesel::table! {
    arena_seasons (id) {
        id -> Uuid,
        number -> Int4,
        name -> Text,
        starts_at -> Int8,
        ends_at -> Int8,
        status -> Text,
        scoring -> Text,
        reset_rule -> Text,
        created_at -> Int8,
        ended_at -> Nullable<Int8>,
    }
}

diesel::table! {
    /// Snapshots of a character row taken before something overwrote it (#—,
    /// RonnieRaider's four lost days). See the migration for why.
    character_versions (id) {
        id -> Uuid,
        character_id -> Uuid,
        user_id -> Uuid,
        source_alt_uuid -> Nullable<Uuid>,
        name -> Text,
        level -> Int4,
        character -> Jsonb,
        data -> Jsonb,
        inventory -> Jsonb,
        wallet -> Jsonb,
        town -> Nullable<Jsonb>,
        server_state -> Jsonb,
        reason -> Text,
        saved_at -> Int8,
    }
}

diesel::table! {
    characters (id) {
        id -> Uuid,
        user_id -> Uuid,
        character -> Jsonb,
        data -> Jsonb,
        inventory -> Jsonb,
        wallet -> Jsonb,
        town -> Nullable<Jsonb>,
        server_state -> Jsonb,
        /// Which alt this row is a copy of. NULL for rows imported before
        /// alt tracking existed — treated as "unknown", never as a value.
        source_alt_uuid -> Nullable<Uuid>,
    }
}

diesel::table! {
    device_bindings (device_id) {
        device_id -> Text,
        user_id -> Nullable<Uuid>,
        platform -> Nullable<Text>,
        last_seen -> Timestamptz,
        bound_at -> Nullable<Timestamptz>,
        source_wg_ip -> Nullable<Text>,
        /// The alt this device last chose to play. Per-device because the
        /// binding row is per-device: two phones can each remember their own.
        active_alt_uuid -> Nullable<Uuid>,
    }
}

diesel::table! {
    event_completions (id) {
        id -> Uuid,
        character_id -> Uuid,
        event_id -> Uuid,
        completion_count -> Int4,
        last_completed_at -> Timestamp,
        created_at -> Timestamp,
    }
}

diesel::table! {
    event_dungeons (id) {
        id -> Uuid,
        character_id -> Uuid,
        event_id -> Uuid,
        dungeon_id -> Uuid,
        dungeon_state -> Nullable<Jsonb>,
        initial_state -> Nullable<Jsonb>,
        generated_data -> Jsonb,
        entered_at -> Timestamp,
        expires_at -> Nullable<Timestamp>,
        entry_count -> Int4,
        max_entries -> Int4,
    }
}

diesel::table! {
    free_for_all_grants (run_id, character_id) {
        run_id -> Uuid,
        character_id -> Uuid,
        gems -> Int8,
        granted_at -> Int8,
    }
}

diesel::table! {
    free_for_all_runs (id) {
        id -> Uuid,
        opens_at -> Int8,
        closes_at -> Int8,
        gems -> Int8,
        multiplier -> Int4,
        cadence -> Text,
        opened_by -> Nullable<Text>,
        note -> Nullable<Text>,
        created_at -> Int8,
    }
}

diesel::table! {
    /// One row per character that has had its character-creation allowance
    /// (#193). The primary key IS the idempotency guard — see the migration.
    character_creation_allowance (character_id) {
        character_id -> Uuid,
        currency_id -> Uuid,
        amount -> Int8,
        reason -> Text,
        granted_at -> Int8,
    }
}

diesel::table! {
    gift_overrides (gift_id) {
        gift_id -> Uuid,
        items -> Jsonb,
        chests -> Jsonb,
        start_time -> Int8,
        end_time -> Int8,
        claim_count_limit -> Int8,
        description -> Nullable<Text>,
        updated_at -> Int8,
        updated_by -> Nullable<Text>,
    }
}

diesel::table! {
    guild_applications (guild_id, user_id) {
        guild_id -> Text,
        user_id -> Uuid,
        character_id -> Uuid,
        state -> Text,
        creation_time -> Int8,
    }
}

diesel::table! {
    guild_exchanges (id) {
        id -> Text,
        guild_id -> Text,
        requester_user_id -> Uuid,
        requester_character_id -> Uuid,
        item_template_id -> Uuid,
        requested_amount -> Int8,
        max_donation_amount -> Int8,
        donations -> Jsonb,
        donation_sum -> Int8,
        creation_time -> Int8,
        redeemed -> Bool,
        redeemed_amount -> Int8,
        requester_alt_key -> Nullable<Uuid>,
    }
}

diesel::table! {
    guild_members (guild_id, user_id) {
        guild_id -> Text,
        user_id -> Uuid,
        character_id -> Uuid,
        rank -> Text,
        join_date -> Int8,
    }
}

diesel::table! {
    guild_messages (message_id) {
        message_id -> Text,
        guild_id -> Text,
        user_id -> Uuid,
        character_id -> Uuid,
        message_type -> Text,
        type_specific_data -> Jsonb,
        creation_time -> Int8,
    }
}

diesel::table! {
    guild_removals (guild_id, user_id) {
        guild_id -> Text,
        user_id -> Uuid,
        removed_at -> Int8,
        banned -> Bool,
    }
}

diesel::table! {
    guilds (id) {
        id -> Text,
        name -> Text,
        tag_id -> Text,
        guild_type -> Text,
        short_description -> Text,
        long_description -> Text,
        badge_icon_index -> Int4,
        region_index -> Int4,
        trophies -> Int8,
        created_at -> Int8,
        exchange_donation_count -> Int8,
        grandmaster_since -> Int8,
    }
}

diesel::table! {
    quests (id, character_id) {
        id -> Uuid,
        character_id -> Uuid,
        info -> Jsonb,
        generated_data -> Jsonb,
        dungeon_state -> Nullable<Jsonb>,
        initial_state -> Nullable<Jsonb>,
    }
}

diesel::table! {
    sessions (session_id) {
        session_id -> Uuid,
        user_id -> Uuid,
        secret_user_id -> Uuid,
        extra_secret -> Uuid,
        expires_at -> Timestamptz,
        authenticated_at -> Timestamptz,
    }
}

diesel::table! {
    users (id) {
        id -> Uuid,
        secret_id -> Uuid,
        data -> Jsonb,
    }
}

diesel::joinable!(arena_ai_mimics -> characters (character_id));
diesel::joinable!(arena_credentials -> users (user_id));
diesel::joinable!(arena_h2h_ratings -> characters (character_id));
diesel::joinable!(arena_h2h_season_ratings -> arena_seasons (season_id));
diesel::joinable!(arena_h2h_season_ratings -> characters (character_id));
diesel::joinable!(arena_match_results -> characters (character_id));
diesel::joinable!(arena_matches -> users (user_id));
diesel::joinable!(arena_season_awards -> arena_seasons (season_id));
diesel::joinable!(arena_season_guild_standings -> arena_seasons (season_id));
diesel::joinable!(arena_season_standings -> arena_seasons (season_id));
diesel::joinable!(characters -> users (user_id));
diesel::joinable!(device_bindings -> users (user_id));
diesel::joinable!(event_completions -> characters (character_id));
diesel::joinable!(event_dungeons -> characters (character_id));
diesel::joinable!(free_for_all_grants -> free_for_all_runs (run_id));
diesel::joinable!(quests -> characters (character_id));

diesel::allow_tables_to_appear_in_same_query!(
    arena_ai_mimic_control,
    arena_ai_mimics,
    arena_credentials,
    arena_h2h_ratings,
    arena_h2h_season_ratings,
    arena_match_results,
    arena_matches,
    arena_ranking_config,
    arena_season_awards,
    arena_season_guild_standings,
    arena_season_standings,
    arena_seasons,
    character_creation_allowance,
    character_versions,
    characters,
    device_bindings,
    event_completions,
    event_dungeons,
    free_for_all_grants,
    free_for_all_runs,
    gift_overrides,
    guild_applications,
    guild_exchanges,
    guild_members,
    guild_messages,
    guild_removals,
    guilds,
    quests,
    sessions,
    users,
);
