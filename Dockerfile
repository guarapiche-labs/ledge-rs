# syntax=docker/dockerfile:1
# ledge-server and the ledge CLI on distroless (non-root).
# Multi-arch by cross-compiling on the build platform (no emulation):
#   docker buildx build --platform linux/amd64,linux/arm64 -t ghcr.io/guarapiche-labs/ledge-rs .

# Dependencies are compiled in their own layer (cargo-chef), which the CI layer
# cache keeps until Cargo.lock changes; only ledge's crates rebuild per run (#83).
FROM --platform=$BUILDPLATFORM docker.io/library/rust:1-bookworm AS chef
ARG BUILDARCH
ARG TARGETARCH
RUN set -eux; \
    case "${BUILDARCH:-amd64}" in \
      amd64) chef_arch=x86_64;  chef_sha=aca691abfbfbbe00d482e0ed2249eec3091b65e96a0ce92947fb5b254d48b16d ;; \
      arm64) chef_arch=aarch64; chef_sha=cd59b90fce5fa84c4189648fec33404ec5491791eebdb812df5e7fca8336408d ;; \
      *) echo "unsupported build arch ${BUILDARCH}" >&2; exit 1 ;; \
    esac; \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-gnu ;; \
      arm64) target=aarch64-unknown-linux-gnu; \
             apt-get update; apt-get install -y --no-install-recommends gcc-aarch64-linux-gnu libc6-dev-arm64-cross; \
             rm -rf /var/lib/apt/lists/* ;; \
      *) echo "unsupported arch $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    echo "$target" > /target; \
    rustup target add "$target"; \
    curl -fsSL "https://github.com/LukeMathWalker/cargo-chef/releases/download/v0.1.78/cargo-chef-${chef_arch}-unknown-linux-musl.tar.xz" -o /tmp/cargo-chef.tar.xz; \
    echo "${chef_sha}  /tmp/cargo-chef.tar.xz" | sha256sum -c -; \
    tar -xJf /tmp/cargo-chef.tar.xz --strip-components=1 -C /usr/local/cargo/bin "cargo-chef-${chef_arch}-unknown-linux-musl/cargo-chef"; \
    rm /tmp/cargo-chef.tar.xz
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
# `release` for published releases; `ci` (no LTO) for test and `main` images.
ARG CARGO_PROFILE=release
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --profile "$CARGO_PROFILE" --locked --target "$(cat /target)" --recipe-path recipe.json \
      -p ledge-rs-server -p ledge-rs-cli
COPY . .
RUN set -eux; \
    target="$(cat /target)"; \
    cargo build --profile "$CARGO_PROFILE" --locked --target "$target" -p ledge-rs-server -p ledge-rs-cli; \
    mkdir /out; \
    cp "target/$target/$CARGO_PROFILE/ledge-server" "target/$target/$CARGO_PROFILE/ledge" /out/

FROM gcr.io/distroless/cc-debian12:nonroot
LABEL org.opencontainers.image.source="https://github.com/guarapiche-labs/ledge-rs" \
      org.opencontainers.image.description="ledge-rs: git-style version control for data lakes" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
COPY --from=build /out/ledge-server /out/ledge /usr/local/bin/
# Numeric (distroless "nonroot"), so Kubernetes can verify runAsNonRoot.
USER 65532:65532
EXPOSE 8080 9090
ENTRYPOINT ["/usr/local/bin/ledge-server"]
