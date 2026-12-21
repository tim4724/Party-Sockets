FROM rust:1.100.1-slim-bookworm@sha256:47145dcd375f5f2a29b245a79009b5a341c6001cf42e9bff5f5e5ab9f4abf16a AS build
WORKDIR /app
ARG TARGETARCH
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,id=party-sockets-registry-${TARGETARCH},target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=party-sockets-${TARGETARCH},target=/app/target,sharing=locked \
    cargo build --locked --release && cp target/release/party-sockets /relay

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
COPY --from=build /relay /usr/local/bin/party-sockets
USER 1001:1001
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/party-sockets"]
