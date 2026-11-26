-- Runs in full on every process start, so every statement here is written to
-- be a no-op the second time. That is load-bearing, not tidiness: caldav-rs
-- shipped this file without `IF NOT EXISTS`, and its first deployment
-- crash-looped -- the process died on `relation already exists` before it
-- could serve anything, and restarted straight back into the same statement.
--
-- The caller runs this inside a transaction holding an advisory lock. That is
-- the other half: `CREATE TABLE IF NOT EXISTS` does *not* make a concurrent
-- loser wait, it lets both proceed and then fails one of them on a duplicate
-- pg_type entry. Idempotence alone does not survive two replicas booting
-- together.

-- One row per collection. The token is stored only after every change in the
-- batch it came with has been applied; see the note on `Store::set_token`.
CREATE TABLE IF NOT EXISTS sync_cursor (
    collection text PRIMARY KEY,
    token      text NOT NULL
);

-- What the bridge remembers about one event, keyed the way the bridge thinks
-- about events: a UID within a calendar. The Notion page id is nullable on
-- purpose -- a row in `creating` exists *before* the Notion call that would
-- give it one, which is what makes a crash mid-create recoverable rather than
-- an orphaned page nobody is tracking.
CREATE TABLE IF NOT EXISTS event_link (
    calendar_uri   text NOT NULL,
    href           text NOT NULL,
    uid            text NOT NULL,
    notion_page_id text,
    -- Mirrors `LinkState`. The constraint is a second line of defence behind
    -- the total mapping in `store.rs`: a value that is not one of these three
    -- cannot be decoded, so it should not be storable either.
    state          text NOT NULL
        CONSTRAINT event_link_state_known
        CHECK (state IN ('creating', 'linked', 'archived')),
    -- The ETag the bridge itself last wrote, for echo suppression.
    etag_we_wrote  text,
    notion_edited  timestamptz,
    PRIMARY KEY (calendar_uri, href),
    -- One UID per calendar, which CalDAV requires anyway: two resources
    -- sharing one is the `no-uid-conflict` precondition. Enforcing it here
    -- means the reverse lookup can never be ambiguous.
    UNIQUE (calendar_uri, uid)
);

-- The Notion-to-calendar direction arrives holding a page id and has to find
-- the link. Without this it is a sequential scan of every event the bridge
-- has ever seen.
CREATE INDEX IF NOT EXISTS event_link_page_idx
    ON event_link (notion_page_id);

-- Exactly one row, enforced rather than hoped for: `id` has only one legal
-- value, and the primary key allows only one row per value. A second row is a
-- constraint violation, not a silently ambiguous `SELECT`.
CREATE TABLE IF NOT EXISTS notion_target (
    id             int PRIMARY KEY DEFAULT 1
        CONSTRAINT notion_target_singleton CHECK (id = 1),
    -- Ids, never names: the 2025-09-03 API filters on property ids, which is
    -- what makes a user renaming a column survivable.
    data_source_id text NOT NULL,
    prop_title     text NOT NULL,
    prop_date      text NOT NULL,
    prop_notes     text NOT NULL,
    prop_location  text NOT NULL,
    prop_uid       text NOT NULL
);
