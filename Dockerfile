# syntax=docker/dockerfile:1
# debian:trixie-slim index as of 2026-12-28. Official Hub snapshots lag
# Debian security uploads (this digest is dated 2026-12-21), so upgrade
# packages after the pin. Rebuild/publish the image after merge.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979

WORKDIR /app
RUN apt-get update \
    && apt-get upgrade -y --no-install-recommends \
    && apt-get install -y --no-install-recommends ca-certificates libdbus-1-3 \
    && rm -rf /var/lib/apt/lists/*

# Create required directories for Harmony operation
# Note: RUNBEAM_ENCRYPTION_KEY should be provided via environment variable
# for secure token storage (encrypted filesystem). Without this variable,
# Harmony will auto-generate an encryption key (not persistent across restarts).
# For production: set RUNBEAM_ENCRYPTION_KEY to ensure tokens persist.
# See docs/security.md for key generation and deployment examples.
RUN mkdir -p /etc/harmony /var/log/harmony /tmp/harmony

# Copy in prebuilt binary (for CI or local use)
ARG TARGETARCH
COPY harmony-${TARGETARCH} /usr/local/bin/harmony

EXPOSE 8080 9090
CMD ["harmony", "--config", "/etc/harmony/config.toml"]
