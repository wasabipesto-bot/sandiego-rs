FROM rust:1.100-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml config.example.toml ./
COPY migrations migrations
COPY crates crates
RUN cargo build --release --locked --bin sandiego

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 sandiego
COPY --from=build /src/target/release/sandiego /usr/local/bin/sandiego
USER sandiego
ENV SANDIEGO_CONFIG=/etc/sandiego/config.toml SANDIEGO_LISTEN=0.0.0.0:5922
EXPOSE 5922
HEALTHCHECK --interval=30s --timeout=6s --start-period=60s CMD ["sandiego", "health"]
ENTRYPOINT ["sandiego"]
CMD ["serve"]
