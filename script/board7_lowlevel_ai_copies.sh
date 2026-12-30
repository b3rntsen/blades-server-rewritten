#!/usr/bin/env bash
# Decision td-board7 (owner, 2026-12-29: "yes — just add them"): fill the
# level 10-27 hole in the arena AI pool with copies of real level 11-26 players.
#
# Before this, the 61 roster copies were 40 at level 50+, 8 at 40-49, 4 at 28-34
# and 9 below level 10: nobody at 10-27, so a level-20 player drew from the
# widest bracket step or the "nearest three" fallback (tracker #409).
#
# HOW: exactly the website's "Mimic as AI" checkbox for an arena-held alt — the
# server's own route `POST /…/dev/v1/ai-mimic/arena-alt` (server/src/ai_mimic_alt.rs).
# It COPIES the alt into a separate one-character account (`mimicUserId`, the
# website's `arenaAltMimicUserId(owner, alt)`, so each copy shows up checked on
# the owner's page), records that account in `arena_ai_copy_users` so every bot
# path names it "<name> (AI)", and lists the copy in `arena_ai_mimics`. The
# player's live row is only ever READ. Enabling an alt that already has a copy
# refreshes that copy (one roster entry), which is what happens to Eilla Vanel's
# level-5 copy here. Undo per character: the same route with "enabled": false,
# or the checkbox on the owner's page.
#
# Runs ON the arena box (127.0.0.1:8087 and the arena-db container), like
# script/testchar.sh. From a workstation:
#
#   ssh -i KEY ec2-user@HOST 'bash -s' < script/board7_lowlevel_ai_copies.sh            # dry run
#   ssh -i KEY ec2-user@HOST 'bash -s -- --apply' < script/board7_lowlevel_ai_copies.sh # apply
#
# The dry run is read-only (one read-only psql transaction per check). --apply
# re-runs every check and POSTs only for rows that pass; a row whose live name
# no longer matches, whose mimic account belongs to a player, or that has turned
# into a test character is skipped, never forced. The import token is read from
# /etc/newblades/arena.env with sudo and passed to curl on a pipe, never in argv.

set -euo pipefail

API="${ARENA_API:-http://127.0.0.1:8087}/blades.bgs.services/api/dev/v1"
ENV_FILE="${ARENA_ENV_FILE:-/etc/newblades/arena.env}"
APPLY=0
case "${1:-}" in
  --apply) APPLY=1 ;;
  "" | --dry-run) ;;
  *) echo "usage: $0 [--dry-run|--apply]" >&2; exit 2 ;;
esac

# name | level when chosen | owner's arena user | alt uuid | AI-copy account
# Chosen 2026-12-29 from prod (SELECT only): approved players, not staff, not
# Dagmar or her alts, not test or lock-child characters, seen on a device in
# the last ~2 weeks, presentable (appearance + gear), spread over 11-26 and over
# weapon/attribute builds. Levels move; the copy takes the alt's state at apply.
CANDIDATES=(
  "Zyrus|11|fb2ae5af-e3b6-5df4-981a-6571d3c67b54|b4226652-52ea-586b-9921-be10d6e417e6|555dcbc1-4a45-5b9c-a483-0b9cb1581885"
  "Tureduus Callid|12|5afd5577-45be-5c38-bdc3-28ee3ce3554b|07d2ee22-876b-5fac-9fd1-5c05928cabf5|0c05c400-1c4a-5abd-b787-54a017a6a1d1"
  "Sammy25|15|28b5aed4-67cf-50b7-b6e4-8cc55cd3e14a|704e4d48-e4ca-5744-bb13-c472302e9aac|70e4bdaf-f97f-5a1b-8f0b-9df5f484407c"
  "Diablo|16|0771dd50-d808-592c-8e6c-c94bf8ed9439|2360a15b-8ff0-5825-8048-c337d90b146b|92933a3f-1e6d-5c86-9866-e34e6d26a6f6"
  "Gh0sTRX|17|d2394a7a-1bba-59dd-a842-33a4f544e10a|1453b4e0-ea9b-4c36-be78-660d78a0fd82|6a104dfd-41f6-5789-badc-aa73c82b9a38"
  "Eilla Vanel|20|faad7e65-3b97-58b0-9818-878ac3b46047|d5c3fe94-3cc4-5129-8c7f-2da299c5ce16|23ac9ca6-70ff-53a1-8334-f21d712104e0"
  "Dodosister|22|b0de3a35-4b9a-5da0-b94a-17bef87d12ed|2c547bf6-6b3f-5ef0-8746-a8a3ca7f92f6|056ad96a-789d-5186-8600-457f2bba6465"
  "LtVictory|26|2eaea233-a86f-50c6-9c63-7eac10b0815b|23cdb426-c163-5689-ae43-18c2a1240b22|bd5e62dc-63da-5fe0-aaf7-43ce3582311f"
)

UUID_RE='^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'

psql_ro() {
  sudo -n docker exec arena-db psql -U blades -d blades -At -F '|' -v ON_ERROR_STOP=1 \
    -c 'SET default_transaction_read_only = on' -c "$1" </dev/null
}

token_header() {
  local t
  t="$(sudo -n sed -n 's/^ARENA_IMPORT_TOKEN=//p' "$ENV_FILE" | tr -d "\"'\r")"
  [[ -n "$t" ]] || { echo "error: ARENA_IMPORT_TOKEN not found in $ENV_FILE" >&2; exit 2; }
  printf 'X-Import-Token: %s\n' "$t"
}

# One row per candidate: live name, live level, presentable, test alt, mimic
# account state (none | copy | PLAYER), copy's current level (or -), listed.
check() { # owner alt mimic
  psql_ro "
    SELECT COALESCE(c.character->>'name', '<no live row>'),
           COALESCE(c.character->>'level', '-'),
           (COALESCE(c.data->'customization', '{}'::jsonb) <> '{}'::jsonb
            AND COALESCE(c.inventory->'loadout'->'equippedItems', '{}'::jsonb) <> '{}'::jsonb),
           EXISTS (SELECT 1 FROM test_characters t WHERE t.alt_uuid = '$2'),
           CASE WHEN NOT EXISTS (SELECT 1 FROM users WHERE id = '$3') THEN 'none'
                WHEN EXISTS (SELECT 1 FROM arena_ai_copy_users WHERE user_id = '$3') THEN 'copy'
                ELSE 'PLAYER' END,
           COALESCE((SELECT m.character->>'level' FROM characters m WHERE m.user_id = '$3'), '-'),
           EXISTS (SELECT 1 FROM characters m JOIN arena_ai_mimics a ON a.character_id = m.id
                    WHERE m.user_id = '$3')
      FROM (SELECT 1) one
      LEFT JOIN characters c ON c.user_id = '$1' AND c.source_alt_uuid = '$2';" | tail -n1
}

roster_shape() {
  psql_ro "
    SELECT CASE WHEN lv >= 50 THEN '50+' WHEN lv >= 40 THEN '40-49' WHEN lv >= 28 THEN '28-39'
                WHEN lv >= 10 THEN '10-27' ELSE '<10' END AS band, count(*)
      FROM (SELECT (c.character->>'level')::int AS lv
              FROM arena_ai_mimics m JOIN characters c ON c.id = m.character_id) r
     GROUP BY 1 ORDER BY min(lv) DESC;" | tail -n +2
}

echo "== AI roster by level band, before"
roster_shape
echo
[[ $APPLY -eq 1 ]] && echo "== APPLY" || echo "== DRY RUN (nothing is written; --apply to add)"
ok=0; skipped=0
for row in "${CANDIDATES[@]}"; do
  IFS='|' read -r name lv owner alt mimic <<<"$row"
  for u in "$owner" "$alt" "$mimic"; do [[ "$u" =~ $UUID_RE ]] || { echo "bad uuid in list: $u" >&2; exit 2; }; done
  IFS='|' read -r live_name live_lv presentable is_test acct copy_lv listed <<<"$(check "$owner" "$alt" "$mimic")"
  why=""
  [[ "$live_name" == "$name" ]] || why="live name is '$live_name', expected '$name'"
  [[ -z "$why" && "$presentable" != "t" ]] && why="not presentable (no appearance or no gear)"
  [[ -z "$why" && "$is_test" == "t" ]] && why="marked as a test character"
  [[ -z "$why" && "$acct" == "PLAYER" ]] && why="mimic account is a player's, not an AI copy's"
  if [[ -n "$why" ]]; then
    printf 'SKIP  %-16s %s\n' "$name" "$why"; skipped=$((skipped + 1)); continue
  fi
  verb="add"; [[ "$acct" == "copy" ]] && verb="refresh (copy at level $copy_lv, listed=$listed)"
  printf '%-5s %-16s level %-3s -> %s (AI)  [%s]\n' "OK" "$name" "$live_lv" "$name" "$verb"
  if [[ $APPLY -eq 1 ]]; then
    body="{\"ownerUserId\":\"$owner\",\"altUuid\":\"$alt\",\"mimicUserId\":\"$mimic\",\"enabled\":true}"
    out="$(curl -sS -X POST -H @<(token_header) -H 'Content-Type: application/json' \
      --data-binary "$body" </dev/null -w '\nHTTP %{http_code}' "$API/ai-mimic/arena-alt")" || out="curl failed"
    printf '      %s\n' "$(tr '\n' ' ' <<<"$out")"
    [[ "$(tail -n1 <<<"$out")" =~ ^HTTP\ 2[0-9][0-9]$ ]] || skipped=$((skipped + 1))
  fi
  ok=$((ok + 1))
done
echo
echo "== $ok eligible, $skipped skipped or failed"
if [[ $APPLY -eq 1 ]]; then
  echo "== AI roster by level band, after"
  roster_shape
fi
[[ $skipped -eq 0 ]]
