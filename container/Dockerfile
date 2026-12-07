# The all-in-one worker image: the worker on top of Scryer's ffmpeg image,
# which holds Scryer's ffmpeg build and the GPU user space and nothing else
# (distroless: no shell, no package manager). The worker binary is the
# release's static musl build, staged into bin/<arch>/ by the release
# workflow, which also stages the empty state and scratch folders under
# rootfs/.
#
# Scryer's ffmpeg image is built for amd64 only, so this image is too.

# Scryer's ffmpeg image, and its manifest digest (`sha256:…`). The release
# workflow requires the digest; a local build without it takes whatever the
# tag points at.
ARG FFMPEG_IMAGE=ghcr.io/scryer-media/scryer-ffmpeg
ARG FFMPEG_DIGEST=""

FROM ${FFMPEG_IMAGE}${FFMPEG_DIGEST:+@${FFMPEG_DIGEST}}

ARG TARGETARCH
# Set by the release workflow; a local build leaves them empty.
ARG SOURCE_URL=""
ARG REVISION=""

LABEL org.opencontainers.image.title="scryer-transcode-worker" \
      org.opencontainers.image.licenses="GPL-3.0-or-later" \
      org.opencontainers.image.source="${SOURCE_URL}" \
      org.opencontainers.image.revision="${REVISION}"

COPY --chmod=0755 bin/${TARGETARCH}/scryer-transcode-worker /usr/local/bin/scryer-transcode-worker
# The worker's licence.
COPY --chmod=0644 bin/LICENSE /usr/share/licenses/scryer-transcode/LICENSE
# The state and scratch folders, owned by the user the base image runs as.
COPY --chown=65532:65532 --chmod=0700 rootfs/ /

USER 65532:65532
VOLUME ["/var/lib/scryer-transcode/state", "/scratch"]
# Arguments given to the container follow these. The enrolment string comes
# from a mounted secret: `--enrol-file <path>`.
ENTRYPOINT ["/usr/local/bin/scryer-transcode-worker", "--image", \
            "--ffmpeg", "/opt/scryer/bin/ffmpeg", \
            "--state", "/var/lib/scryer-transcode/state", \
            "--scratch", "/scratch"]
