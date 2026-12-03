# Windows (x86_64) cross build with mingw-w64.
#   ci/build-artifacts.sh ci/windows.Dockerfile dist
#
# gpui's DirectX renderer embeds shaders compiled with Microsoft's fxc.exe, which its build
# script only runs on a Windows host. Here fxc.exe and d3dcompiler_47.dll come from the
# Windows SDK NuGet package (Microsoft.Windows.SDK.CPP) and run under Wine, and a copy of
# gpui-pre-windows with ci/gpui-windows-build.rs as its build script replaces the original.
FROM debian:stable AS build
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl unzip build-essential pkg-config cmake \
        gcc-mingw-w64-x86-64 g++-mingw-w64-x86-64 binutils-mingw-w64-x86-64 zip wine wine64 \
    && rm -rf /var/lib/apt/lists/*

ARG SDK_VERSION=10.0.28000.3231
ARG SDK_SHA256=bd4d044d4ebde9841fcb89572f803ecf617f13740c433a87a5c1bab6e275fece
RUN curl -fsSL -o /tmp/sdk.nupkg \
        https://api.nuget.org/v3-flatcontainer/microsoft.windows.sdk.cpp/$SDK_VERSION/microsoft.windows.sdk.cpp.$SDK_VERSION.nupkg \
    && echo "$SDK_SHA256  /tmp/sdk.nupkg" | sha256sum -c - \
    && mkdir -p /opt/fxc \
    && unzip -q -j /tmp/sdk.nupkg "c/bin/${SDK_VERSION%.*}.0/x64/fxc.exe" "c/bin/${SDK_VERSION%.*}.0/x64/d3dcompiler_47.dll" -d /opt/fxc \
    && rm /tmp/sdk.nupkg \
    && printf '#!/bin/sh\nexec wine /opt/fxc/fxc.exe "$@"\n' > /usr/local/bin/fxc && chmod +x /usr/local/bin/fxc
ENV WINEDEBUG=-all WINEDLLOVERRIDES=d3dcompiler_47=n GPUI_FXC=/usr/local/bin/fxc
RUN wineboot -i >/dev/null 2>&1 || true

RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable --target x86_64-pc-windows-gnu
ENV PATH=/root/.cargo/bin:$PATH
WORKDIR /src
COPY . .
RUN cargo fetch --target x86_64-pc-windows-gnu \
    && cp -r "$(ls -d /root/.cargo/registry/src/*/gpui-pre-windows-0.3.15)" /opt/gpui-pre-windows \
    && cp ci/gpui-windows-build.rs /opt/gpui-pre-windows/build.rs \
    && cargo build --release --target x86_64-pc-windows-gnu -p fastdiff \
        --config 'patch.crates-io.gpui-pre-windows.path="/opt/gpui-pre-windows"' \
    && x86_64-w64-mingw32-strip target/x86_64-pc-windows-gnu/release/fastdiff.exe \
    && ci/package.sh windows

FROM scratch
COPY --from=build /out /out
