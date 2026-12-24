# The Linux qualification host: the fleet's pinned musl toolchain, plus what the upstream suite
# finds on a macOS host. It has a C Git on purpose; a pure run must keep it out of reach.
FROM oci.17166969.xyz/owned-tools@sha256:cd325e1e2ad50b6361cab193506fd569072ed7d5cdf0709fb941b918c639efcf AS owned-tools

FROM ghcr.io/joshuarli/musl-toolchain@sha256:c0219cb1f54adf5f28879ca646b21363ef2a0aefcd0b5d08654712ef061454c6
ADD --checksum=sha256:720a05ea4b6dbac75d19bb8fd9540e5083a429f0023aeb2bb08f19f97a1eb8dd https://mirror.17166969.xyz/current/alpine/keys/stuff-078fd572.rsa.pub /etc/apk/keys/stuff-078fd572.rsa.pub
COPY --from=owned-tools /opt/laputa/bin/jaq /usr/local/bin/jaq
RUN apk add --no-cache --repository=https://mirror.17166969.xyz/current/alpine/v3.24/main --repository=https://mirror.17166969.xyz/current/alpine/v3.24/community \
    apache2=2.4.72-r0 \
    apache2-proxy=2.4.72-r0 \
    apache2-ssl=2.4.72-r0 \
    apache2-webdav=2.4.72-r0 \
    curl-dev=8.23.0-r0 \
    expat-dev=2.11.0-r0 \
    gnupg=2.4.9-r1 \
    gzip=1.15-r0 \
    linux-headers=7.0.0-r1 \
    openssh-client-default=10.3_p1-r2 \
    perl=5.42.3-r0 \
    perl-json=4.10-r1 \
    procps-ng=4.0.6-r0 \
    unzip=6.0-r16 \
    zlib-dev=1.4-r0

# The suite skips its permission tests for root, and bubblewrap needs no privilege.
ARG USER_ID=1000
RUN adduser -D -u "$USER_ID" xgit && install -d -o xgit -g xgit /work && chmod 755 /root
USER xgit
ENV RUSTUP_HOME=/root/.rustup RUSTUP_AUTO_INSTALL=0 CARGO_HOME=/work/cargo
WORKDIR /work
