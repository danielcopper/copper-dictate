FROM rust:1.100.0-slim-trixie@sha256:24516ae4487ab804e3db145c93f7240e58e225587ab9b7c62ea31a218727bf67 AS build

WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src src

# PKG_CONFIG=false fails the build of a crate that looks for a system library through pkg-config, as ALSA's does.
RUN set -eu; \
    rustup toolchain install; \
    PKG_CONFIG=false cargo build --release --locked --no-default-features

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

# The certificates are the trust store the gateway checks an https endpoint against.
RUN set -eu; \
    apt-get update; \
    DEBIAN_FRONTEND=noninteractive apt-get install --yes --no-install-recommends ca-certificates; \
    rm -rf /var/lib/apt/lists/*

COPY --from=build /src/target/release/copper-dictate /usr/local/bin/copper-dictate

USER 1000:1000
EXPOSE 8090
ENTRYPOINT ["copper-dictate", "gateway", "--config", "/config/gateway.toml"]
