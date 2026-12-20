# syntax=docker/dockerfile:1
# photoflock-server, PhotoFlock's helper: one static binary (musl) on an empty image, run as a non-root user.
#
# The build runs on the builder's own platform and cross-compiles with zig (cargo-zigbuild), so an arm64 Mac builds
# the amd64 image natively, without emulation. See README.md for buildx and docker-compose.yml.
ARG RUST_VERSION=1.100

# ffmpeg for video thumbnails (src/ffmpeg.rs): FFmpeg's own release (its signature checked once, its SHA-256 pinned
# here), cross-compiled with zig like the server, static, with only what reading one frame of a camera's or phone's
# video needs. LGPL: no GPL or non-free parts are enabled.
FROM --platform=$BUILDPLATFORM debian:bookworm-slim AS ffmpeg
ARG FFMPEG_VERSION=9.1
ARG FFMPEG_SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl xz-utils make python3-pip llvm \
 && pip3 install --no-cache-dir --break-system-packages "ziglang==0.17.1" \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /ffmpeg
RUN curl -sSfLO "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz" \
 && echo "${FFMPEG_SHA256}  ffmpeg-${FFMPEG_VERSION}.tar.xz" | sha256sum -c - \
 && tar xf "ffmpeg-${FFMPEG_VERSION}.tar.xz" --strip-components=1 \
 && rm "ffmpeg-${FFMPEG_VERSION}.tar.xz"
ARG TARGETARCH
RUN case "$TARGETARCH" in \
      amd64) arch=x86_64 ;; \
      arm64) arch=aarch64 ;; \
      *) echo "unsupported architecture $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && ./configure --enable-cross-compile --target-os=linux --arch="$arch" \
      --cc="python3 -m ziglang cc -target $arch-linux-musl" --ar="python3 -m ziglang ar" \
      --ranlib="python3 -m ziglang ranlib" --nm=llvm-nm --host-cc="python3 -m ziglang cc" \
      --pkg-config=false \
      --enable-static --disable-shared --extra-ldflags="-static -s" --disable-stripping --disable-asm --disable-debug --disable-doc \
      --disable-autodetect --disable-network --disable-ffplay --disable-ffprobe --disable-avdevice \
      --disable-everything --enable-protocol=file,pipe \
      --enable-demuxer=mov,matroska,avi,mpegts,mpegps,asf,flv,m4v,h264,hevc \
      --enable-parser=h264,hevc,mpeg4video,mpegvideo,vp8,vp9,vc1,mjpeg \
      --enable-decoder=h264,hevc,mpeg4,mpeg1video,mpeg2video,mjpeg,prores,vp8,vp9,wmv3,vc1,h263,dvvideo \
      --enable-encoder=mjpeg --enable-muxer=image2 --enable-filter=scale,format,transpose,hflip,vflip,rotate \
 && make -j"$(nproc)" ffmpeg \
 && cp ffmpeg /ffmpeg-bin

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
 && mkdir -p /root-fs/data /root-fs/photos /root-fs/library/.photoflock /root-fs/tmp

FROM scratch
# Links the published image to its repository on GitHub (ghcr.io), with what it is and its license.
LABEL org.opencontainers.image.source="https://github.com/thinkingtree/photoflock-server" \
      org.opencontainers.image.description="PhotoFlock's helper, next to a photo library" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
COPY --from=build --chown=65532:65532 /root-fs/ /
COPY --from=build /photoflock-server /photoflock-server
COPY --from=ffmpeg /ffmpeg-bin /ffmpeg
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
