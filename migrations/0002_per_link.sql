-- Makes the bridge able to serve more than one calendar.
--
-- Idempotent like 0001, and for the same reason: it runs in full on every
-- process start.

-- `notion_target` was a singleton -- literally:
--
--     id int PRIMARY KEY DEFAULT 1
--         CONSTRAINT notion_target_singleton CHECK (id = 1)
--
-- which is a statement in SQL that exactly one Notion database exists. The
-- column is what the bridge keys everything else on already: `sync_cursor`
-- is keyed by collection and `event_link` by (calendar_uri, href), so this
-- table was the only thing standing in the way.
ALTER TABLE notion_target ADD COLUMN IF NOT EXISTS calendar_uri text;

-- Dropped in this order: the CHECK first, because it is what forbids a second
-- row, and the primary key after, because `id` stops being the identity.
ALTER TABLE notion_target DROP CONSTRAINT IF EXISTS notion_target_singleton;
ALTER TABLE notion_target DROP CONSTRAINT IF EXISTS notion_target_pkey;

-- And `id` goes entirely. Dropping a PRIMARY KEY in Postgres leaves the
-- column's NOT NULL in place, so merely removing the constraint and the
-- default produced a column every insert had to supply and no code did --
-- `null value in column "id" violates not-null constraint`, on the first
-- write after the migration. The column meant "the single row"; there is no
-- single row now.
ALTER TABLE notion_target DROP COLUMN IF EXISTS id;

-- The new identity. Not `NOT NULL` yet: the row this table already holds has
-- no calendar_uri, and the collection it belongs to lives in an environment
-- variable, which SQL cannot read. `adopt_legacy_target` in store.rs fills it
-- in at startup and logs that it did; the column can be tightened once no
-- deployment has a NULL left.
CREATE UNIQUE INDEX IF NOT EXISTS notion_target_calendar_uri_key
    ON notion_target (calendar_uri);
