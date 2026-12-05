# Copies the already-built release binary in — never recompiles.
# `release.yml`'s publish-container job assembles the build context
# as `ctx/<TARGETOS>/<TARGETARCH>/yunta` from the matching GitHub Release
# artifact before invoking `docker buildx build --platform
# linux/amd64,linux/arm64`, so each platform's build picks up its own
# already-compiled binary through Docker's automatic TARGETOS/TARGETARCH
# build args.
# A supported Alpine release, pinned by digest; the package job starts the
# static binary on this same base, read from this line.
FROM alpine:3.24.4@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf

RUN apk add --no-cache git ca-certificates

ARG TARGETOS
ARG TARGETARCH
COPY ctx/${TARGETOS}/${TARGETARCH}/yunta /usr/local/bin/yunta

ENTRYPOINT ["yunta"]
CMD ["--help"]
