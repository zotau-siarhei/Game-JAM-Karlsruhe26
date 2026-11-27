#!/usr/bin/env bash
# Выкладка сервера Space Guard (служба комнат и ретранслятор, пакет server/) на VPS по SSH.
#
#   scripts/deploy-server.sh root@1.2.3.4                       # собрать, выложить, перезапустить
#   scripts/deploy-server.sh root@1.2.3.4 --certs ПАПКА         # ещё и сертификат ретранслятора
#   scripts/deploy-server.sh root@1.2.3.4 --google-client ID    # клиенты Google игры (можно несколько)
#   scripts/deploy-server.sh root@1.2.3.4 --firewall            # открыть порты в ufw
#
# Сертификат готовится на своей машине, корень на сервер не попадает:
#   cd server && cargo run -- make-root ~/space-guard-root            # один раз, хранить вне сервера
#   cargo run -- issue-cert 1.2.3.4 --root ~/space-guard-root --data /tmp/sg-certs
#   scripts/deploy-server.sh root@1.2.3.4 --certs /tmp/sg-certs
#
# Сборка: на Linux x86_64 — обычная, иначе — cargo zigbuild (`brew install zig`, `cargo install
# cargo-zigbuild`). Нужен ssh-доступ с правом sudo (или root). Порты: TCP 443, UDP 7447, UDP 7842.
# После первой выкладки EndpointId службы виден в журнале: `ssh … journalctl -u space-guard-server`.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
target=x86_64-unknown-linux-gnu
host=""
certs=""
firewall=0
clients=()
while [[ $# -gt 0 ]]; do
    case "$1" in
        --certs) certs="$2"; shift 2 ;;
        --google-client) clients+=("$2"); shift 2 ;;
        --firewall) firewall=1; shift ;;
        -*) echo "неизвестный флаг: $1" >&2; exit 2 ;;
        *) host="$1"; shift ;;
    esac
done
if [[ -z "$host" ]]; then
    sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
fi
if [[ -n "$certs" ]]; then
    for file in relay.pem relay.key root.pem; do
        [[ -f "$certs/$file" ]] || { echo "нет $certs/$file (issue-cert)" >&2; exit 1; }
    done
fi

cd "$root/server"
if [[ "$(uname -s)-$(uname -m)" == "Linux-x86_64" ]]; then
    cargo build --release --target "$target"
else
    command -v cargo-zigbuild >/dev/null || { echo "нужен cargo-zigbuild для сборки под Linux" >&2; exit 1; }
    cargo zigbuild --release --target "$target"
fi
binary="$root/server/target/$target/release/space_guard_server"

stage=$(ssh "$host" mktemp -d)
scp -q "$binary" "$root/server/space-guard-server.service" "$host:$stage/"
if [[ -n "$certs" ]]; then
    scp -q "$certs/relay.pem" "$certs/relay.key" "$certs/root.pem" "$host:$stage/"
fi
if [[ ${#clients[@]} -gt 0 ]]; then
    printf '%s\n' "${clients[@]}" | ssh "$host" "cat > $stage/google-clients.txt"
fi

ssh "$host" STAGE="$stage" FIREWALL="$firewall" 'bash -s' <<'REMOTE'
set -euo pipefail
sudo=""
[[ $(id -u) -eq 0 ]] || sudo=sudo
data=/var/lib/space-guard
$sudo install -m 0755 "$STAGE/space_guard_server" /usr/local/bin/space_guard_server
$sudo install -m 0644 "$STAGE/space-guard-server.service" /etc/systemd/system/space-guard-server.service
$sudo systemctl daemon-reload
# Пользователь службы без входа в систему и его каталог данных.
id space-guard >/dev/null 2>&1 || $sudo useradd --system --no-create-home --shell /usr/sbin/nologin space-guard
$sudo install -d -m 0700 -o space-guard -g space-guard "$data"
for file in relay.pem root.pem google-clients.txt; do
    if [[ -f "$STAGE/$file" ]]; then
        $sudo install -m 0644 -o space-guard -g space-guard "$STAGE/$file" "$data/$file"
    fi
done
if [[ -f "$STAGE/relay.key" ]]; then
    $sudo install -m 0600 -o space-guard -g space-guard "$STAGE/relay.key" "$data/relay.key"
fi
if [[ "$FIREWALL" == 1 ]] && command -v ufw >/dev/null; then
    $sudo ufw allow 443/tcp
    $sudo ufw allow 7447/udp
    $sudo ufw allow 7842/udp
fi
rm -rf "$STAGE"
$sudo systemctl enable --quiet space-guard-server
$sudo systemctl restart space-guard-server
sleep 2
$sudo systemctl --no-pager --lines=5 status space-guard-server
REMOTE
