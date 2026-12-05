# The all-in-one worker image: the worker, jellyfin-ffmpeg with its GPU
# libraries, and a launcher that checks devices and ffmpeg before it starts
# the worker. The worker binary is the release's static musl build, staged
# into bin/<arch>/ by the release workflow.

ARG DEBIAN_RELEASE=trixie

FROM debian:${DEBIAN_RELEASE}-slim

ARG DEBIAN_RELEASE
ARG TARGETARCH
# The jellyfin-ffmpeg package (major in the name) from the Jellyfin
# repository; its ffmpeg lands under /usr/lib/jellyfin-ffmpeg.
ARG JELLYFIN_FFMPEG_PACKAGE=jellyfin-ffmpeg8
# Set by the release workflow; a local build leaves them empty.
ARG SOURCE_URL=""
ARG REVISION=""

LABEL org.opencontainers.image.title="scryer-transcode-worker" \
      org.opencontainers.image.licenses="GPL-3.0-only" \
      org.opencontainers.image.source="${SOURCE_URL}" \
      org.opencontainers.image.revision="${REVISION}"

RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl gnupg; \
    install -d -m 0755 /etc/apt/keyrings; \
    curl -fsSL https://repo.jellyfin.org/jellyfin_team.gpg.key | gpg --dearmor -o /etc/apt/keyrings/jellyfin.gpg; \
    printf 'Types: deb\nURIs: https://repo.jellyfin.org/debian\nSuites: %s\nComponents: main\nArchitectures: %s\nSigned-By: /etc/apt/keyrings/jellyfin.gpg\n' \
        "$DEBIAN_RELEASE" "$TARGETARCH" > /etc/apt/sources.list.d/jellyfin.sources; \
    apt-get update; \
    apt-get install -y --no-install-recommends "$JELLYFIN_FFMPEG_PACKAGE"; \
    if [ "$TARGETARCH" = amd64 ]; then \
        apt-get install -y --no-install-recommends intel-media-va-driver-non-free mesa-va-drivers || \
        apt-get install -y --no-install-recommends mesa-va-drivers; \
    fi; \
    apt-get purge -y curl gnupg; \
    apt-get autoremove -y; \
    rm -rf /var/lib/apt/lists/*; \
    useradd --system --uid 10001 --home-dir /var/lib/scryer-transcode --create-home worker; \
    install -d -o worker -g worker -m 0700 /var/lib/scryer-transcode/state /scratch

COPY --chmod=0755 bin/${TARGETARCH}/scryer-transcode-worker /usr/local/bin/scryer-transcode-worker
COPY --chmod=0755 launcher.sh /usr/local/bin/launcher
# The worker's licence; the bundled ffmpeg's stays with its package under
# /usr/share/doc/<package>/copyright.
COPY --chmod=0644 bin/LICENSE /usr/share/licenses/scryer-transcode/LICENSE

ENV SCRYER_TRANSCODE_FFMPEG=/usr/lib/jellyfin-ffmpeg/ffmpeg
USER worker
VOLUME ["/var/lib/scryer-transcode/state", "/scratch"]
ENTRYPOINT ["/usr/local/bin/launcher"]
