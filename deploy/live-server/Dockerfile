FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG NEMO_SPEECH_BUILD=vulkan

RUN set -eu; \
    case "$NEMO_SPEECH_BUILD" in \
        vulkan) sha256=8a115b509211dddd23d1fea56cb01c1cb6a869d1f4e198ba67bc8ac3d547d0d6; \
            set -- mesa-vulkan-drivers libvulkan1 ;; \
        cpu) sha256=3613e32436ed8a760b6faafdb70121c53fe2a39341df33182fd946685d712e68; set -- ;; \
        *) echo "NEMO_SPEECH_BUILD is vulkan or cpu, not $NEMO_SPEECH_BUILD" >&2; exit 1 ;; \
    esac; \
    apt-get update; \
    DEBIAN_FRONTEND=noninteractive apt-get install --yes --no-install-recommends ca-certificates curl "$@"; \
    rm -rf /var/lib/apt/lists/*; \
    curl --fail --location --proto '=https' --proto-redir '=https' --silent --show-error \
        --output /tmp/nemo-speech.tar.gz \
        "https://github.com/NVIDIA/NeMo-Speech.cpp/releases/download/v0.3.1/nemo-speech-0.3.1-linux-x86_64-$NEMO_SPEECH_BUILD.tar.gz"; \
    echo "$sha256  /tmp/nemo-speech.tar.gz" | sha256sum --check -; \
    mkdir /opt/nemo-speech; \
    tar --extract --gzip --file /tmp/nemo-speech.tar.gz --directory /opt/nemo-speech --strip-components 1; \
    rm /tmp/nemo-speech.tar.gz; \
    mkdir /models; \
    chown 1000:1000 /models

COPY --chmod=0755 start.sh /usr/local/bin/start-live-server

ENV PATH=/opt/nemo-speech/bin:$PATH \
    MODEL_URL=https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/resolve/541d1f99c6b0c3cd0b11a95167540bb8edefd82b/parakeet-tdt-0.6b-v3.q8_0.gguf \
    MODEL_SHA256=e3880d0aaaaf2c308ea2c35016b2b895c423eb3fda924c1b463d1c19b7f4d32e \
    MODEL_PATH=/models/parakeet-tdt-0.6b-v3.q8_0.gguf \
    XDG_CACHE_HOME=/models/.cache

USER 1000:1000
EXPOSE 8080
ENTRYPOINT ["start-live-server"]
