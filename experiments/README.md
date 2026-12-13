# Probes

Questions answered by asking the service, not by reading its documentation.

## `google-caldav-probe.sh`

**Question:** does Google CalDAV v2 implement RFC 6578 `sync-collection`?

It decides the shape of the Google Calendar adapter:

| answer | consequence |
|---|---|
| serves a `sync-token` | `caldav.rs` is reusable nearly whole; the adapter becomes an authentication change (bearer instead of basic) |
| does not | every poll falls back to a time-ranged `calendar-query`; at that cost the REST API is worth reconsidering, even though it forces `get()` to synthesise iCalendar from JSON |

That second row matters more than it looks. `ports.rs` is explicit that a write
is an *edit to the text the calendar already holds*, because rebuilding an
event from the few fields Notion keeps "would drop the recurrence rule, the
alarms and every X- property the writing client put there". Google's REST API
stores JSON, not iCalendar, so a REST adapter has to reconstruct — which is the
thing that invariant exists to prevent. Route A is preferred on those grounds
and the probe exists to find out whether it is available.

The probe is **read-only**. Nothing is created, modified or deleted.

### Getting a token without going through verification

Verification is only needed to go past 100 users. A single test user needs
none of it:

1. Google Cloud Console → new project → **API Library** → enable **Google
   Calendar API**.
2. **OAuth consent screen** → User Type **External** → leave it in **Testing**
   → under *Test users*, add your own Google address. An app in Testing shows
   the unverified warning and works anyway for the users listed there.
3. Add scope `https://www.googleapis.com/auth/calendar.readonly` — read-only is
   all this probe needs, so nothing on the account is at risk.
4. **Credentials** → Create credentials → **OAuth client ID** → *Web
   application* → add `https://developers.google.com/oauthplayground` as an
   authorised redirect URI.
5. [OAuth 2.0 Playground](https://developers.google.com/oauthplayground) → gear
   icon → *Use your own OAuth credentials* → paste the client id and secret →
   select the Calendar readonly scope → authorise → **Exchange authorization
   code for tokens** → copy the access token.

```sh
GOOGLE_TOKEN=ya29.... CALENDAR_ID=you@gmail.com sh google-caldav-probe.sh
```

Access tokens last an hour, which is longer than the probe takes.
