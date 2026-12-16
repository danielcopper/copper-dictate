#!/usr/bin/env bash
# Build the gateway's image from deploy/gateway/Dockerfile and run it as a container: without a configuration file it
# must exit naming the file, with one it must answer requests with its key, and a stop must end it at once with exit
# status 0, which it gets only when SIGTERM reaches the gateway. Runs docker, or podman where docker is missing.
#
#   scripts/check-gateway-image.sh
set -euo pipefail

if command -v docker >/dev/null; then
    engine=docker
elif command -v podman >/dev/null; then
    engine=podman
else
    echo "check-gateway-image: neither docker nor podman is installed" >&2
    exit 1
fi

image=copper-dictate-gateway-check:$$
container=copper-dictate-gateway-check-$$
config=$(mktemp -d)
cleanup() {
    "$engine" rm --force "$container" >/dev/null 2>&1 || true
    "$engine" image rm --force "$image" >/dev/null 2>&1 || true
    rm -rf "$config"
}
trap cleanup EXIT

fail() {
    echo "check-gateway-image: $*" >&2
    exit 1
}

"$engine" build --file deploy/gateway/Dockerfile --tag "$image" .

exited=0
missing=$(timeout --kill-after 10 60 "$engine" run --rm --name "$container" "$image" 2>&1) || exited=$?
if ((exited == 124 || exited == 137)); then
    fail "the container without a configuration file did not exit within 60 s: $missing"
fi
if ((exited == 0)); then
    fail "the container started without a configuration file: $missing"
fi
if [[ $missing != *"the configuration file /config/gateway.toml does not exist"* ]]; then
    fail "the container without a configuration file does not name it: $missing"
fi
echo "check-gateway-image: without a configuration file: $missing"

key=check-key
printf '%s\n' "$key" >"$config/gateway.key"
cat >"$config/gateway.toml" <<'EOF'
[gateway]
listen = "0.0.0.0:8090"
api_key_file = "gateway.key"

[final]
endpoint = "http://127.0.0.1:9/v1/audio/transcriptions"
model = "check"
EOF
chmod -R a+rX "$config"
"$engine" run --detach --name "$container" --volume "$config:/config:ro" --publish 127.0.0.1::8090 "$image" >/dev/null
address=$("$engine" port "$container" 8090/tcp | head -n 1)

status() {
    curl --silent --output /dev/null --write-out '%{http_code}' --max-time 2 --data '{}' \
        --header 'Content-Type: application/json' "$@" "http://$address/v1/chat/completions" || true
}
for _ in $(seq 50); do
    refused=$(status)
    [[ $refused != 000 ]] && break
    sleep 0.2
done
if [[ $refused != 401 ]]; then
    fail "a request without the key got $refused, not 401: $("$engine" logs "$container" 2>&1)"
fi
admitted=$(status --header "Authorization: Bearer $key")
if [[ $admitted != 404 ]]; then
    fail "a request with the key to a gateway without [correction] got $admitted, not 404"
fi
echo "check-gateway-image: with a configuration file, a request without the key got 401 and one with it 404"

started=$SECONDS
"$engine" stop --time 10 "$container" >/dev/null
stopped_after=$((SECONDS - started))
exit_status=$("$engine" inspect --format '{{.State.ExitCode}}' "$container")
logs=$("$engine" logs "$container" 2>&1)
if [[ $exit_status != 0 || $logs != *"stopping on SIGTERM"* ]]; then
    fail "the stopped container exited with status $exit_status, so SIGTERM did not reach the gateway: $logs"
fi
if ((stopped_after >= 5)); then
    fail "the container took $stopped_after s to stop"
fi
echo "check-gateway-image: a stop ended the container after $stopped_after s with exit status 0"
