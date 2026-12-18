# Camelmailer — single image for every process role.
#
# The same image runs each component depending on the command:
#   docker run camelmailer web-server | smtp-server | worker | initialize
#
# Build:  docker build -t camelmailer .
# TLS is rustls with the aws-lc-rs crypto provider. aws-lc-sys compiles
# AWS-LC from C at build time with the image's gcc (part of the rust image);
# no CMake is needed on amd64 and arm64. The binary links it statically, so
# the runtime image needs no OpenSSL or other native library, only
# ca-certificates for outgoing HTTPS.
#
# Builder and runtime must use the same Debian release. The C code links
# against the builder's glibc: built on trixie (glibc 2.41) the binary needs
# GLIBC_2.38 and does not start on bookworm (glibc 2.36).

# --------------------------------------------------------------- builder
FROM rust:1.100-slim-bookworm AS builder

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

# BuildKit cache mounts keep the registry + target directory between builds
# so incremental image rebuilds only recompile what changed. The target cache
# is named after the builder's Debian release: cargo does not notice a glibc
# change, and C objects from another release would be linked as they are.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,id=camelmailer-target-bookworm,target=/build/target \
    cargo build --release -p camelmailer \
    && cp target/release/camelmailer /usr/local/bin/camelmailer

# --------------------------------------------------------------- runtime
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --home-dir /camelmailer camelmailer

COPY --from=builder /usr/local/bin/camelmailer /usr/local/bin/camelmailer

USER camelmailer
WORKDIR /camelmailer

# Bind the web server on all interfaces inside the container; override per
# environment. The SMTP server binds `::` by default already.
ENV BIND_ADDRESS=0.0.0.0

# 5000 = HTTP (Admin API + Server API + tracking), 25 = SMTP
EXPOSE 5000 25

ENTRYPOINT ["camelmailer"]
CMD ["web-server"]
