# The borgd image for a Borg an organization hosts for one person (see
# docs/hosted.md). One process, the daemon with its web UI embedded, run as a
# non-root user on a read-only root filesystem; the home is a volume.
#
# The same image is the Borg's sandbox: run with borg-sandboxd as the command,
# it is the separate machine the Borg's file and shell tools run on. That is
# what the interpreters below are for; borgd itself runs none of them.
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
    cargo build --locked --release --bin borgd --bin borg-sandboxd \
 && install -D target/release/borgd /out/borgd \
 && install -D target/release/borg-sandboxd /out/borg-sandboxd

FROM ${RUNTIME_IMAGE}
# The base's own packages take the distribution's security updates at build
# time: a platform's registry refuses an image with a fixable HIGH, and the
# slim base lags the archive by days.
RUN apt-get update -qq \
 && apt-get upgrade -y -qq \
 && apt-get install -y -qq --no-install-recommends ca-certificates libdbus-1-3 libasound2 \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir -p /data && chown 65532:65532 /data
# What a sandbox can run. It has no network, so nothing can be installed
# later: what the model may reach for has to be here already.
# The font tools matplotlib needs name a symbolic-maths package they use for
# one optional pen only. It brings an mpmath with a fixable HIGH that this
# distribution has no fix for, which a platform's registry refuses, so both
# are taken out again.
RUN apt-get update -qq \
 && apt-get install -y -qq --no-install-recommends \
      git jq zip unzip sqlite3 fonts-dejavu-core nodejs \
      python3 python3-numpy python3-pandas python3-matplotlib python3-reportlab \
      python3-openpyxl python3-docx python3-pil python3-jinja2 python3-markdown \
 && dpkg --purge --force-depends python3-sympy python3-mpmath \
 && rm -rf /var/lib/apt/lists/* \
 && ln -s /usr/bin/python3 /usr/local/bin/python \
 && mkdir -p /workspace && chown 65532:65532 /workspace
COPY --from=build /out/borgd /usr/local/bin/borgd
COPY --from=build /out/borg-sandboxd /usr/local/bin/borg-sandboxd
USER 65532:65532
ENV BORG_HOME=/data/home \
    HOME=/data
WORKDIR /data
VOLUME ["/data"]
EXPOSE 7842
ENTRYPOINT ["/usr/local/bin/borgd"]
