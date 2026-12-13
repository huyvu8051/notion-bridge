# Google Cloud setup for the Calendar work

What exists, why it was done that way, and how to rebuild it. Set up 2026-12-14.

## The project

| | |
|---|---|
| Name | `notioncal-google` |
| **Project ID** | **`opendiy-notioncal-gcal`** |
| Organization | none |
| Billing | none, and none needed |

The ID is not the name because **project IDs are globally unique across all of
Google Cloud**, not just your account — `notioncal-google` was already taken by
somebody. Worse, the console does not say so until *after* you press Create: the
first attempt simply returned to the project list having done nothing, and only
the second showed `Project ID is not available`. If a project seems not to have
been created, that is the first thing to check.

## Why a separate project rather than `opendiy`

`opendiy` carries the Keycloak client that notion-caldav-saas uses for Google
sign-in — paying customers. Sharing a project would have meant:

- **A shared, unresettable user cap.** The console is explicit: *"The user cap
  applies over the entire lifetime of the project, and it cannot be reset or
  changed."* Development burns slots on every test account, permanently.
- **One `Back to testing` button away from an outage.** Publishing status is
  per-project. Flipping it during calendar work would restrict *every* client in
  the project to listed test users, breaking production Google sign-in.
- **A messier verification story.** Review covers the whole consent screen. A
  project doing SSO for one product and calendar sync for another invites the
  back-and-forth that turns a 5-day review into a 3-month one.

Worth recording what turned out *not* to be a risk: `opendiy`'s Data Access page
lists **no** sensitive or restricted scopes, so its Keycloak sign-in never
consumed the cap and never would have. The reasons above stand on their own.

## What was configured

**Calendar API** enabled on `opendiy-notioncal-gcal`. (It had also been enabled
on `opendiy` earlier by hand — harmless, unused, and not where the work lives.)

**OAuth consent screen** (Google Auth Platform → Branding / Audience):

| | |
|---|---|
| App name | `NotionCal` |
| User support email | `huyvu8051@gmail.com` |
| Developer contact | `huyvu8051@gmail.com` |
| User type | External |
| Publishing status | **Testing** |
| Test user | `huyvu8051@gmail.com` |
| User cap | 1 of 100 |

Personal address throughout, deliberately — never the work one.

**Scope** (Data Access): `https://www.googleapis.com/auth/calendar.readonly`,
which the console files under **sensitive**, as expected. Read-only is all the
probe needs, so nothing on the account is at risk from running it.

**OAuth client**: `caldav-probe (OAuth Playground)`, type *Web application*,
authorised redirect URI `https://developers.google.com/oauthplayground`.

## Getting a token

1. [OAuth 2.0 Playground](https://developers.google.com/oauthplayground) → gear
   icon → *Use your own OAuth credentials* → paste the client id and secret from
   the client above.
2. Select `https://www.googleapis.com/auth/calendar.readonly` → Authorize.
3. *Exchange authorization code for tokens* → copy the access token.

```sh
GOOGLE_TOKEN=ya29.... CALENDAR_ID=huyvu8051@gmail.com sh google-caldav-probe.sh
```

Access tokens last an hour. In **Testing** status refresh tokens expire after
seven days, which does not matter for a probe but will once there is a service.

## Cost

None, within any plausible horizon. From Google's
[quota page](https://developers.google.com/workspace/calendar/api/guides/quota):
the Standard Tier is enabled by default and *"never produces charges on a Google
Cloud bill"*, at 10,000 requests per minute per project and 600 per minute per
user. No billing account is required. Paid Scaled Tier charges begin
**2027-04-01** and only above **1,000,000 requests per day**.

Verification for *sensitive* scopes is also free. Only *restricted* scopes drag
in the paid CASA security assessment — which is why
`calendar.app.created`, despite sounding like the narrowest option, is the one
to avoid. See `notion/calendar-sync.md` in the market-research repo.

## To rebuild from nothing

1. New project — expect to need a globally unique id, and check the project list
   afterwards rather than trusting the button.
2. API Library → enable **Google Calendar API**.
3. Google Auth Platform → **Get started** → app name, support email, **External**,
   contact email. The last step requires agreeing to the Google API Services:
   User Data Policy, which is a decision for a person, not for tooling.
4. Audience → **Add users** → the test account. Without this, Testing status
   refuses every authorization.
5. Data Access → **Add or remove scopes** → paste the scope URL into *Manually
   add scopes* → *Add to table* → tick → **Update** → **Save**. Pasting is far
   quicker than hunting through the 49-row list.
6. Clients → **Create client** → Web application → add the playground redirect URI.
