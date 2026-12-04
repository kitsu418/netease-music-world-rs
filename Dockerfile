FROM rust:1-bookworm AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /app/target/release/netease-music-world-rs /usr/local/bin/netease-music-world-rs

RUN mkdir -p /app/data && chmod 700 /app/data

ENV DATA_DIR=/app/data
ENV UNLOCK_INTERVAL_HOURS=8

ENTRYPOINT ["netease-music-world-rs"]
CMD ["daemon"]
