//! Retail's town-name rules, enforced on `POST …/towns/current/name`.
//!
//! The rule table is retail's `TownProperties._nameValidation` (a
//! `UserTextValidation`): its valid code-point ranges with its 507 invalid code
//! points taken back out, and a length of 3..=16 measured after trimming. It is
//! the same table client6 validates with (`client6/Assets/Scripts/Town/TownNameRules.cs`
//! in the capture repo, decoded from the retail bundle and `NameValidator.ValidateName`
//! in libil2cpp), written here the same way so the two can be diffed by eye.
//!
//! The refusals are retail's own rows of the client's `HttpErrorsHandling` table,
//! service 108 (TOWN), all HTTP 400:
//!
//! | code | error name                                | when                                   |
//! |------|-------------------------------------------|----------------------------------------|
//! | 500  | `TOWN_NAME_TOO_SHORT`                     | trimmed length < 3                     |
//! | 501  | `TOWN_NAME_TOO_LONG`                      | trimmed length > 16                    |
//! | 502  | `TOWN_NAME_OUT_OF_RANGE_CODE_POINT`       | a character in none of the ranges      |
//! | 503  | `TOWN_NAME_INVALID_CODE_POINT`            | in a range but on the invalid list     |
//! | 504  | `TOWN_NAME_PROFANITY_FILTER_CHECK_FAILED` | not produced: this server has no list  |
//!
//! The codes and statuses are the table's; the ORDER the server checked them in is
//! not observable (the capture corpus holds no refused name: its only two
//! `POST towns/current/name` were accepted, captures 6207 and 62998), so it follows
//! the client's reason order: too short, too long, then the first bad character.
//! The client's action for all five rows is `Ignore`, and the client never sends a
//! name its own validator refuses — so these only fire for a client that skips
//! the check (an old build, a script).

use actix_web::http::StatusCode;

use crate::BladeApiError;

/// Retail's TOWN service id (`HttpErrorsHandling` rows `108_*`).
pub(crate) const RETAIL_TOWN_SERVICE_ID: u64 = 108;

pub(crate) const MIN_LENGTH: usize = 3;
pub(crate) const MAX_LENGTH: usize = 16;

/// `_validCodePointRanges`, inclusive, in the asset's order.
const VALID_RANGES: &[(u32, u32)] = &[
    (32, 32),
    (39, 39),
    (45, 45),
    (48, 57),
    (65, 90),
    (95, 95),
    (97, 122),
    (192, 214),
    (216, 246),
    (248, 591),
    (1024, 1153),
    (1162, 1327),
];

/// `_invalidCodePoints` (507 entries in the asset), written as inclusive runs.
const INVALID_RUNS: &[(u32, u32)] = &[
    (0x100, 0x101),
    (0x10A, 0x10B),
    (0x110, 0x117),
    (0x11C, 0x11D),
    (0x120, 0x12F),
    (0x134, 0x140),
    (0x145, 0x146),
    (0x149, 0x149),
    (0x14C, 0x14F),
    (0x154, 0x157),
    (0x162, 0x163),
    (0x166, 0x16D),
    (0x172, 0x177),
    (0x17F, 0x190),
    (0x193, 0x24F),
    (0x400, 0x400),
    (0x402, 0x40F),
    (0x450, 0x450),
    (0x452, 0x481),
    (0x48A, 0x52F),
];

fn in_runs(runs: &[(u32, u32)], cp: u32) -> bool {
    runs.iter().any(|&(lo, hi)| (lo..=hi).contains(&cp))
}

/// Why a town name was refused, in retail's error-table terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TownNameRefusal {
    TooShort,
    TooLong,
    OutOfRangeCodePoint,
    InvalidCodePoint,
}

impl TownNameRefusal {
    pub(crate) fn error_code(self) -> u64 {
        match self {
            Self::TooShort => 500,
            Self::TooLong => 501,
            Self::OutOfRangeCodePoint => 502,
            Self::InvalidCodePoint => 503,
        }
    }

    pub(crate) fn to_api_error(self) -> BladeApiError {
        BladeApiError::new(
            StatusCode::BAD_REQUEST,
            RETAIL_TOWN_SERVICE_ID,
            self.error_code(),
        )
    }
}

/// `UserTextValidation.IsCharacterValid` for one UTF-16 unit's worth of character:
/// `None` when the character may appear in a town name.
fn character_refusal(ch: char) -> Option<TownNameRefusal> {
    let cp = ch as u32;
    if !in_runs(VALID_RANGES, cp) {
        Some(TownNameRefusal::OutOfRangeCodePoint)
    } else if in_runs(INVALID_RUNS, cp) {
        Some(TownNameRefusal::InvalidCodePoint)
    } else {
        None
    }
}

/// Validate a town name as posted (retail posts it untrimmed) and return the
/// name to store: the trimmed one.
///
/// Length is counted in UTF-16 units, as the client's `string.Length` does; every
/// valid character is in the BMP, so for an accepted name this equals the
/// character count. Storing the trimmed name is inferred — both captured names
/// had no surrounding spaces — but it is the string the client validated.
pub(crate) fn validate_town_name(name: &str) -> Result<&str, TownNameRefusal> {
    let trimmed = name.trim();
    let len = trimmed.encode_utf16().count();
    if len < MIN_LENGTH {
        return Err(TownNameRefusal::TooShort);
    }
    if len > MAX_LENGTH {
        return Err(TownNameRefusal::TooLong);
    }
    if let Some(refusal) = trimmed.chars().find_map(character_refusal) {
        return Err(refusal);
    }
    Ok(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use TownNameRefusal::*;
    use std::collections::BTreeSet;

    fn expand(runs: &[(u32, u32)]) -> BTreeSet<u32> {
        runs.iter().flat_map(|&(lo, hi)| lo..=hi).collect()
    }

    #[test]
    fn the_table_is_the_assets_507_invalid_points_inside_its_ranges() {
        let valid = expand(VALID_RANGES);
        let invalid = expand(INVALID_RUNS);
        assert_eq!(
            invalid.len(),
            507,
            "the asset lists 507 invalid code points"
        );
        assert!(
            invalid.is_subset(&valid),
            "every invalid point lies in a range"
        );
        assert_eq!(valid.difference(&invalid).count(), 253);
    }

    #[test]
    fn the_town_table_equals_the_character_name_table() {
        // Retail's TownProperties and CharacterTagData carry the same
        // _nameValidation; admin.rs already holds the character one as the
        // resulting whitelist. If one is edited, this says so.
        let town: BTreeSet<u32> = expand(VALID_RANGES)
            .difference(&expand(INVALID_RUNS))
            .copied()
            .collect();
        assert_eq!(town, expand(crate::admin::GAME_NAME_CHARS));
    }

    #[test]
    fn every_town_name_retail_served_is_accepted() {
        // All 10 distinct names of GET towns/current in the 2026-06-07 capture
        // snapshot (the 2 POST bodies, Gensokyo and Prkiland, among them) — the
        // same list client6's Newblades.Town.Tests runs.
        for name in [
            "Soladi",
            "Naver",
            "Gensokyo",
            "Seyda Neen",
            "Snowdonia",
            "Valh\u{00f6}ll",
            "Newblades",
            "Odesa",
            "Sacrifice",
            "Prkiland",
        ] {
            assert_eq!(validate_town_name(name), Ok(name), "{name:?}");
        }
    }

    #[test]
    fn boundaries_and_refusals_match_the_client() {
        let cases: &[(&str, Result<&str, TownNameRefusal>)] = &[
            ("Abc", Ok("Abc")),
            ("Ab", Err(TooShort)),
            ("", Err(TooShort)),
            ("  Ab  ", Err(TooShort)),
            ("  Abc  ", Ok("Abc")),
            ("Abcdefghijklmnop", Ok("Abcdefghijklmnop")),
            ("Abcdefghijklmnopq", Err(TooLong)),
            ("Under_score's-1 2", Err(TooLong)),
            ("O'Neil-Town_2", Ok("O'Neil-Town_2")),
            ("Bad#Name", Err(OutOfRangeCodePoint)),
            ("a!b!c?", Err(OutOfRangeCodePoint)),
            // reasons in the client's order: length before characters
            ("x#", Err(TooShort)),
            (
                "\u{00c0}\u{00d6}\u{00d8}\u{00f6}\u{00f8}",
                Ok("\u{00c0}\u{00d6}\u{00d8}\u{00f6}\u{00f8}"),
            ),
            ("A\u{00d7}B", Err(OutOfRangeCodePoint)), // × 215 sits between ranges
            ("A\u{00f7}B", Err(OutOfRangeCodePoint)), // ÷ 247 likewise
            ("Ab\u{0100}", Err(InvalidCodePoint)),    // in 248-591, on the list
            ("Ab\u{0102}", Ok("Ab\u{0102}")),
            (
                "\u{041c}\u{043e}\u{0441}\u{043a}\u{0432}\u{0430}",
                Ok("\u{041c}\u{043e}\u{0441}\u{043a}\u{0432}\u{0430}"),
            ),
            ("Ab\u{0400}", Err(InvalidCodePoint)),
            ("Ab\u{0401}", Ok("Ab\u{0401}")),
            ("Town\u{1F600}", Err(OutOfRangeCodePoint)), // emoji: surrogates in no range
            ("Tab\tName", Err(OutOfRangeCodePoint)),
            ("A\u{200F}bc", Err(OutOfRangeCodePoint)), // bidi mark
        ];
        for (name, want) in cases {
            assert_eq!(validate_town_name(name), *want, "{name:?}");
        }
    }

    #[test]
    fn an_emoji_counts_two_utf16_units_towards_the_maximum() {
        // 15 letters + one astral char is 17 UTF-16 units: too long, as the
        // client's string.Length says, before the character check.
        assert_eq!(validate_town_name("Abcdefghijklmno\u{1F600}"), Err(TooLong));
    }

    #[test]
    fn refusals_use_retails_town_error_rows() {
        let rows = [
            (TooShort, 500),
            (TooLong, 501),
            (OutOfRangeCodePoint, 502),
            (InvalidCodePoint, 503),
        ];
        for (refusal, code) in rows {
            let err = refusal.to_api_error();
            assert_eq!(err.service_id(), 108);
            assert_eq!(err.error_code(), code);
            assert_eq!(
                actix_web::ResponseError::status_code(&err),
                StatusCode::BAD_REQUEST
            );
        }
    }
}
