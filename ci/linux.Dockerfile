# Linux (x86_64): tarball and AppImage, built on Ubuntu 22.04 so they run on glibc 2.35 and newer.
#   ci/build-artifacts.sh ci/linux.Dockerfile dist
FROM ubuntu:22.04 AS build
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl file build-essential pkg-config cmake \
        libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libwayland-dev libfontconfig-dev libfreetype-dev \
    && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
ENV PATH=/root/.cargo/bin:$PATH
# appimagetool runs extracted, docker has no FUSE.
RUN curl -fsSL -o /usr/local/bin/appimagetool \
        https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage \
    && chmod +x /usr/local/bin/appimagetool
ENV APPIMAGE_EXTRACT_AND_RUN=1
WORKDIR /src
COPY . .
RUN cargo build --release -p fastdiff \
    && strip target/release/fastdiff \
    && ci/package.sh linux

FROM scratch
COPY --from=build /out /out
