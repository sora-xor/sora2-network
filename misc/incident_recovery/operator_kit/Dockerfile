# Linux AMD64. Build from the unpacked and verified SORA v2 operator kit.
FROM debian:bookworm-slim

RUN apt-get update && apt-get install --no-install-recommends -y \
    ca-certificates libssl3 libstdc++6 python3 zstd && \
    rm -rf /var/lib/apt/lists/* && useradd substrate -u 10000 && \
    mkdir /chain && chown 10000:10000 /chain

WORKDIR /opt/sora-recovery
COPY . .
RUN sha256sum --check --quiet SHA256SUMS

ENV SORA_BASE_PATH=/chain
USER substrate
EXPOSE 30333
ENTRYPOINT ["/opt/sora-recovery/sora-recovery"]
CMD ["run"]
