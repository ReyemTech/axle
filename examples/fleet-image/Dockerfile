# An image for `axl node` with `executor = "docker"` (docs/fleets.md#docker): Claude Code,
# Codex, git and the same `axl` as the node. Build it on the node:
#
#   docker build --build-arg AXL_VERSION="$(axl --version | cut -d' ' -f2)" \
#     -t axl-fleet:latest examples/fleet-image
#
# The node offers nothing while the image's `axl --version` differs from its own: rebuild it
# after every axl upgrade.
ARG AXL_VERSION=latest
FROM ghcr.io/reyemtech/axle:${AXL_VERSION} AS axl

FROM node:22-slim
# Codex needs the system CA bundle (node:22-slim has none); runs clone with git.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/*
RUN npm i -g @anthropic-ai/claude-code @openai/codex && npm cache clean --force
# The thin client: `axl node exec-run` and `axl bridge` run inside the container.
COPY --from=axl /usr/local/bin/axl /usr/local/bin/axl
