# Session sandbox image. Tools run as a shell inside this container.
# Published as ghcr.io/ahmdelemam/the-loop-sandbox (see config/sandbox.yaml).
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
CMD ["sleep", "infinity"]
