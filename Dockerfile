# cargo-chef so a dependency-only layer survives source edits. Without it
# every push recompiles sqlx, reqwest and the caldav-rs git dependency from
# scratch -- minutes a time.
# `-bookworm`, not the bare `latest-rust-1`, and this is load-bearing. That
# tag is rolling: it moved to a trixie base (glibc 2.38) while the runtime
# stage below stayed on bookworm-slim (glibc 2.36). The build keeps
# succeeding; the binary then dies at startup with
#   libc.so.6: version `GLIBC_2.38' not found
# which is why one caldav replica sat in CrashLoopBackOff on an image whose
# sibling, built before the tag moved, ran fine. Pin the Debian base so the
# builder and the runtime cannot drift apart; the Rust version stays rolling.
FROM lukemathwalker/cargo-chef:latest-rust-1-bookworm AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# The recipe carries the `caldav-rs` git dependency the same way it carries
# the crates.io ones, so this layer fetches and compiles it too, and a source
# edit still hits the cache.
#
# Nothing has to be configured for that to work: a `docker build` RUN has
# network by default, the repository is public, and the dependency is
# declared over HTTPS rather than ssh, so cargo needs no credentials, no
# ssh-agent forwarding and no `[source]` replacement in a config.toml. The
# build does, however, need outbound network to github.com as well as to
# crates.io -- a `--network=none` build or an air-gapped runner fails here and
# nowhere else.
#
# What pins the dependency is Cargo.lock, which records the exact commit
# (34ee76a when this was written). That file is committed deliberately:
# without it every rebuild would take whatever caldav-rs's `main` happened to
# be that morning, and the iCalendar parser -- the one the bridge shares with
# the server precisely so the two cannot disagree -- would change underneath
# an unrelated deploy.
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release --bin notion-bridge

# Debian rather than distroless or alpine, matching caldav-rs: sqlx links
# against the system TLS stack, and musl's allocator is markedly slower.
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
# One file is the whole runtime image. `migrations/0001_init.sql` is not
# copied because it is not read at runtime: `store.rs` pulls it in with
# `include_str!`, so the schema travels inside the binary and cannot drift
# from the code that expects it.
COPY --from=builder /app/target/release/notion-bridge /usr/local/bin/notion-bridge
# Not root. This process holds a Notion integration token and a CalDAV
# password; there is nothing it does that wants uid 0.
RUN useradd --system --uid 10001 bridge
USER 10001
# No EXPOSE and no port: the bridge listens on nothing. It is a client of
# both sides -- it polls caldav-rs and it polls Notion -- so there is no
# socket to publish and nothing for a probe to ask.
ENTRYPOINT ["/usr/local/bin/notion-bridge"]
