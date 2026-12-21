#!/bin/sh
# Ask for the domain and write the configuration. Then: docker compose up -d
set -eu
cd "$(dirname "$0")"
printf 'Domain of this server (e.g. relay.example.com): '; read -r DOMAIN
printf 'Email for the certificate (Let'"'"'s Encrypt): '; read -r EMAIL
printf 'Port of the relay [8443]: '; read -r RELAY_PORT
RELAY_PORT=${RELAY_PORT:-8443}
case $DOMAIN in *[!a-zA-Z0-9.-]*|'') echo "not a domain: $DOMAIN" >&2; exit 1;; esac
case $RELAY_PORT in *[!0-9]*|'') echo "not a port: $RELAY_PORT" >&2; exit 1;; esac
case $EMAIL in *[!a-zA-Z0-9._%+@-]*|'') echo "not an email address: $EMAIL" >&2; exit 1;; esac

printf 'DOMAIN=%s\nEMAIL=%s\nRELAY_PORT=%s\n' "$DOMAIN" "$EMAIL" "$RELAY_PORT" > .env
CERT=/certificates/caddy/certificates/acme-v02.api.letsencrypt.org-directory/$DOMAIN/$DOMAIN
cat > relay.toml <<T
enable_relay = true
http_bind_addr = "[::]:8080"
enable_quic_addr_discovery = true
relay_urls = ["https://$DOMAIN:$RELAY_PORT/"]

[tls]
https_bind_addr = "[::]:$RELAY_PORT"
quic_bind_addr = "[::]:7842"
hostname = ["$DOMAIN"]
cert_mode = "Reloading"
manual_cert_path = "$CERT.crt"
manual_key_path = "$CERT.key"

# Somebody else could use the relay too: keep each one below a remote
# desktop's needs (40 Mbit/s for 4K) with some to spare.
[limits.client.rx]
bytes_per_second = 12500000
max_burst_bytes = 25000000
T
cat > lookup.toml <<T
pkarr_put_rate_limit = "simple"
data_dir = "/data"

[http]
port = 8080
bind_addr = "0.0.0.0"

# Not needed by GWShell, which looks up over HTTPS; kept inside the container.
[dns]
port = 5300
bind_addr = "127.0.0.1"
default_soa = "ns.$DOMAIN hostmaster.$DOMAIN 0 10800 3600 604800 3600"
default_ttl = 30
origins = ["$DOMAIN.", "."]

[mainline]
enabled = false
T
echo
echo "Next: docker compose up -d --build"
echo "In GWShell, Settings > Remote control > Servers:"
echo "  Relay server:  https://$DOMAIN:$RELAY_PORT"
echo "  Lookup server: https://$DOMAIN/pkarr"
