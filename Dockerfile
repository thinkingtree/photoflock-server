# syntax=docker/dockerfile:1
# photoflock-server, PhotoFlock's helper: one static binary (musl) on an empty image, run as a non-root user.
#
# The build runs on the builder's own platform and cross-compiles with zig (cargo-zigbuild), so an arm64 Mac builds
# the amd64 image natively, without emulation. See README.md for buildx and docker-compose.yml.
ARG RUST_VERSION=1.100

FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION}-slim-bookworm AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends python3-pip \
 && pip3 install --no-cache-dir --break-system-packages "ziglang==0.17.1" "cargo-zigbuild==0.25.0" \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
WORKDIR /src
COPY . .
ARG TARGETARCH
# Plain x86-64 (no target-cpu): older low-power Intel CPUs have SSE4.2 but no AVX or SHA extensions, and sha2 picks
# its fastest code at run time.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-musl ;; \
      arm64) target=aarch64-unknown-linux-musl ;; \
      *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && cargo zigbuild --release --locked --target "$target" -p photoflock-server \
 && cp "target/$target/release/photoflock-server" /photoflock-server \
 && mkdir -p /root-fs/data /root-fs/photos /root-fs/library/.photoflock /root-fs/tmp \
 && chmod 1777 /root-fs/tmp

FROM scratch
# Links the published image to its repository on GitHub (ghcr.io), with what it is and its license.
LABEL org.opencontainers.image.source="https://github.com/thinkingtree/photoflock-server" \
      org.opencontainers.image.description="PhotoFlock's helper, next to a photo library" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
# /tmp for any user, as on any system: compose files run the helper as the NAS user who owns the shared folders
# (`user:`), and SQLite puts a large temporary table there.
COPY --from=build --chown=65532:65532 /root-fs/ /
COPY --from=build /photoflock-server /photoflock-server
# Not root. On a Synology, run it as the DSM user that owns the shared folders (`user:` in docker-compose.yml).
USER 65532:65532
ENV TMPDIR=/tmp
# The status page (README.md: "Status page") and the HTTPS API apps connect to (README.md: "Connecting the apps").
# The image has no shell or curl, so the binary checks itself.
EXPOSE 8787 8788
# With PHOTOFLOCK_REMOTE=on, the API over iroh (QUIC) for apps away from home.
EXPOSE 8789/udp
HEALTHCHECK --interval=1m --timeout=5s --start-period=30s CMD ["/photoflock-server", "--health"]
ENTRYPOINT ["/photoflock-server"]
