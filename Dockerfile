# =============================================================================
# homeCore — Core Server
# Alpine Linux — minimal, static-friendly runtime
# =============================================================================
#
# THIS IS NOT THE PUBLISHED IMAGE. It builds core from source, here, as a local
# convenience. The image on ghcr.io/homecore-io/hc-core is built by this repo's
# release.yml from `docker/Dockerfile.core`, against prebuilt musl binaries — a
# different recipe with a different layout (/homecore, not /opt/homecore) and a
# privilege-dropping entrypoint. (That file lived in homeCore-io/docker until
# 2026-08-01; it moved here so the recipe is versioned with the binary.)
#
# So do not treat a change here as changing what ships, and do not expect the
# base-image pin below to affect the released image. To run homeCore in
# containers, use the compose files in homeCore-io/docker; they wire hc-core
# together with hc-web, which serves the UI and proxies /api/v1 here.
#
# Build:
#   docker build -t homecore:latest .
#
# Run:
#   docker run -d \
#     -p 8080:8080 -p 1883:1883 \
#     -v ./config/homecore.toml:/opt/homecore/config/homecore.toml:ro \
#     -v homecore-data:/opt/homecore/data \
#     -v homecore-rules:/opt/homecore/rules \
#     -v homecore-logs:/opt/homecore/logs \
#     homecore:latest
#
# Volumes:
#   /opt/homecore/config   homecore.toml, modes.toml, profiles/
#   /opt/homecore/data     state.redb, history.db
#   /opt/homecore/rules    automation rule TOML files (hot-reloaded)
#   /opt/homecore/logs     rolling log files
#
# Ports:
#   8080   REST + WebSocket API
#   1883   Embedded MQTT broker
# =============================================================================

# -----------------------------------------------------------------------------
# Stage 1 — Build
# -----------------------------------------------------------------------------
# The Rust image comes from GitHub's registry: the Rust project publishes the
# official image there too, the same digest as on Docker Hub, and Docker Hub
# limits anonymous pulls. For Docker Hub's copy instead, build with
# --build-arg RUST_IMAGE=rust:1.100-alpine3.24@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915
ARG RUST_IMAGE=ghcr.io/rust-lang/rust:1.100-alpine3.24@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915
# alpine comes from Google's mirror of Docker Hub (mirror.gcr.io), the same
# image and digest, without Docker Hub's pull limits. For Docker Hub's copy,
# build with --build-arg ALPINE_IMAGE=alpine:3.25@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc
ARG ALPINE_IMAGE=mirror.gcr.io/library/alpine:3.25@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc
FROM ${RUST_IMAGE} AS builder

RUN apk upgrade --no-cache && apk add --no-cache musl-dev openssl-dev pkgconfig

WORKDIR /build

# Fetch dependencies before copying source for better layer caching.
#
# Every workspace member has to be here for cargo to load the workspace, even
# the ones this image doesn't build: the SDK and the plugins became members
# with the monorepo, and without them the build stopped at "failed to load
# manifest". `docker/Dockerfile.core` is the one releases use.
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
COPY homecore/ ./homecore/
COPY sdk/ ./sdk/
COPY runtime-host/ ./runtime-host/
COPY plugins/ ./plugins/

RUN cargo build --release --bin homecore --bin hc-cli

# -----------------------------------------------------------------------------
# Stage 2 — Runtime
# -----------------------------------------------------------------------------
FROM ${ALPINE_IMAGE}

# `apk upgrade` first pulls CVE patches for packages baked into the
# alpine:3.24 base since the upstream image was last rebuilt. Defense
# in depth — without this, `apk add --no-cache` only refreshes the
# named packages, leaving busybox/musl/etc. on the base's frozen
# versions.
RUN apk upgrade --no-cache && \
    apk add --no-cache \
        ca-certificates \
        libssl3 \
        tzdata \
        curl

# Non-root service user
RUN adduser -D -h /opt/homecore homecore

# Binary
COPY --from=builder /build/target/release/homecore /usr/local/bin/homecore
COPY --from=builder /build/target/release/hc-cli   /usr/local/bin/hc-cli
RUN chmod 755 /usr/local/bin/homecore /usr/local/bin/hc-cli

# Directory layout (data + logs are volumes; config and rules may be volumes or bind-mounts)
RUN mkdir -p \
        /opt/homecore/config/profiles \
        /opt/homecore/data \
        /opt/homecore/logs \
        /opt/homecore/rules/examples

# Baked-in defaults — overridden by mounted config at runtime
COPY config/homecore.toml.example  /opt/homecore/config/homecore.toml.example
COPY config/profiles/              /opt/homecore/config/profiles/
COPY rules/examples/               /opt/homecore/rules/examples/

RUN chown -R homecore:homecore /opt/homecore

USER homecore
WORKDIR /opt/homecore

VOLUME ["/opt/homecore/config", "/opt/homecore/data", "/opt/homecore/rules", "/opt/homecore/logs"]

EXPOSE 8080 1883

ENV HOMECORE_HOME=/opt/homecore \
    RUST_LOG=info

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -f http://localhost:8080/api/v1/health || exit 1

ENTRYPOINT ["homecore", "--home", "/opt/homecore"]
