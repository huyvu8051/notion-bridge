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

## Decisions

- **Delete** archives the Notion page rather than deleting it. Archiving is
  reversible.
- **Both sides edited** is last-writer-wins on the whole event, with the
  losing version written to the log so it is recoverable.
- **Notion is not the source of truth for the event**, only for the five
  fields above.

## Status

`src/types.rs` and `src/ports.rs` are the contract the rest is written
against. Implemented against it so far:

- `src/caldav.rs` -- the `Calendar` port over HTTP: `REPORT sync-collection`,
  `PUT`, `DELETE`, Basic auth, configured from `CALDAV_BASE_URL`,
  `CALDAV_USERNAME`, `CALDAV_PASSWORD` and `CALDAV_COLLECTION`.
- `src/sync.rs` -- the loop above, with the calendar, the store and the
  per-change handler as parameters, so the Notion side plugs into the handler
  and the tests fake both ends.

The Notion side and the mapping are not. Running the binary with the four
variables set watches the calendar and logs what changed; without them it
says so and stops.
