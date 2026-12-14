# Probe result: Google CalDAV v2 is not usable here

Run 2026-12-13 against `huyvu8051@gmail.com` from project
`opendiy-notioncal-gcal`, Calendar API enabled, app in Testing with that
address as a test user.

## What was measured

| request | `calendar.readonly` | `calendar.events` |
|---|---|---|
| REST `calendarList` | 200 | 403 — correct, this scope does not grant it |
| REST `events` on the calendar | 200, returns `nextPageToken` | **200** |
| CalDAV `PROPFIND .../events` | 403 | **403** |
| CalDAV `PROPFIND .../user` | 403 | **403** |
| CalDAV `OPTIONS` | 403, empty body | — |

Both scopes are **sensitive**, the free tier. Neither opens CalDAV.

The trailing slash was ruled out: the guide gives `.../caldav/v2/ID/events`
without one, and both spellings return 403.

## The measurement that settles it

```
PROPFIND .../events, no Authorization header      401
PROPFIND .../events, Bearer invalid               401
PROPFIND .../events, Bearer <valid events token>  403
```

401 for no credential and for a bad one; **403 for a good one**. Google parses
the token, accepts it, and then refuses the permission. That rules out a wrong
URL, a dead endpoint, or a malformed request — the refusal is about what the
token is allowed to do.

## What was deliberately not tested

The remaining candidate is the full `https://www.googleapis.com/auth/calendar`
scope, which Google classifies **restricted**.

It was not tested, on purpose. **The decision is the same either way:**

- if restricted opens CalDAV, then route A costs a CASA security assessment,
  which is paid, to reach a capability REST already provides for free;
- if it does not, CalDAV is simply unavailable.

Testing it would have meant granting full read/write over every calendar on the
account to a test app whose earlier credentials had already been exposed. That
is a worse trade than leaving one line of the explanation unwritten.

Unresolved and worth revisiting *only* if something else forces it open: whether
CalDAV behaves differently for a verified, published app. Nothing observed here
suggests it would, and the `Destination` enum makes adding a second adapter
cheap if it ever turns out otherwise.

## Consequence: route B, the REST API

`get()` in `ports.rs` promises to return the text the calendar already holds,
because for a CalDAV server the stored iCalendar *is* the artifact, and
rebuilding it from the few fields Notion keeps "would drop the recurrence rule,
the alarms and every X- property the writing client put there".

That reasoning does not transfer to Google. **Google stores JSON, not
iCalendar.** There is no richer text behind the API being destroyed by a
round-trip — synthesising iCalendar from Google's event resource loses only
what Google itself does not model, which Google would have discarded anyway.
The invariant protects a CalDAV server's stored text; Google has none to
protect.

So the Google adapter synthesises, and that is sound rather than a compromise —
but it must be written knowing *why* it is allowed to, because the same shortcut
against a real CalDAV server would be a data-loss bug.

What makes REST a good fit beyond that:

- `events.list` takes a `syncToken` and returns only what changed, which is
  exactly `Calendar::sync(collection, token)`. Confirmed present in the
  response (`nextPageToken` on a paged listing).
- `events` carry an `etag`, and writes accept `If-Match` — matching `put`'s
  signature without invention.
- deletions arrive as `status: "cancelled"` entries rather than vanishing,
  which is strictly better than the CalDAV case.

Known hazards to handle in the adapter: Google invalidates sync tokens with
`410 GONE` and the adapter must fall back to a full listing internally rather
than surfacing it; quota is **per project, shared across all users**, so one
busy tenant can starve the rest and pacing has to be per-user.
