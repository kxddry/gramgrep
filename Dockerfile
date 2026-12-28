# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS builder
ARG TARGETPLATFORM
ENV CARGO_TARGET_DIR=/target TRANSCRIBE_CMAKE_ARGS="-DGGML_NATIVE=OFF -DTRANSCRIBE_X86_CONSERVATIVE=ON"
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
WORKDIR /build
# Rebuild the local crate even when a checkout restores older source timestamps.
RUN --mount=type=bind,target=/build \
    --mount=type=cache,id=tdotme-registry-${TARGETPLATFORM},target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=tdotme-target-${TARGETPLATFORM},target=/target,sharing=locked \
    cargo clean --locked --release --package tdotme && \
    cargo build --locked --release --bin tdotme && \
    cp /target/release/tdotme /tdotme

FROM debian:bookworm-slim
ARG WITH_FFMPEG=false
RUN set -eu; \
    case "$WITH_FFMPEG" in true) set -- ffmpeg ;; false) set -- ;; *) exit 2 ;; esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates libstdc++6 "$@"; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 10001 tdotme; \
    useradd --uid 10001 --gid tdotme --create-home --shell /usr/sbin/nologin tdotme; \
    install -d -m 0700 -o tdotme -g tdotme /data
COPY --from=builder /tdotme /usr/local/bin/tdotme
ENV TG_DATA_DIR=/data
USER 10001:10001
WORKDIR /home/tdotme
VOLUME ["/data"]
EXPOSE 8765
ENTRYPOINT ["tdotme"]
# For HTTP, configure a token and pass serve --transport http --host 0.0.0.0 --port 8765
CMD ["serve"]
