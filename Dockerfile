# syntax=docker/dockerfile:1

# Stage 1: Build levi-hub binary
FROM rust:1-bookworm AS hub-build
WORKDIR /workspace
COPY . .
RUN cargo build --release --locked -p levi-hub

# Stage 2: Runtime image for levi-hub
FROM debian:bookworm-slim AS hub
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 10001 levi \
    && useradd -u 10001 -g levi -s /usr/sbin/nologin -m levi
COPY --from=hub-build /workspace/target/release/levi-hub /usr/local/bin/levi-hub
USER 10001:10001
EXPOSE 7377
ENTRYPOINT ["/usr/local/bin/levi-hub"]

# Stage 3: Build levi-dash SPA
FROM rust:1-bookworm AS dash-build
RUN rustup target add wasm32-unknown-unknown \
    && cargo install trunk --version 0.21.14 --locked
WORKDIR /workspace
COPY . .
WORKDIR /workspace/levi-dash
RUN trunk build --release --locked

# Stage 4: Runtime image for levi-dash
FROM nginxinc/nginx-unprivileged:1.27-alpine AS dash
COPY --from=dash-build /workspace/levi-dash/dist /usr/share/nginx/html
COPY --chmod=644 docker/levi-nginx.conf /etc/nginx/conf.d/default.conf
EXPOSE 8080
