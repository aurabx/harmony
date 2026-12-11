# syntax=docker/dockerfile:1
# debian:trixie-slim index as of 2026-12-11. Official Hub snapshots lag
# Debian security uploads (this digest is dated 2026-11-23), so upgrade
# packages after the pin. Rebuild/publish the image after merge.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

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
