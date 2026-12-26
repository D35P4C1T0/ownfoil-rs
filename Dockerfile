FROM rust:1.97-bookworm AS builder
WORKDIR /src
ENV CARGO_INCREMENTAL=0
COPY Cargo.toml Cargo.lock ./
COPY ownfoil-rs ./ownfoil-rs
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release && \
    cp /src/target/release/ownfoil-rs /usr/local/bin/ownfoil-rs

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install --no-install-recommends -y ca-certificates curl gosu \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /usr/local/bin/ownfoil-rs /usr/local/bin/ownfoil-rs
COPY docker/entrypoint.sh /usr/local/bin/ownfoil-entrypoint
RUN chmod 0755 /usr/local/bin/ownfoil-entrypoint \
    && mkdir -p /app/config /app/data /games
ENV OWNFOIL_SETTINGS=/app/config/settings.yaml
EXPOSE 8465
VOLUME ["/app/config", "/app/data", "/games"]
STOPSIGNAL SIGINT
ENTRYPOINT ["ownfoil-entrypoint"]
CMD ["ownfoil-rs"]
