# The borgd image for a Borg an organization hosts for one person (see
# docs/hosted.md). One process, the daemon with its web UI embedded, run as a
# non-root user on a read-only root filesystem; the home is a volume.
#
# Base images are arguments so a platform can build on its own mirrors.
ARG BUN_IMAGE=oven/bun:1.3
ARG RUST_IMAGE=rust:1.97.1-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim

FROM ${BUN_IMAGE} AS web
WORKDIR /src
COPY package.json bun.lock ./
COPY apps ./apps
COPY packages ./packages
RUN bun install --frozen-lockfile && bun run --cwd apps/web build && test -f apps/web/dist/index.html

FROM ${RUST_IMAGE} AS build
RUN apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends protobuf-compiler cmake libdbus-1-dev libasound2-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# borgd embeds apps/web/dist at compile time, so the bundle goes in first.
COPY --from=web /src/apps/web/dist ./apps/web/dist
# Release only: a debug build of the embed reads the bundle from this stage's
# disk at run time, and the image would serve "web UI not bundled".
# No cache mount on target/: cargo decides freshness by mtime, and a target
# directory kept across builds shipped a binary older than the source it was
# built from. Only the downloaded crates are cached.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo build --locked --release --bin borgd \
 && install -D target/release/borgd /out/borgd

FROM ${RUNTIME_IMAGE}
# The base's own packages take the distribution's security updates at build
# time: a platform's registry refuses an image with a fixable HIGH, and the
# slim base lags the archive by days.
RUN apt-get update -qq \
 && apt-get upgrade -y -qq \
 && apt-get install -y -qq --no-install-recommends ca-certificates libdbus-1-3 libasound2 \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /data && chown 65532:65532 /data
COPY --from=build /out/borgd /usr/local/bin/borgd
USER 65532:65532
ENV BORG_HOME=/data/home \
    HOME=/data
WORKDIR /data
VOLUME ["/data"]
EXPOSE 7842
ENTRYPOINT ["/usr/local/bin/borgd"]
