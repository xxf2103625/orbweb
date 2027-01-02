# orbweb image.
#
#   docker build -f deploy/Dockerfile -t orbweb .
#   docker run --rm -p 8080:8080 orbweb
#
# The default configuration exposes only a business listener. Mount a replacement config
# over /etc/orbweb/orbweb.yaml and set ORBWEB_HEALTH_URL/ORBWEB_HEALTH_BODY to its
# dedicated liveness endpoint when changing the listener or health response.

# The admin page is compiled into the binary, so build it before compiling the real crate.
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
COPY vendor/pingora-core vendor/pingora-core
# Both patched crates must be present before any cargo command runs: `[patch.crates-io]` refuses
# a patch location that does not contain the package, so a missing `pingora-proxy` fails the very
# first `cargo build` with `patch location ... does not contain packages` (exit 101).
COPY vendor/pingora-proxy vendor/pingora-proxy
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked --no-default-features \
    && rm -rf src target/release/orbweb target/release/deps/orbweb-* \
       target/release/.fingerprint/orbweb-*
COPY src src
# mime.rs and edit.rs embed files from conf at compile time.
COPY conf conf
# Before the crate compiles: `include_dir!` reads the directory while it expands.
COPY --from=web /web/dist web/dist
# `configdocs` embeds these two at compile time (`include_str!`) -- the admin page's 配置说明 is
# rendered from them, so they are build inputs even though `docs/` is out of the build context.
COPY docs/03-config-reference.md docs/17-config-guide.md docs/
# `COPY` keeps each file's own mtime, and a checkout's files are older than the stub that was just
# built -- so cargo calls the crate fresh, leaves the 457 KB `fn main(){}` in place, and the runtime
# image gets that stub for a binary (it runs, exits 0, says nothing, and has no page). Touch what
# the crate compiles from, then build.
RUN find src build.rs web/dist -exec touch {} + && cargo build --release --locked

FROM debian:trixie-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 65500 --home-dir /var/lib/orbweb --shell /usr/sbin/nologin orbweb
COPY --from=build /src/target/release/orbweb /usr/local/bin/orbweb
COPY conf /etc/orbweb
COPY deploy/orbweb.yaml /etc/orbweb/orbweb.yaml
COPY --chmod=755 deploy/healthcheck.sh /usr/local/bin/orbweb-healthcheck
RUN mkdir -p /var/lib/orbweb/certs /var/log/orbweb \
    && chown -R orbweb:orbweb /etc/orbweb /var/lib/orbweb /var/log/orbweb
USER orbweb
WORKDIR /var/lib/orbweb
EXPOSE 8080
# Liveness of the configured HTTP route, not readiness of optional upstreams.
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
    CMD ["/usr/local/bin/orbweb-healthcheck"]
ENTRYPOINT ["orbweb"]
CMD ["run", "-c", "/etc/orbweb/orbweb.yaml"]
