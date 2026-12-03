#!/usr/bin/env sh
# Rust container entrypoint: prepare data/, wait for MySQL, then exec gdutnic-server.
set -eu

cd /app

if [ ! -f description/description.md ]; then
    echo "[entrypoint] 警告：镜像中缺少 description/description.md，关于页的功能说明将不可用。" >&2
fi

gdutnic-server init-data

ATTEMPTS="${DB_WAIT_ATTEMPTS:-60}"
INTERVAL="${DB_WAIT_INTERVAL:-5}"
attempt=1

while ! gdutnic-server check-database; do
    if [ "$attempt" -ge "$ATTEMPTS" ]; then
        echo "[entrypoint] 数据库在 ${ATTEMPTS} 次尝试后仍不可用，退出。" >&2
        exit 1
    fi
    echo "[entrypoint] 数据库尚未就绪（第 ${attempt}/${ATTEMPTS} 次），${INTERVAL}s 后重试…" >&2
    attempt=$((attempt + 1))
    sleep "$INTERVAL"
done

if [ "$#" -gt 0 ]; then
    exec "$@"
fi

exec gdutnic-server serve
