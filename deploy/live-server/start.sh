#!/bin/sh
set -eu

if ! echo "$MODEL_SHA256  $MODEL_PATH" | sha256sum --check --status 2>/dev/null; then
    echo "Downloading the model from $MODEL_URL"
    curl --fail --location --proto '=https' --proto-redir '=https' --silent --show-error \
        --output "$MODEL_PATH.part" "$MODEL_URL"
    if ! echo "$MODEL_SHA256  $MODEL_PATH.part" | sha256sum --check --status; then
        rm -f "$MODEL_PATH.part"
        echo "The downloaded model does not match sha256 $MODEL_SHA256; nothing kept" >&2
        exit 1
    fi
    mv "$MODEL_PATH.part" "$MODEL_PATH"
fi

exec nemo-speech serve --asr-model "$MODEL_PATH" --host 0.0.0.0 --port 8080 --no-ui "$@"
