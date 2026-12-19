# The all-in-one worker image: the worker, Scryer's ffmpeg as released, and
# the GPU user space ffmpeg loads at run time. Distroless: no shell, no
# package manager.
#
# Before the build, prepare.sh puts in this folder, for one architecture:
#
#   ffmpeg.sh    gets the released ffmpeg that ffmpeg-version names into
#                ffmpeg/<arch>/, after verifying the release's signature and
#                the archive's checksums
#   fetch.sh     fetches the GPU user space's pinned sources (sources.txt)
#                into src/
#   bin/<arch>/  holds the worker, the release's static musl build, its
#                FreeMKV helper scryer-optical-freemkv and the helper's
#                THIRD-PARTY-NOTICES.txt, and bin/LICENSE the worker's
#                licence; rootfs/ the empty state and scratch folders
#
# The build stage has no network. It builds the GPU user space with Debian
# 13's compiler (gpu.sh), so its C++ libraries need only the libstdc++ the
# distroless base carries, and installs it at /opt/scryer, its path in the
# image: libva and libdrm, Mesa's VA drivers (AMD radeonsi, and d3d12 for
# WSL2: two names for one libgallium) and RADV, the Vulkan loader, and on
# amd64 Intel's iHD VA driver and Quick Sync runtime. ffmpeg is the released
# file unchanged. It names no library folder of its own, so the image sets
# LD_LIBRARY_PATH to /opt/scryer/lib: the loader finds libva there, and
# ffmpeg's Quick Sync dispatcher the runtime.
#
# GPUs arrive at run time from the container engine: /dev/dri/renderD* for
# Intel and AMD; NVIDIA's driver libraries through NVIDIA's container
# toolkit (legacy hook or CDI). Runs as any non-root user; access to a
# render node comes from a supplementary group (the host's render group).
#
# WSL2 reaches the GPU through Direct3D 12. The engine passes
# --device /dev/dxg, the vgem DRM nodes WSL2 provides under /dev/dri (libva
# opens one, and Mesa goes from it to d3d12), and
# -v /usr/lib/wsl:/usr/lib/wsl:ro, and sets LIBVA_DRIVER_NAME=d3d12 (libva
# cannot tell d3d12 from the vgem node). libd3d12.so, libd3d12core.so and
# libdxcore.so are the host's, from /usr/lib/wsl/lib, never the image's;
# Mesa's RUNPATH includes that folder. LIBVA_DRIVER_NAME is not set in the
# image: Intel and AMD hosts take their driver from the render node.

ARG DEBIAN=debian:13@sha256:3cda3ca472ce45507a5109c6a3907093e24d9ae67d55954c9a07a45665dafba2
ARG DISTROLESS=gcr.io/distroless/cc-debian13:nonroot@sha256:29ee70762214fe8190cea04ef1c0a84a8365879e047ce8f911ae5a5ab2355fa2

FROM ${DISTROLESS} AS base

FROM ${DEBIAN} AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential cmake ninja-build pkgconf python3 \
        python3-mako python3-yaml python3-packaging bison flex glslang-tools \
        libelf-dev binutils \
    && rm -rf /var/lib/apt/lists/*
ARG TARGETARCH
# Parallel build jobs; pass --build-arg JOBS=N to suit the build machine.
ARG JOBS=8
ENV PREFIX=/opt/scryer
# Each step is its own layer, so a failure resumes there and a layer is
# rebuilt only when the sources or the script change.
RUN --network=none --mount=type=bind,source=src,target=/src --mount=type=bind,source=gpu.sh,target=/gpu.sh \
    sh /gpu.sh --src-dir /src --prefix "$PREFIX" --build-root /build --jobs "$JOBS" \
        libdrm libva vulkan_headers vulkan_loader
RUN --network=none --mount=type=bind,source=src,target=/src --mount=type=bind,source=gpu.sh,target=/gpu.sh \
    sh /gpu.sh --src-dir /src --prefix "$PREFIX" --build-root /build --jobs "$JOBS" \
        directx_headers mesa
RUN --network=none --mount=type=bind,source=src,target=/src --mount=type=bind,source=gpu.sh,target=/gpu.sh \
    if [ "$TARGETARCH" = amd64 ]; then \
        sh /gpu.sh --src-dir /src --prefix "$PREFIX" --build-root /build --jobs "$JOBS" \
            libvpl gmmlib media_driver vpl_gpu_rt; \
    fi

COPY --from=base /usr/lib /base-usr-lib
RUN --network=none --mount=type=bind,source=stage.sh,target=/stage.sh \
    --mount=type=bind,source=src,target=/src \
    --mount=type=bind,source=ffmpeg/${TARGETARCH}/ffmpeg,target=/ffmpeg \
    mkdir /stage && sh /stage.sh "$PREFIX" /ffmpeg "/base-usr-lib/$(uname -m)-linux-gnu" /stage /src

FROM base
ARG TARGETARCH
# Set by the release workflow; a local build leaves them empty.
ARG SOURCE_URL=""
ARG REVISION=""

LABEL org.opencontainers.image.title="scryer-transcode-worker" \
      org.opencontainers.image.licenses="GPL-3.0-or-later" \
      org.opencontainers.image.source="${SOURCE_URL}" \
      org.opencontainers.image.revision="${REVISION}"

COPY --from=build /stage/ /
# ffmpeg's licence, the licences of the libraries linked into it, and where
# its source is.
COPY --chmod=0644 ffmpeg/${TARGETARCH}/COPYING.GPLv3 ffmpeg/${TARGETARCH}/SOURCE.txt \
     ffmpeg/${TARGETARCH}/version.txt ffmpeg/${TARGETARCH}/scryer-configure.txt \
     /usr/share/licenses/scryer-ffmpeg/
COPY ffmpeg/${TARGETARCH}/licenses/ /usr/share/licenses/scryer-ffmpeg/licenses/
COPY --chmod=0755 bin/${TARGETARCH}/scryer-transcode-worker /usr/local/bin/scryer-transcode-worker
# The FreeMKV helper, which the worker runs from beside itself.
COPY --chmod=0755 bin/${TARGETARCH}/scryer-optical-freemkv /usr/local/bin/scryer-optical-freemkv
# The worker's licence, and the licences of the crates the helper links.
COPY --chmod=0644 bin/LICENSE /usr/share/licenses/scryer-transcode/LICENSE
COPY --chmod=0644 bin/${TARGETARCH}/THIRD-PARTY-NOTICES.txt /usr/share/licenses/scryer-transcode/THIRD-PARTY-NOTICES.txt
# The state and scratch folders, owned by the user the image runs as.
COPY --chown=65532:65532 --chmod=0700 rootfs/ /

# ffmpeg finds libva, and its Quick Sync dispatcher the runtime, here.
ENV LD_LIBRARY_PATH=/opt/scryer/lib
# NVIDIA's toolkit injects the driver libraries NVENC, NVDEC and CUDA need
# when these capabilities are requested; nothing NVIDIA is in the image.
ENV NVIDIA_DRIVER_CAPABILITIES=compute,video
# ffmpeg starts: every library it needs is in the image.
RUN ["/opt/scryer/bin/ffmpeg", "-hide_banner", "-version"]

USER 65532:65532
VOLUME ["/var/lib/scryer-transcode/state", "/scratch"]
# Arguments given to the container follow these. The enrolment string comes
# from a mounted secret: `--enrol-file <path>`.
ENTRYPOINT ["/usr/local/bin/scryer-transcode-worker", "--image", \
            "--ffmpeg", "/opt/scryer/bin/ffmpeg", \
            "--state", "/var/lib/scryer-transcode/state", \
            "--scratch", "/scratch"]
