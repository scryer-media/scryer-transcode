# The all-in-one worker image: the worker, jellyfin-ffmpeg with its GPU
# libraries, and a launcher that checks devices and ffmpeg before it starts
# the worker. The worker binary is the release's static musl build, staged
# into bin/<arch>/ by the release workflow.

ARG DEBIAN_RELEASE=trixie
# The base image's index digest (`sha256:…`). The release workflow requires
# it; a local build without it takes whatever the tag points at.
ARG DEBIAN_DIGEST=""

FROM debian:${DEBIAN_RELEASE}-slim${DEBIAN_DIGEST:+@${DEBIAN_DIGEST}}

ARG DEBIAN_RELEASE
ARG TARGETARCH
# The jellyfin-ffmpeg package (major in the name) from the Jellyfin
# repository; its ffmpeg lands under /usr/lib/jellyfin-ffmpeg.
ARG JELLYFIN_FFMPEG_PACKAGE=jellyfin-ffmpeg8
# Exact package versions (`apt-get install pkg=version`). The release
# workflow requires the jellyfin-ffmpeg one; empty means the newest.
ARG JELLYFIN_FFMPEG_VERSION=""
ARG INTEL_VA_DRIVER_VERSION=""
ARG MESA_VA_DRIVERS_VERSION=""
# The only key apt trusts for the Jellyfin repository. The build stops if
# the downloaded key file holds any other key.
ARG JELLYFIN_KEY_FINGERPRINT=4918AABC486CA052358D778D49023CD01DE21A7B
# Set by the release workflow; a local build leaves them empty.
ARG SOURCE_URL=""
ARG REVISION=""

LABEL org.opencontainers.image.title="scryer-transcode-worker" \
      org.opencontainers.image.licenses="GPL-3.0-or-later" \
      org.opencontainers.image.source="${SOURCE_URL}" \
      org.opencontainers.image.revision="${REVISION}"

# On amd64 both VA-API drivers come from Debian main, or the build fails. The
# non-free Intel build needs the non-free component, which this image does
# not enable.
RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates curl gnupg; \
    install -d -m 0755 /etc/apt/keyrings; \
    curl -fsSL https://repo.jellyfin.org/jellyfin_team.gpg.key -o /tmp/jellyfin.key; \
    fprs="$(gpg --show-keys --with-colons /tmp/jellyfin.key | awk -F: '$1 == "pub" { want = 1; next } want && $1 == "fpr" { print $10; want = 0 }')"; \
    if [ "$fprs" != "$JELLYFIN_KEY_FINGERPRINT" ]; then \
        echo "the Jellyfin key file holds [$fprs], expected [$JELLYFIN_KEY_FINGERPRINT]" >&2; exit 1; \
    fi; \
    gpg --dearmor -o /etc/apt/keyrings/jellyfin.gpg /tmp/jellyfin.key; \
    rm -f /tmp/jellyfin.key; \
    printf 'Types: deb\nURIs: https://repo.jellyfin.org/debian\nSuites: %s\nComponents: main\nArchitectures: %s\nSigned-By: /etc/apt/keyrings/jellyfin.gpg\n' \
        "$DEBIAN_RELEASE" "$TARGETARCH" > /etc/apt/sources.list.d/jellyfin.sources; \
    apt-get update; \
    apt-get install -y --no-install-recommends "${JELLYFIN_FFMPEG_PACKAGE}${JELLYFIN_FFMPEG_VERSION:+=$JELLYFIN_FFMPEG_VERSION}"; \
    if [ "$TARGETARCH" = amd64 ]; then \
        apt-get install -y --no-install-recommends \
            "intel-media-va-driver${INTEL_VA_DRIVER_VERSION:+=$INTEL_VA_DRIVER_VERSION}" \
            "mesa-va-drivers${MESA_VA_DRIVERS_VERSION:+=$MESA_VA_DRIVERS_VERSION}"; \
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
