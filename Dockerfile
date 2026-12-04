# Multi-stage Rust production image for GDUTNIC Duty Scheduling.
# Uses TUNA mirrors for APT/crates and campus registry for base images by default;
# override via --build-arg when needed.
ARG RUST_IMAGE=registry.gdut.edu.cn/docker/library/rust:1-slim-bookworm
ARG RUNTIME_IMAGE=registry.gdut.edu.cn/docker/library/debian:bookworm-slim

FROM ${RUST_IMAGE} AS builder

ARG APT_MIRROR=mirrors.tuna.tsinghua.edu.cn
ARG CRATES_MIRROR=sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/
ARG CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse

ENV CARGO_REGISTRIES_CRATES_IO_PROTOCOL=${CARGO_REGISTRIES_CRATES_IO_PROTOCOL}

RUN set -eux; \
    if [ -f /etc/apt/sources.list.d/debian.sources ]; then \
        sed -i \
            -e "s|http://deb.debian.org/debian|http://${APT_MIRROR}/debian|g" \
            -e "s|http://deb.debian.org/debian-security|http://${APT_MIRROR}/debian-security|g" \
            /etc/apt/sources.list.d/debian.sources; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends pkg-config ca-certificates; \
    rm -rf /var/lib/apt/lists/*; \
    if [ -n "${CRATES_MIRROR}" ]; then \
        mkdir -p "${CARGO_HOME:-/root/.cargo}"; \
        printf '[source.crates-io]\nreplace-with = "tuna"\n\n[source.tuna]\nregistry = "%s"\n\n[registries.tuna]\nindex = "%s"\n' \
            "${CRATES_MIRROR}" "${CRATES_MIRROR}" \
            > "${CARGO_HOME:-/root/.cargo}/config.toml"; \
    fi

WORKDIR /build

# Build the real target and reuse compiled dependencies across source edits.
COPY server/Cargo.toml server/Cargo.lock ./
COPY server/src ./src
RUN --mount=type=cache,target=/build/target,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    touch src/main.rs && cargo build --release --locked \
    && cp target/release/gdutnic-server /build/gdutnic-server


FROM ${RUNTIME_IMAGE}

ARG APT_MIRROR=mirrors.tuna.tsinghua.edu.cn

ENV TZ=Asia/Shanghai \
    PORT=50025 \
    RUST_LOG=gdutnic_server=info,tower_http=warn

RUN set -eux; \
    if [ -f /etc/apt/sources.list.d/debian.sources ]; then \
        sed -i \
            -e "s|http://deb.debian.org/debian|http://${APT_MIRROR}/debian|g" \
            -e "s|http://deb.debian.org/debian-security|http://${APT_MIRROR}/debian-security|g" \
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

COPY --from=builder --chown=10001:10001 /build/gdutnic-server /usr/local/bin/gdutnic-server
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
