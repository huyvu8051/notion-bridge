# Working on this repo

## Never touch notion-caldav-saas

A different service, with paying customers, which also speaks CalDAV to
Notion. This repo is a separate experiment. Do not send it requests, do not
change its code, do not migrate anything to or from it.

Its source is worth *reading*: `parse_ics_to_page_info` and the UID mapping
there already work against real Notion data, and porting beats rewriting.

## Never write to a real Notion workspace unprompted

Creating a database, a page, or a property in someone's workspace is a change
to their data. Build against the documented API and test with constructed
responses. A live call happens only when the user asks for one, with a
workspace they nominated.

## Do not benchmark

Only when something is actually slow. Cite a number that already exists
rather than reproducing it.

## Verify behaviour

Never report a fix as working without running the thing that proves it.
`cargo test`, `cargo fmt`, `cargo clippy --all-targets -- -D warnings` all
clean before anything is called done.

## The Notion API is the 2025-09-03 one

Databases and data sources were split in that version. Queries go to
`POST /v1/data_sources/{data_source_id}/query`, not to a database id. Filters
accept property **ids**, which is what makes renaming survivable.
