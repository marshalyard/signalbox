#!/usr/bin/env bash
# Checks the container image: builds it, unless one is named, and runs it. Without a stationmaster it lets
# nobody in, which is all that can be asked of it alone.
set -euo pipefail

cd "$(dirname "$0")/.."
image=${1:-}
if [ -z "$image" ]; then
  image=signalbox:test
  docker build -q -t "$image" . >/dev/null
fi

name=signalbox-test-$$
work=$(mktemp -d)
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker volume rm "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $1" >&2
  docker logs "$name" >&2 2>&1 || true
  exit 1
}

# Any key will do: this one is from the tests of its standard, RFC 8032.
key=d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a
echo "stationmaster: { url: 'http://localhost:1', public_key: '$key' }" >"$work/config.yaml"
chmod 755 "$work"
chmod 644 "$work"/*

start() {
  docker run -d --name "$name" -p 127.0.0.1::8050 \
    -v "$work:/etc/signalbox:ro" -v "$name:/var/lib/signalbox" --read-only --cap-drop ALL \
    "$image" >/dev/null
  url=http://$(docker port "$name" 8050/tcp | head -1)
  for _ in $(seq 100); do
    curl -sf "$url/readyz" >/dev/null 2>&1 && return
    sleep 0.2
  done
  fail "never became ready"
}

stop() {
  docker stop -t 30 "$name" >/dev/null
  code=$(docker inspect -f '{{.State.ExitCode}}' "$name")
  [ "$code" = 0 ] || fail "exited with $code when stopped"
  docker rm "$name" >/dev/null
}

status() { curl -s -o /dev/null -w '%{http_code}' "$@"; }

user=$(docker inspect -f '{{.Config.User}}' "$image")
case "$user" in "" | 0 | 0:* | root*) fail "runs as root" ;; esac
docker run --rm --entrypoint /usr/local/bin/yard "$image" --version >/dev/null || fail "has no yard"

# Twice, as the second time there is something on the volume.
for _ in 1 2; do
  start
  # It has no permissions yet, and says so instead of letting anyone in.
  [ "$(status "$url/v1/tenants/shop/function")" = 503 ] || fail "answers strangers"
  stop
done

size=$(docker image inspect -f '{{.Size}}' "$image")
echo "OK: $image, $((size / 1000000)) MB, user $user"
