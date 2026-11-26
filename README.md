# notion-bridge

Keeps a CalDAV calendar and a Notion database saying the same thing.

## What it is

A CalDAV **client**, like the calendar app on a phone. It does not reach into
the server's database. It asks the server what changed, applies that to
Notion, and asks Notion what changed, applying that back.

```
Notion  <->  notion-bridge  <->  caldav-rs  <->  phone / webcaldav
                     (HTTP, as an ordinary client)
```

That boundary is the point. The server's schema stays the server's business,
the bridge can be restarted or redeployed without touching the calendar, and
the bridge gets exactly the guarantees a phone gets -- because it is using
the mechanism built for a phone.

## The loop

1. Ask the server: *what changed since this token?*
2. The server answers with a list, and a new token.
3. Apply each change to Notion.
4. **Only then** store the new token.

Step 4 is not an ordering detail. A token stored before the work is a change
lost at the next crash. Stored after, a crash replays the batch -- which is
harmless, because a sync report gives the *current state* of each resource
rather than a sequence of edits, so applying it twice lands in the same place.

## Echo

A change the bridge itself wrote comes back on the next sync looking like a
user edit. Pushed back to Notion it becomes another change, and so on.

The bridge records the ETag it wrote for each event. A change whose tag
matches is its own echo and is dropped. caldav-rs derives the ETag from the
content, so identical content means an identical tag and the loop converges
rather than running.

## The Notion side

The bridge creates the database itself, from a fixed template:

| Column | Type | From |
|---|---|---|
| Name | title | `SUMMARY` |
| Date | date (with time and end) | `DTSTART` → `DTEND` |
| Notes | rich_text | `DESCRIPTION` |
| Location | rich_text | `LOCATION` |
| CalDAV UID | rich_text | the key |

Notion has no way to lock a schema -- the UI "lock" is a soft one any editor
can flip, and the API has none at all. So the bridge does not rely on one:

- every column is addressed by **property id**, never by name, and an id
  survives the user renaming the column;
- a deleted column is put back on the next pass;
- added columns are left alone.

`CalDAV UID` is a column of its own rather than packed into another, because
it has to be *queryable*: after a crash mid-create, asking Notion "is there
already a page with this UID?" is the only way to avoid creating a second
one. The API has no idempotency key, so the UID becomes one.

Everything iCalendar can say and Notion cannot -- `RRULE`, `VALARM`,
`TRANSP`, `X-` properties -- stays on the CalDAV side, which keeps the
original text verbatim. The bridge edits that text rather than rebuilding it
from Notion, or every round trip would quietly delete a recurrence rule.

## Trying it without a Notion workspace

`cargo run --example dry_run` does one pass against a real calendar with
Notion replaced by a log line. It answers "what would the bridge do?" without
touching anyone's workspace, which is the question worth answering before
pointing it at a real one.

```
DATABASE_URL=postgres://…/bridge \
CALDAV_BASE_URL=http://127.0.0.1:8099 CALDAV_USERNAME=… CALDAV_PASSWORD=… \
CALDAV_COLLECTION=/calendars/you/work/ cargo run --example dry_run
```

Everything except the Notion calls is real in that run: the sync report, the
token, the store, the link rows.

## Decisions

- **Delete** archives the Notion page rather than deleting it. Archiving is
  reversible.
- **Both sides edited** is last-writer-wins on the whole event, with the
  losing version written to the log so it is recoverable.
- **Notion is not the source of truth for the event**, only for the five
  fields above.

## Storage

Three tables, in `migrations/0001_init.sql`: `sync_cursor` (the per-collection
token), `event_link` (one row per UID per calendar -- page id, state, the ETag
the bridge wrote, the last Notion edit), and `notion_target`, which holds the
data source id and the five property ids in exactly one row.

The migration runs in full on every process start, so every statement in it is
`IF NOT EXISTS` and the whole file runs inside a transaction holding a fixed
advisory lock. Both halves are needed: idempotence alone does not survive two
replicas booting together, because `CREATE TABLE IF NOT EXISTS` lets both
proceed and then fails one of them on a duplicate `pg_type` entry. A failed
migration is returned, never logged and continued.

Tests want a real Postgres and take a schema each, so they run in parallel:

```
PGPASSWORD=bench psql -h 127.0.0.1 -p 55432 -U postgres -c "CREATE DATABASE bridge_store"
DATABASE_URL=postgres://postgres:bench@127.0.0.1:55432/bridge_store cargo test
```

## Status

`src/types.rs` and `src/ports.rs` are the contract the rest is written
against. Implemented against it so far:

- `src/caldav.rs` -- the `Calendar` port over HTTP: `REPORT sync-collection`,
  `PUT`, `DELETE`, Basic auth, configured from `CALDAV_BASE_URL`,
  `CALDAV_USERNAME`, `CALDAV_PASSWORD` and `CALDAV_COLLECTION`.
- `src/sync.rs` -- the loop above, with the calendar, the store and the
  per-change handler as parameters, so the Notion side plugs into the handler
  and the tests fake both ends.
- `src/store.rs` -- `Store` over Postgres, with an idempotent migration.
- `src/notion.rs` -- the `Notion` port against the 2025-09-03 API, including
  creating the database from the template and reconciling its schema.

- `src/mapping.rs` -- iCalendar to the five fields and back, rewriting the
  original text in place rather than rebuilding it.
- `src/bridge.rs` -- the join: a change becomes a page, a deletion becomes an
  archive, and the echo is dropped.

Both directions run. What is left is deployment, and a decision about
whether 30 seconds of latency is worth a webhook.

## Why the Notion side polls

The calendar tells you what changed: you hand back a token and the server
answers "these, and here is your next token". Notion has no such thing. It
answers one question -- "which pages were edited after this timestamp?" -- so
the bridge keeps a watermark instead of a token.

That makes three things harder, and all three are in `pull_from_notion`:

- **The watermark is Notion's own value**, never this machine's clock. A
  local timestamp loses every page edited inside the clock skew, silently and
  permanently.
- **The window is walked back a few seconds before asking.** The docs say the
  comparison is made to millisecond precision but never say whether `after`
  includes the boundary, so rather than depend on the answer the overlap is
  absorbed by the work being idempotent. Re-reading a page costs a request;
  missing one is a change that never arrives and never surfaces as an error.
- **The echo comes back the other way too.** Writing a page changes its
  `last_edited_time`, so the next pass sees it. The guard needs no
  bookkeeping: if rewriting produces text the calendar already holds, nothing
  is written, so no new ETag is minted and there is nothing to echo.

Notion does have webhooks. They are not a replacement for this loop, for one
reason that outweighs the latency: nothing in the docs promises delivery or
retries, and the bridge is not running during a redeploy. A change delivered
then is simply gone, with nothing to detect it by. A webhook is worth adding
later as a knock on the door -- "run a pass now" -- never as the only path.
