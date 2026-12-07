# syntax=docker/dockerfile:1
# Сервер Space Guard (служба комнат и ретранслятор) в контейнере. Образ собирает scripts/deploy-docker.sh release из
# чистой копии коммита: в контексте только server/ и src/net/protocol.rs. Вручную — из такой же копии:
#   git archive HEAD server src/net/protocol.rs | tar -x -C /tmp/sg-ctx
#   docker build -f /tmp/sg-ctx/server/docker/Dockerfile -t space-guard-server:local /tmp/sg-ctx
FROM rust:1.99-slim-trixie AS build
WORKDIR /repo
COPY server/Cargo.toml server/Cargo.lock server/
COPY server/src server/src
COPY src/net/protocol.rs src/net/protocol.rs
# Реестр и target — в кэше BuildKit: повторная сборка пересобирает только сам сервер.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/repo/server/target \
    cd server && cargo build --release --locked && cp target/release/space_guard_server /space_guard_server

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
# release.sh на VPS убирает старые образы сервера по первой метке.
ARG VERSION=0.0.0-local
ARG REVISION=
LABEL space-guard.image=server org.opencontainers.image.version=$VERSION org.opencontainers.image.revision=$REVISION
COPY --from=build /space_guard_server /usr/local/bin/space_guard_server
# Настройки VPS едут с образом: release.sh достаёт их (docker create + docker cp) при выпуске и откате.
COPY --chmod=644 server/docker/compose.yaml server/docker/.env.example /app/deploy/
# Журнал без цветов ANSI: release.sh ищет в нём строку запуска службы.
ENV NO_COLOR=1
# Не root и без compose: compose.yaml ставит владельца папки (SG_UID), образ сам по себе — тот же 1000.
USER 1000:1000
# Внутри контейнера порты постоянные, снаружи — из .env (compose.yaml). HTTPS ретранслятора — 8443: порт ниже 1024
# пользователю без root не открыть.
EXPOSE 8443/tcp 7447/udp 7842/udp
ENTRYPOINT ["space_guard_server"]
CMD ["run", "--data", "/data", "--service", "0.0.0.0:7447", "--https", "0.0.0.0:8443", "--http", "127.0.0.1:3340", "--quic", "0.0.0.0:7842"]
