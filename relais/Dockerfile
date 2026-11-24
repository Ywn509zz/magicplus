# Relais MagicPlus en conteneur : compilé sur la machine qui l'héberge (x86 ou ARM), puis lancé
# dans une image minimale, sous un utilisateur sans droits.
FROM rust:1.98-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN useradd --system --home-dir /data --shell /usr/sbin/nologin magicplus \
    && mkdir -p /data && chown magicplus:magicplus /data
COPY --from=build /src/target/release/magicplus-relais /usr/local/bin/magicplus-relais
USER magicplus
ENV MAGICPLUS_RELAIS_DATA=/data \
    MAGICPLUS_RELAIS_BIND=0.0.0.0:8787
VOLUME ["/data"]
EXPOSE 8787
CMD ["magicplus-relais"]
