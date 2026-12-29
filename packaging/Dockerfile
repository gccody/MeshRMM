# The MeshRMM server image, made from the unpacked release tarballs:
#
#   scripts/package-server.sh ... leaves dist/release/image/linux-<arch>/
#   docker buildx build --platform linux/amd64,linux/arm64 -f packaging/Dockerfile dist/release/image
#
# Run it with --network host: publishing the 1,024 TURN relay ports one by one
# is slow and memory-hungry with Docker's userland proxy. The server runs as an
# unprivileged user, so it can bind 443 only with Docker's default network,
# which lets containers bind any port; with --network host, run it with
# --user 0:0. It needs no configuration: it is set up at its website, whose
# settings are in /var/lib/meshrmm with the rest of its data, so keep that on a
# volume. MESHRMM_* environment variables or a file mounted at
# /etc/meshrmm/server.toml can fix settings the website then can't change.

# PostgreSQL's client programs, which backing up and restoring a PostgreSQL
# database needs, with the musl libraries they are linked to. Unpacked for
# the image's architecture on the building machine's own, so nothing here is
# emulated.
FROM --platform=$BUILDPLATFORM public.ecr.aws/docker/library/alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf AS postgres
ARG TARGETARCH
RUN set -eu; \
    case "$TARGETARCH" in \
        amd64) arch=x86_64 ;; \
        arm64) arch=aarch64 ;; \
        *) echo "Unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    apk add --quiet --no-cache --no-scripts --initdb --root /client --arch "$arch" \
        --keys-dir "/usr/share/apk/keys/$arch" --repositories-file /etc/apk/repositories \
        postgresql18-client; \
    mkdir -p /out/bin /out/lib /out/loader; \
    cd /client; \
    cp usr/libexec/postgresql18/pg_dump usr/libexec/postgresql18/pg_restore \
        usr/libexec/postgresql18/psql /out/bin/; \
    cp -P usr/lib/*.so.* /out/lib/; \
    cp lib/ld-musl-* /out/loader/

FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab

ARG TARGETARCH
COPY linux-${TARGETARCH}/bin/meshrmm-server /usr/bin/meshrmm-server
COPY linux-${TARGETARCH}/libexec/meshrmm/ /usr/libexec/meshrmm/
COPY linux-${TARGETARCH}/share/meshrmm/ /usr/share/meshrmm/
COPY linux-${TARGETARCH}/share/doc/meshrmm/ /usr/share/doc/meshrmm/
COPY linux-${TARGETARCH}/etc/meshrmm/server.example.toml /etc/meshrmm/server.example.toml
COPY --from=postgres /out/bin/ /usr/bin/
COPY --from=postgres /out/lib/ /usr/lib/
COPY --from=postgres /out/loader/ /lib/
# An empty directory, so a new volume here belongs to the server's user.
COPY --chown=65532:65532 data/ /var/lib/meshrmm/

ENV MESHRMM_DATA_DIR=/var/lib/meshrmm
VOLUME ["/var/lib/meshrmm"]
EXPOSE 443/tcp 3478/udp 23000-24023/udp
USER nonroot
ENTRYPOINT ["/usr/bin/meshrmm-server"]
CMD ["serve"]
