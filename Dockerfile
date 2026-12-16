FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY .cargo ./.cargo
COPY src ./src
COPY examples ./examples
RUN cargo build --release --locked --features server

FROM debian:bookworm-slim
ENV TABULARIUM_HOST=0.0.0.0 \
    TABULARIUM_PORT=8742 \
    TABULARIUM_SERVER_DATA_DIR=/var/lib/tabularium \
    TABULARIUM_ORT_THREADS=2
RUN apt-get update && apt-get install -y --no-install-recommends rclone ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd -r -u 10001 -d /var/lib/tabularium tabularium \
    && mkdir -p /var/lib/tabularium && chown -R tabularium:tabularium /var/lib/tabularium
COPY --from=build /src/target/release/tabularium /usr/local/bin/tabularium
RUN ln -s /usr/local/bin/tabularium /usr/local/bin/tabularium-server \
    && ln -s /usr/local/bin/tabularium /usr/local/bin/tabularium-audit
USER tabularium
EXPOSE 8742
VOLUME ["/var/lib/tabularium"]
CMD ["tabularium-server"]
