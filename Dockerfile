# Static musl binary in an empty image. Builds natively on amd64 and arm64.
FROM rust:1.100.1-alpine3.23 AS build
WORKDIR /app

# Build the dependencies alone first, so source changes reuse this layer.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
# the copied files can be older than the stub build, so force a rebuild
RUN find src -name '*.rs' -exec touch {} + \
    && cargo build --release --locked

FROM scratch
COPY --from=build /app/target/release/wallet-watch /wallet-watch
USER 65532:65532
ENTRYPOINT ["/wallet-watch"]
