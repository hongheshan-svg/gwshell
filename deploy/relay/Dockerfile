# iroh-relay passes traffic on when two computers cannot connect directly;
# iroh-dns-server is where device codes are published and looked up. Both
# are n0's own programs, built here at the version GWShell uses.
FROM rust:1.92-bookworm AS build
RUN cargo install --locked iroh-relay@1.7.0 --features server \
 && cargo install --locked iroh-dns-server@1.7.0

FROM debian:bookworm-slim
RUN apt-get update -q && apt-get install -y -q --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --home /data iroh && mkdir /data && chown iroh /data
COPY --from=build /usr/local/cargo/bin/iroh-relay /usr/local/cargo/bin/iroh-dns-server /usr/local/bin/
USER iroh
