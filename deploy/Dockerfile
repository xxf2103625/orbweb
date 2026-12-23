# orbweb image.
#
#   docker build -f deploy/Dockerfile -t orbweb .
#   docker run --rm -p 8080:8080 -v $PWD/conf:/etc/orbweb:ro orbweb
#
# The build context is the crate root. `conf/` is copied in only as a default; mount your
# real configuration over /etc/orbweb and your state over /var/lib/orbweb.

FROM rust:1-slim AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends libssl-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# Dependencies first: this layer is reused as long as Cargo.toml/Cargo.lock do not change.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked \
    && rm -rf src target/release/orbweb target/release/.fingerprint/orbweb-*
COPY src src
RUN cargo build --release --locked

FROM debian:trixie-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 65500 --home-dir /var/lib/orbweb --shell /usr/sbin/nologin orbweb
COPY --from=build /src/target/release/orbweb /usr/local/bin/orbweb
COPY conf /etc/orbweb
RUN mkdir -p /var/lib/orbweb/certs /var/log/orbweb \
    && chown -R orbweb:orbweb /etc/orbweb /var/lib/orbweb /var/log/orbweb
USER orbweb
WORKDIR /var/lib/orbweb
EXPOSE 8080 8443
# A listener that accepts connections is alive; the config is validated by `check` on start.
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
    CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/8080' || exit 1
ENTRYPOINT ["orbweb"]
CMD ["run", "-c", "/etc/orbweb/orbweb.yaml"]
