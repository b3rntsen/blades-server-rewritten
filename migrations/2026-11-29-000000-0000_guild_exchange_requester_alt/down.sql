-- Drops the per-alt scoping of guild exchange requests (#667); every request
-- is then shared by the account's alts again.
ALTER TABLE guild_exchanges DROP COLUMN IF EXISTS requester_alt_key;
