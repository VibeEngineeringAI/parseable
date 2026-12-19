# Parseable Server (C) 2022 - 2025 Parseable, Inc.
#
# This program is free software: you can redistribute it and/or modify
# it under the terms of the GNU Affero General Public License as
# published by the Free Software Foundation, either version 3 of the
# License, or (at your option) any later version.
#
# This program is distributed in the hope that it will be useful,
# but WITHOUT ANY WARRANTY; without even the implied warranty of
# MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
# GNU Affero General Public License for more details.
#
# You should have received a copy of the GNU Affero General Public License
# along with this program.  If not, see <http://www.gnu.org/licenses/>.

# Frontend assets are independent of the target CPU architecture.
FROM --platform=$BUILDPLATFORM node:24-bookworm-slim AS frontend
WORKDIR /frontend
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend/ ./
RUN npm run build

# build stage
FROM rust:1.100.1-bookworm AS builder

LABEL org.opencontainers.image.title="Parseable"
LABEL maintainer="Parseable Team <hi@parseable.io>"
LABEL org.opencontainers.image.vendor="Parseable Inc"
LABEL org.opencontainers.image.licenses="AGPL-3.0"

RUN apt-get update && \
    apt-get install --no-install-recommends -y lld && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /parseable
COPY . .
COPY --from=frontend /frontend/dist /parseable/frontend/dist
ENV NEXT_ASSETS_PATH=/parseable/frontend/dist
ARG PARSEABLE_TARGET_CPU=portable
ARG PARSEABLE_BUILD_TOOL=forge
ARG FORGE_SOURCE=fork
ARG FORGE_VERSION=v0.2.3-rk2
ARG VERGEN_GIT_SHA
RUN if [ "$PARSEABLE_BUILD_TOOL" = "forge" ]; then \
        host=$(rustc --print host-tuple); \
        FORGE_HOME=/opt/forge ./scripts/install-forge.sh "$FORGE_VERSION" "$host" "$FORGE_SOURCE"; \
    fi
ENV FORGE_HOME=/opt/forge
RUN ./scripts/build-release.sh

# final stage
FROM gcr.io/distroless/cc-debian12:latest

WORKDIR /parseable

# Copy the static shell into base image.
COPY --from=builder /parseable/target/*-unknown-linux-gnu/release-lto/parseable /usr/bin/parseable

CMD ["/usr/bin/parseable"]
