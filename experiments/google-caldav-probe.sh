#!/bin/sh
# Does Google CalDAV v2 support RFC 6578 sync-collection?
#
# This decides the shape of the Google adapter, so it gets answered by asking
# Google rather than by reading Google's documentation.
#
# `trait Calendar::sync(collection, token)` is built on a sync-token: the
# caller hands back what it got last time and receives only what changed. If
# Google CalDAV serves that, `caldav.rs` is reusable almost whole and the
# adapter is an authentication change. If it does not, the adapter has to fall
# back to a time-ranged calendar-query every poll -- and at that point the REST
# API becomes worth reconsidering, despite it meaning `get()` has to synthesise
# iCalendar from JSON, which is exactly the "rebuilding from a handful of
# fields" that ports.rs warns loses data silently.
#
# Read-only on purpose. No event is created, modified or deleted. A probe that
# writes into somebody's real calendar is a change to their data.
#
# Usage:
#   GOOGLE_TOKEN=ya29....  CALENDAR_ID=you@gmail.com  sh google-caldav-probe.sh
#
# A token with calendar.readonly is enough. See the README section this script
# is referenced from for how to mint one without going through verification.
set -eu

: "${GOOGLE_TOKEN:?set GOOGLE_TOKEN to an OAuth access token}"
: "${CALENDAR_ID:?set CALENDAR_ID, e.g. your gmail address or a calendar id}"

BASE="https://apidata.googleusercontent.com/caldav/v2/${CALENDAR_ID}/events/"
AUTH="Authorization: Bearer ${GOOGLE_TOKEN}"

say() { printf '\n== %s ==\n' "$1"; }

say "1. OPTIONS -- what does it admit to supporting"
# The DAV: response header is where a server lists its compliance classes.
# `calendar-access` means CalDAV at all; `sync-collection` or a DAV: class
# mentioning it is the thing being looked for.
curl -sS -i -X OPTIONS "$BASE" -H "$AUTH" 2>&1 | sed -n '1p;/^[Dd][Aa][Vv]:/p;/^[Aa]llow:/p'

say "2. PROPFIND supported-report-set -- the authoritative list"
# A server that implements sync-collection is required to advertise it here.
# This is the single most informative request in the script.
curl -sS -X PROPFIND "$BASE" -H "$AUTH" -H 'Depth: 0' \
  -H 'Content-Type: application/xml' --data '<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop>
  <d:supported-report-set/>
  <d:sync-token/>
  <d:resourcetype/>
</d:prop></d:propfind>' 2>&1 | tr '>' '>\n' | grep -iE 'report|sync-token|error|status|href' | head -30

say "3. REPORT sync-collection with an empty token -- does it actually work"
# Advertising and implementing are different claims. An empty <sync-token/>
# asks for everything plus a token to resume from; a server that answers this
# with a token is one the existing sync loop can drive unchanged.
curl -sS -X REPORT "$BASE" -H "$AUTH" -H 'Depth: 1' \
  -H 'Content-Type: application/xml' --data '<?xml version="1.0" encoding="utf-8"?>
<d:sync-collection xmlns:d="DAV:">
  <d:sync-token/>
  <d:sync-level>1</d:sync-level>
  <d:prop><d:getetag/></d:prop>
</d:sync-collection>' 2>&1 | head -c 1200

printf '\n\n== read this as ==\n'
printf '  a <sync-token> in step 3   -> route A: reuse caldav.rs, swap auth\n'
printf '  403/501/no sync-token      -> route A degrades to calendar-query polling;\n'
printf '                                weigh against the REST API before committing\n'
