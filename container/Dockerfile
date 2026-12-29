# The all-in-one worker image: the worker, Scryer's ffmpeg as released, the
# GPU user space ffmpeg loads at run time, and MakeMKV. Distroless: no shell,
# no package manager.
#
# Before the build, prepare.sh puts in this folder, for one architecture:
#
#   ffmpeg.sh    gets the released ffmpeg that ffmpeg-version names into
#                ffmpeg/<arch>/, after verifying the release's signature and
#                the archive's checksums
#   fetch.sh     fetches the GPU user space's pinned sources (sources.txt)
#                into src/
#   makemkv-fetch.sh  fetches MakeMKV's pinned archives (makemkv.txt) into
#                makemkv/
#   bin/<arch>/  holds the release's static musl worker, its FreeMKV helper
#                scryer-optical-freemkv, its MakeMKV helper
#                scryer-optical-makemkv, linked to glibc
#                (makemkv-helper.sh), and the helpers'
#                THIRD-PARTY-NOTICES.txt; bin/ FindVUK's community key file
#                findvuk-keydb.cfg with its source and date, and LICENSE, the
#                worker's licence; rootfs/ the empty state and scratch folders
#
# The build stages compile without network. The first builds the GPU user
# space with Debian 13's compiler (gpu.sh), so its C++ libraries need
# only the libstdc++ the distroless base carries, and installs it at
# /opt/scryer, its path in the image: libva and libdrm, Mesa's VA drivers
# (AMD radeonsi, and d3d12 for WSL2: two names for one libgallium) and
# RADV, the Vulkan loader, and on amd64 Intel's iHD VA driver and Quick
# Sync runtime. ffmpeg is the released file unchanged. It names no
# library folder of its own, so the image sets LD_LIBRARY_PATH to
# /opt/scryer/lib: the loader finds libva there, and ffmpeg's Quick Sync
# dispatcher the runtime.
#
# The other stage (makemkv.sh) puts MakeMKV where its own installer does:
# makemkvcon, unchanged, in /usr/bin, where the worker finds it on PATH; its
# data in /usr/share/MakeMKV; and the libraries built from its source in
# /usr/lib. One of those, libmmbd, is loaded by the worker's MakeMKV
# helper, a program of its own that is linked to glibc: the static worker
# cannot load a library. There is no Java runtime in the image. A read needs a
# registration and the drive's device nodes, which arrive at run time.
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

FROM ${DEBIAN} AS makemkv
# Debian's ffmpeg source package comes with the packages, so the build itself
# needs no network.
RUN sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/debian.sources \
    && apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential pkgconf libexpat1-dev libssl-dev zlib1g-dev libcurl4t64 \
    && mkdir /ffmpeg-source && cd /ffmpeg-source \
    && apt-get source --download-only ffmpeg \
    && rm -rf /var/lib/apt/lists/*
ARG JOBS=8
COPY --from=base /usr/lib /base-usr-lib
RUN --network=none --mount=type=bind,source=makemkv,target=/makemkv \
    --mount=type=bind,source=makemkv.sh,target=/makemkv.sh \
    --mount=type=bind,source=needed.sh,target=/needed.sh \
    sh /makemkv.sh /makemkv /ffmpeg-source "/base-usr-lib/$(uname -m)-linux-gnu" /stage "$JOBS"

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
    --mount=type=bind,source=needed.sh,target=/needed.sh \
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
COPY --from=makemkv /stage/ /
# ffmpeg's licence, the licences of the libraries linked into it, and where
# its source is.
COPY --chmod=0644 ffmpeg/${TARGETARCH}/COPYING.GPLv3 ffmpeg/${TARGETARCH}/SOURCE.txt \
     ffmpeg/${TARGETARCH}/version.txt ffmpeg/${TARGETARCH}/scryer-configure.txt \
     /usr/share/licenses/scryer-ffmpeg/
COPY ffmpeg/${TARGETARCH}/licenses/ /usr/share/licenses/scryer-ffmpeg/licenses/
COPY --chmod=0755 bin/${TARGETARCH}/scryer-transcode-worker /usr/local/bin/scryer-transcode-worker
# The FreeMKV helper, which the worker runs from beside itself.
COPY --chmod=0755 bin/${TARGETARCH}/scryer-optical-freemkv /usr/local/bin/scryer-optical-freemkv
# The MakeMKV helper, which the worker runs from beside itself too.
COPY --chmod=0755 bin/${TARGETARCH}/scryer-optical-makemkv /usr/local/bin/scryer-optical-makemkv
# FindVUK's community key file, which the worker finds beside itself and gives
# the FreeMKV helper after the operator's own, and where it is from.
COPY --chmod=0644 bin/findvuk-keydb.cfg bin/findvuk-keydb.txt /usr/local/bin/
# The worker's licence, and the licences of the crates the helpers link.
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
