# Multi-stage worker image. Build context is the repo root.
FROM rust:1-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release -p the-loop-cli

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/the-loop /usr/local/bin/the-loop
COPY config /etc/the-loop/config
ENV THE_LOOP_CONFIG_DIR=/etc/the-loop/config
EXPOSE 9080 9090
ENTRYPOINT ["the-loop", "serve"]
