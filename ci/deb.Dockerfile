# Debian package, built on the distribution it is for so the dependencies match.
#   ci/build-artifacts.sh ci/deb.Dockerfile dist --build-arg BASE=debian:stable
#   ci/build-artifacts.sh ci/deb.Dockerfile dist --build-arg BASE=ubuntu:latest
ARG BASE=debian:stable
FROM ${BASE} AS build
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl git build-essential pkg-config cmake dpkg-dev \
        libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libwayland-dev libfontconfig-dev libfreetype-dev \
    && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH=/root/.cargo/bin:$PATH
RUN cargo install cargo-deb --locked
WORKDIR /src
COPY . .
# The git tests need a recent git CLI (Ubuntu 22.04's is too old for them).
RUN cargo test --release --workspace --exclude fastdiff \
    && cargo build --release -p fastdiff \
    && ci/package.sh deb

FROM scratch
COPY --from=build /out /out
