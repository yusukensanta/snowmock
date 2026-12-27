# syntax=docker/dockerfile:1.29
#
# One Dockerfile, many variants. Build args pick which tools are baked in; each
# toggle selects a named stage (e.g. node-true / node-false), so BuildKit never
# builds a disabled tool. See docker/docker-bake.hcl for the named variants.

# ---------------------------------------------------------------- toggles
ARG WITH_NODE_SDK=false
ARG WITH_PYTHON_CONNECTOR=false
ARG WITH_SNOW_CLI=false
ARG WITH_TERRAFORM=false
ARG WITH_MITMPROXY=false

# ---------------------------------------------------------------- versions
# renovate: datasource=docker depName=rust
ARG RUST_VERSION=1.100
# renovate: datasource=crate depName=cargo-chef
ARG CARGO_CHEF_VERSION=0.1.78
# renovate: datasource=docker depName=node
ARG NODE_VERSION=24
# renovate: datasource=npm depName=snowflake-sdk
ARG SNOWFLAKE_SDK_VERSION=3.5.0
# renovate: datasource=pypi depName=snowflake-connector-python
ARG SNOWFLAKE_CONNECTOR_PYTHON_VERSION=5.4.0
# renovate: datasource=pypi depName=snowflake-cli
ARG SNOWFLAKE_CLI_VERSION=3.36.0
# renovate: datasource=docker depName=hashicorp/terraform
ARG TERRAFORM_VERSION=1.17.3
# renovate: datasource=pypi depName=mitmproxy
ARG MITMPROXY_VERSION=12.3.2

# ================================================================ build
FROM rust:${RUST_VERSION}-bookworm AS chef
ARG CARGO_CHEF_VERSION
RUN cargo install --locked cargo-chef --version "${CARGO_CHEF_VERSION}"
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ARG CARGO_FEATURES=""
COPY --from=planner /src/recipe.json recipe.json
# Dependencies only: this layer is reused until Cargo.lock changes.
RUN cargo chef cook --release --recipe-path recipe.json -p snowmock-server
COPY . .
RUN cargo build --release --locked -p snowmock-server --features "${CARGO_FEATURES}" \
 && cp target/release/snowmock /usr/local/bin/snowmock \
 && mkdir /empty-data

# ================================================================ slim (default)
FROM gcr.io/distroless/cc-debian12:nonroot AS slim
COPY --from=builder /usr/local/bin/snowmock /usr/local/bin/snowmock
# For SNOWMOCK_DATA_DIR=/data: Docker gives a new named volume the owner of the
# directory it is mounted on, and root's if there is none.
COPY --from=builder --chown=65532:65532 /empty-data /data
# glibc raises this threshold as it runs, and each thread then keeps large blocks that it
# freed. Its first value, set, stays (docs/internals/statement-limits.md).
ENV MALLOC_MMAP_THRESHOLD_=131072
ENV SNOWMOCK_HOST=0.0.0.0 SNOWMOCK_PORT=8080
EXPOSE 8080
# Numeric IDs (hadolint DL3066) let runtimes such as Kubernetes `runAsNonRoot`
# verify the user without resolving names; 65532 is distroless's `nonroot`.
USER 65532:65532
HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=3 \
  CMD ["/usr/local/bin/snowmock", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/snowmock"]

# ================================================================ tool variants
# Tool variants run on trixie: mitmproxy 12 and newer Snowflake tooling need
# Python >= 3.12 (bookworm ships 3.11). The binary is built on bookworm, and an
# older glibc build runs fine on a newer one.
FROM debian:trixie-slim AS tools-base
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --uid 10001 snowmock \
 && install -d -o snowmock -g snowmock /data
COPY --from=builder /usr/local/bin/snowmock /usr/local/bin/snowmock
COPY docker/smoke/ /opt/snowmock/smoke/
# As in the slim image.
ENV MALLOC_MMAP_THRESHOLD_=131072
ENV SNOWMOCK_HOST=0.0.0.0 SNOWMOCK_PORT=8080 PATH=/opt/venv/bin:$PATH

# ---- Node.js + snowflake-sdk
FROM node:${NODE_VERSION}-bookworm-slim AS node-dist

FROM tools-base AS node-false
FROM tools-base AS node-true
ARG SNOWFLAKE_SDK_VERSION
COPY --from=node-dist /usr/local/ /usr/local/
WORKDIR /opt/snowmock/smoke
RUN npm install --omit=dev --no-fund --no-audit "snowflake-sdk@${SNOWFLAKE_SDK_VERSION}"

# ---- Python + snowflake-connector-python
FROM node-${WITH_NODE_SDK} AS py-false
FROM node-${WITH_NODE_SDK} AS py-true
ARG SNOWFLAKE_CONNECTOR_PYTHON_VERSION
RUN apt-get update && apt-get install -y --no-install-recommends python3 python3-venv \
 && rm -rf /var/lib/apt/lists/* \
 && python3 -m venv /opt/venv \
 && /opt/venv/bin/pip install --no-cache-dir "snowflake-connector-python==${SNOWFLAKE_CONNECTOR_PYTHON_VERSION}"

# ---- Snowflake CLI (own venv, so its pins never clash with the connector's)
FROM py-${WITH_PYTHON_CONNECTOR} AS snow-false
FROM py-${WITH_PYTHON_CONNECTOR} AS snow-true
ARG SNOWFLAKE_CLI_VERSION
RUN apt-get update && apt-get install -y --no-install-recommends python3 python3-venv \
 && rm -rf /var/lib/apt/lists/* \
 && python3 -m venv /opt/snow \
 && /opt/snow/bin/pip install --no-cache-dir "snowflake-cli==${SNOWFLAKE_CLI_VERSION}" \
 && ln -s /opt/snow/bin/snow /usr/local/bin/snow

# ---- Terraform
FROM hashicorp/terraform:${TERRAFORM_VERSION} AS terraform-dist

FROM snow-${WITH_SNOW_CLI} AS terraform-false
FROM snow-${WITH_SNOW_CLI} AS terraform-true
COPY --from=terraform-dist /bin/terraform /usr/local/bin/terraform

# ---- mitmproxy (recording real driver traffic as fixtures)
FROM terraform-${WITH_TERRAFORM} AS mitm-false
FROM terraform-${WITH_TERRAFORM} AS mitm-true
ARG MITMPROXY_VERSION
RUN apt-get update && apt-get install -y --no-install-recommends python3 python3-venv \
 && rm -rf /var/lib/apt/lists/* \
 && python3 -m venv /opt/mitm \
 && /opt/mitm/bin/pip install --no-cache-dir "mitmproxy==${MITMPROXY_VERSION}" \
 && ln -s /opt/mitm/bin/mitmdump /usr/local/bin/mitmdump

FROM mitm-${WITH_MITMPROXY} AS tools
EXPOSE 8080
# Numeric UID (hadolint DL3066); the group comes from /etc/passwd.
USER 10001
WORKDIR /home/snowmock
HEALTHCHECK --interval=10s --timeout=3s --start-period=5s --retries=3 \
  CMD ["/usr/local/bin/snowmock", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/snowmock"]
