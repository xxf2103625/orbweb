# orbweb image.
#
#   docker build -f deploy/Dockerfile -t orbweb .
#   docker run --rm -p 8080:8080 -v $PWD/conf:/etc/orbweb:ro orbweb
#
# The build context is the crate root. `conf/` is copied in only as a default; mount your
# real configuration over /etc/orbweb and your state over /var/lib/orbweb.

# The admin page is compiled *into* the binary (`src/ui.rs` does `include_dir!` over `web/dist`),
# and a checkout has no `web/dist` -- `build.rs` only makes an empty directory, so an image built
# without this stage answers `/ui/` with "no admin page in this build" and nothing else complains.
FROM node:24-alpine AS web
ENV COREPACK_ENABLE_DOWNLOAD_PROMPT=0
RUN corepack enable
WORKDIR /web
# Lockfile first: this layer is reused as long as the dependencies do not change.
COPY web/package.json web/pnpm-lock.yaml ./
RUN pnpm install --frozen-lockfile
COPY web .
# `test -s` because an empty `web/dist` is not a build failure: it is a binary whose page is missing.
RUN pnpm build && test -s dist/index.html

FROM rust:1-slim AS build
# The build compiles C and C++ from source: `pingora-openssl` vendors OpenSSL (perl + make), and
# `libz-ng-sys` builds zlib-ng with cmake and a C++ compiler. `libssl-dev` would buy nothing here
# -- nothing links against the distro's libssl.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake g++ make perl pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# Dependencies first: this layer is reused as long as Cargo.toml/Cargo.lock do not change.
COPY Cargo.toml Cargo.lock build.rs ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked \
    && rm -rf src target/release/orbweb target/release/deps/orbweb-* \
       target/release/.fingerprint/orbweb-*
COPY src src
# Before the crate compiles: `include_dir!` reads the directory while it expands.
COPY --from=web /web/dist web/dist
# `COPY` keeps each file's own mtime, and a checkout's files are older than the stub that was just
# built -- so cargo calls the crate fresh, leaves the 457 KB `fn main(){}` in place, and the runtime
# image gets that stub for a binary (it runs, exits 0, says nothing, and has no page). Touch what
# the crate compiles from, then build.
RUN find src build.rs web/dist -exec touch {} + && cargo build --release --locked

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
