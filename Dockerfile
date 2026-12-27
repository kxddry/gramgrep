# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS builder
WORKDIR /build
COPY . .
RUN cargo build --locked --release --bin tdotme

FROM debian:bookworm-slim
ARG WITH_FFMPEG=false
RUN set -eu; \
    case "$WITH_FFMPEG" in true) set -- ffmpeg ;; false) set -- ;; *) exit 2 ;; esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates "$@"; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 10001 tdotme; \
    useradd --uid 10001 --gid tdotme --create-home --shell /usr/sbin/nologin tdotme; \
    install -d -m 0700 -o tdotme -g tdotme /data
COPY --from=builder /build/target/release/tdotme /usr/local/bin/tdotme
ENV TG_DATA_DIR=/data
USER 10001:10001
WORKDIR /home/tdotme
VOLUME ["/data"]
EXPOSE 8765
ENTRYPOINT ["tdotme"]
# For HTTP, configure a token and pass serve --transport http --host 0.0.0.0 --port 8765
CMD ["serve", "--transport", "stdio"]
