# syntax=docker/dockerfile:1

# Multi-stage Rust production image for GDUTNIC Duty Scheduling.
# Uses campus mirrors by default; override via --build-arg when needed.
ARG RUST_IMAGE=registry.gdut.edu.cn/docker/library/rust:1-slim-bookworm
ARG RUNTIME_IMAGE=registry.gdut.edu.cn/docker/library/debian:bookworm-slim

FROM ${RUST_IMAGE} AS builder

ARG APT_MIRROR=mirrors.gdut.edu.cn
ARG CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse

ENV CARGO_REGISTRIES_CRATES_IO_PROTOCOL=${CARGO_REGISTRIES_CRATES_IO_PROTOCOL}

RUN set -eux; \
    if [ -f /etc/apt/sources.list.d/debian.sources ]; then \
        sed -i \
            -e "s|http://deb.debian.org/debian|https://${APT_MIRROR}/debian|g" \
            -e "s|http://deb.debian.org/debian-security|https://${APT_MIRROR}/debian-security|g" \
            /etc/apt/sources.list.d/debian.sources; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends pkg-config ca-certificates; \
    rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Cache dependency compilation separately from source edits
COPY server/Cargo.toml server/Cargo.lock* ./
RUN mkdir -p src && echo "fn main() {}" > src/main.rs \
 && cargo build --release --locked || cargo build --release \
 && rm -rf src

COPY server/src ./src
RUN touch src/main.rs && cargo build --release


FROM ${RUNTIME_IMAGE}

ARG APT_MIRROR=mirrors.gdut.edu.cn

ENV TZ=Asia/Shanghai \
    PORT=50025 \
    RUST_LOG=gdutnic_server=info,tower_http=warn

RUN set -eux; \
    if [ -f /etc/apt/sources.list.d/debian.sources ]; then \
        sed -i \
            -e "s|http://deb.debian.org/debian|https://${APT_MIRROR}/debian|g" \
            -e "s|http://deb.debian.org/debian-security|https://${APT_MIRROR}/debian-security|g" \
            /etc/apt/sources.list.d/debian.sources; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates tzdata; \
    rm -rf /var/lib/apt/lists/*

WORKDIR /app

RUN groupadd --gid 10001 app \
 && useradd --uid 10001 --gid app --no-create-home --home-dir /app --shell /usr/sbin/nologin app \
 && mkdir -p /app/data \
 && chown -R 10001:10001 /app

COPY --from=builder --chown=10001:10001 /build/target/release/gdutnic-server /usr/local/bin/gdutnic-server
COPY --chown=10001:10001 web ./web
COPY --chown=10001:10001 icon ./icon
COPY --chown=10001:10001 sql ./sql
COPY --chown=10001:10001 description ./description
COPY --chown=10001:10001 .env.example ./
COPY --chown=10001:10001 docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

RUN chmod 0755 /usr/local/bin/gdutnic-server /usr/local/bin/docker-entrypoint.sh

USER 10001:10001

EXPOSE 50025

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
