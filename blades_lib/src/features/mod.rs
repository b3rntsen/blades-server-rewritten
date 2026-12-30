//! Pure gameplay logic for the town/RPG features, one module per feature. Each
//! `apply_*`/`can_*` function takes static definitions + the player's wallet /
//! inventory / character / server-state and returns the outcome, with no DB or HTTP
//! involved — so it is exhaustively unit-testable against captured fixtures. The
//! server handlers are thin: load → call these → persist → serialize.

pub mod abyss_kill_score;
pub mod abyss_rewards;
pub mod abyss_smithing;
pub mod beginner_economy;
pub mod challenges;
pub mod character_ops;
pub mod chest_autosell;
pub mod chest_soul_gems;
pub mod chests;
pub mod craft_inputs;
pub mod daily_reward;
pub mod december_2026;
pub mod dialogue_gifts;
pub mod decoration_prestige;
pub mod event_materials;
pub mod free_for_all;
pub mod game_events;
pub mod gift_capacity;
pub mod hidden_items;
pub mod new_year_backpack;
pub mod gifts;
pub mod global_shop;
pub mod high_level_materials;
pub mod jewelry_grades;
pub mod legendary_gear;
pub mod level_up;
pub mod loot_level;
pub mod merchant;
pub mod recipe_durations;
pub mod recipe_outputs;
pub mod repair;
pub mod revive;
pub mod salvage;
pub mod sigil_grades;
pub mod smithing_inputs;
pub mod store_bundles;
pub mod supporter_agents;
pub mod tempering_inputs;
