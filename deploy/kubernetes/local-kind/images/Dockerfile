# syntax=docker/dockerfile:1
ARG RUST_VERSION
FROM node:22.19.0-bookworm-slim AS console
WORKDIR /workspace/apps/desktop
COPY source/apps/desktop/package.json source/apps/desktop/package-lock.json ./
RUN npm ci
COPY source/ /workspace/
RUN npm run build \
    && cd dist \
    && test -s index.html \
    && unsupported="$(find . ! -type d ! -type f -print -quit)" \
    && test -z "$unsupported" \
    && find . -type d -exec chmod 0755 {} + \
    && find . -type f -exec chmod 0644 {} + \
    && find . -type f -exec sha256sum {} + > /console.sha256

FROM rust:${RUST_VERSION}-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
      cmake clang pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
COPY source/ ./
ARG SOURCE_SHA
ARG TARGETARCH
ENV HIROUTE_BUILD_SOURCE_SHA=$SOURCE_SHA CARGO_BUILD_JOBS=4
RUN case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-gnu ;; \
      arm64) target=aarch64-unknown-linux-gnu ;; \
      *) exit 1 ;; \
    esac \
    && test "$(rustc -vV | sed -n 's/^host: //p')" = "$target"

FROM build AS management-binaries
RUN mkdir -p /out/management \
    && cargo build --locked --release -p hiroute-daemon --bin hirouted \
    && install -m 0755 target/release/hirouted /out/management/hirouted \
    && cargo build --locked --release -p hiroute-cli --bin hiroute \
    && install -m 0755 target/release/hiroute /out/management/hiroute \
    && cargo build --locked --release -p hiroute-management-storage --bin hiroute-management-db \
    && install -m 0755 target/release/hiroute-management-db /out/management/hiroute-management-db \
    && cd /out/management \
    && sha256sum hirouted hiroute hiroute-management-db > /out/binaries.sha256

FROM build AS gateway-binaries
RUN mkdir -p /out/gateway \
    && cargo build --locked --release -p hiroute-gateway --bin hirouted \
    && install -m 0755 target/release/hirouted /out/gateway/hirouted \
    && cd /out/gateway \
    && sha256sum hirouted > /out/binaries.sha256

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl libgcc-s1 libstdc++6 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 hiroute \
    && useradd --uid 10001 --gid 10001 --create-home --home-dir /home/hiroute hiroute \
    && chmod 0700 /home/hiroute \
    && install -d -m 0755 /opt/hiroute /usr/local/share/hiroute
ENV HOME=/home/hiroute
WORKDIR /opt/hiroute
USER 10001:10001

FROM runtime AS management
ARG SOURCE_SHA
LABEL org.opencontainers.image.revision=$SOURCE_SHA org.hiroute.console.revision=$SOURCE_SHA
COPY --from=management-binaries /out/management/ /usr/local/bin/
COPY --from=management-binaries --chmod=0644 /out/binaries.sha256 /usr/local/share/hiroute/binaries.sha256
COPY --from=console /workspace/apps/desktop/dist/ /opt/hiroute/console/
COPY --from=console --chmod=0644 /console.sha256 /usr/local/share/hiroute/console.sha256
ENTRYPOINT ["/usr/local/bin/hirouted"]

FROM runtime AS gateway
ARG SOURCE_SHA
LABEL org.opencontainers.image.revision=$SOURCE_SHA
COPY --from=gateway-binaries /out/gateway/ /usr/local/bin/
COPY --from=gateway-binaries --chmod=0644 /out/binaries.sha256 /usr/local/share/hiroute/binaries.sha256
ENTRYPOINT ["/usr/local/bin/hirouted"]

FROM gateway AS gateway-wrapped
COPY --chmod=0755 hiroute-local-launch /usr/local/bin/hiroute-local-launch
ENTRYPOINT ["/usr/local/bin/hiroute-local-launch"]
