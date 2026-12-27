# syntax=docker/dockerfile:1
FROM rust:1-bookworm AS builder
WORKDIR /build
COPY . .
RUN cargo build --locked --release --bin gramforge

FROM debian:bookworm-slim
ARG WITH_FFMPEG=false
RUN set -eu; \
    case "$WITH_FFMPEG" in true) set -- ffmpeg ;; false) set -- ;; *) exit 2 ;; esac; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates "$@"; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 10001 gramforge; \
    useradd --uid 10001 --gid gramforge --create-home --shell /usr/sbin/nologin gramforge; \
    install -d -m 0700 -o gramforge -g gramforge /data
COPY --from=builder /build/target/release/gramforge /usr/local/bin/gramforge
ENV TG_DATA_DIR=/data
USER 10001:10001
WORKDIR /home/gramforge
VOLUME ["/data"]
EXPOSE 8765
ENTRYPOINT ["gramforge"]
# For HTTP, configure a token and pass serve --transport http --host 0.0.0.0 --port 8765
CMD ["serve", "--transport", "stdio"]
