#!/bin/sh
# hc-proxy: homeCore's https front door (ghcr.io/homecore-io/hc-proxy).
#
# Caddy in front of the web app. This script writes Caddy's settings from the
# environment, keeps the certificates it is responsible for current, runs
# Caddy, and writes what it found to $DATA/public/status.json for the app to
# show. Nothing it writes holds a secret: a DNS token stays in the
# environment and Caddy reads it from there ({env.HC_DNS_TOKEN}).
#
# HC_TLS_MODE picks the certificate:
#
#   self-signed  (default) one certificate homeCore makes for its own names
#                and addresses: this machine's name, <name>.local,
#                homecore.local, localhost, the machine's IPv4 addresses and
#                anything in HC_ADDRESSES. Browsers warn until a device
#                trusts it. It is remade when a name or address it lacks
#                turns up, or 30 days before it expires (it lasts 800 days,
#                under Apple's 825-day limit). It can't vouch for any other
#                site: it is limited (name constraints) to the names it holds.
#   dns          Let's Encrypt for HC_DOMAIN, proved through the DNS provider
#                (HC_DNS_PROVIDER, HC_DNS_TOKEN). Nothing has to reach this
#                house from the internet; HC_DOMAIN can point at a home address.
#   http         Let's Encrypt for HC_DOMAIN, proved over port 80, which the
#                internet must reach (HC_HTTP_PORT, 80 unless set).
#   files        a certificate and key you provide and renew yourself
#                (HC_CERT_FILE, HC_KEY_FILE). Changed files are picked up.
#
# In dns and http mode the self-signed certificate still answers for every
# other name and address, so the house's plain address keeps working.
#
# Every problem is logged and written into status.json as `problem`.

set -eu

MODE="${HC_TLS_MODE:-self-signed}"
PORT="${HC_HTTPS_PORT:-8443}"
UPSTREAM="${HC_UPSTREAM:-127.0.0.1:3001}"
DATA="${HC_PROXY_DATA:-/data}"
CONF_DIR="${HC_PROXY_CONFIG:-/config}"
CHECK_EVERY="${HC_PROXY_CHECK_SECONDS:-300}"
CADDY="${HC_CADDY:-caddy}"

SELF="$DATA/self-signed"
PUBLIC="$DATA/public"
CADDYFILE="$CONF_DIR/Caddyfile"
ADMIN="unix/$DATA/admin.sock"
DAYS=800
RENEW_SECONDS=$((30 * 86400))
WARN_SECONDS=$((14 * 86400))
# How long a Let's Encrypt certificate may be missing after start before that
# counts as a problem: Caddy retries on its own, with growing waits.
ACME_GRACE=600

export XDG_DATA_HOME="$DATA"
export XDG_CONFIG_HOME="$CONF_DIR"

log() { echo "hc-proxy: $*" >&2; }
warn() { echo "hc-proxy: WARNING: $*" >&2; }
die() {
	echo "hc-proxy: ERROR: $*" >&2
	exit 1
}

started=$(date +%s)
problem=""
remade=""

# ── Names ────────────────────────────────────────────────────────────────────

is_ipv4() { echo "$1" | grep -Eq '^[0-9]{1,3}(\.[0-9]{1,3}){3}$'; }
is_ipv6() { echo "$1" | grep -Eq '^[0-9a-f:]+$' && case $1 in *:*) true ;; *) false ;; esac; }
is_dns() { echo "$1" | grep -Eq '^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*$'; }

# This machine's IPv4 addresses, leaving out Docker's and other virtual
# bridges. IPv6 addresses change on their own (privacy addresses), so they
# are only taken from HC_ADDRESSES.
host_addresses() {
	ip -o -4 addr show scope global 2>/dev/null | awk '{print $2, $4}' |
		while read -r dev addr; do
			dev=${dev%%@*}
			dev=${dev%:}
			case $dev in
			docker* | br-* | veth* | virbr* | cni* | flannel* | cali* | podman* | lxc* | lxd* | kube*) continue ;;
			esac
			echo "${addr%/*}"
		done
}

# Every name and address the self-signed certificate should hold, one per
# line, sorted. A value in HC_ADDRESSES that is neither is warned about and
# left out.
wanted_names() {
	host=$(hostname 2>/dev/null || cat /etc/hostname 2>/dev/null || true)
	host=$(echo "$host" | tr 'A-Z' 'a-z')
	host=${host%.local}
	{
		echo localhost
		echo homecore.local
		echo 127.0.0.1
		echo ::1
		if [ -n "$host" ] && is_dns "$host"; then
			echo "$host"
			case $host in *.*) ;; *) echo "$host.local" ;; esac
		fi
		host_addresses
		for a in $(echo "${HC_ADDRESSES:-}" | tr ',' ' ' | tr 'A-Z' 'a-z'); do
			if is_ipv4 "$a" || is_ipv6 "$a" || is_dns "$a"; then
				echo "$a"
			else
				warn "HC_ADDRESSES: \"$a\" is not a name or an address; left out"
			fi
		done
	} | sort -u
}

# ── The self-signed certificate ──────────────────────────────────────────────

# An IPv6 address's name-constraint mask: all ones (one address).
V6_ONE="FFFF:FFFF:FFFF:FFFF:FFFF:FFFF:FFFF:FFFF"

make_self_signed() {
	names=$1
	first=$(echo "$names" | grep -v -e '^localhost$' -e '^homecore.local$' | while read -r n; do
		is_dns "$n" && ! is_ipv4 "$n" && echo "$n" && break
	done)
	[ -n "$first" ] || first=homecore.local
	cnf="$SELF/openssl.cnf"
	{
		echo "[req]"
		echo "prompt = no"
		echo "distinguished_name = dn"
		echo "x509_extensions = ext"
		echo "[dn]"
		echo "O = homeCore"
		echo "CN = $first"
		echo "[ext]"
		# A self-signed certificate is its own root: CA:TRUE is what lets
		# iPhones and iPads trust it. pathlen:0 and the name constraints keep
		# it from vouching for anything else.
		echo "basicConstraints = critical, CA:TRUE, pathlen:0"
		echo "keyUsage = critical, digitalSignature, keyCertSign"
		echo "extendedKeyUsage = serverAuth"
		echo "subjectKeyIdentifier = hash"
		echo "subjectAltName = @alt"
		echo "nameConstraints = critical, @nc"
		echo "[alt]"
		d=0
		i=0
		for n in $names; do
			if is_ipv4 "$n" || is_ipv6 "$n"; then
				i=$((i + 1))
				echo "IP.$i = $n"
			else
				d=$((d + 1))
				echo "DNS.$d = $n"
			fi
		done
		echo "[nc]"
		k=0
		for n in $names; do
			k=$((k + 1))
			if is_ipv4 "$n"; then
				echo "permitted;IP.$k = $n/255.255.255.255"
			elif is_ipv6 "$n"; then
				echo "permitted;IP.$k = $n/$V6_ONE"
			else
				echo "permitted;DNS.$k = $n"
			fi
		done
	} >"$cnf"
	(
		umask 077
		openssl req -x509 -new -config "$cnf" -days "$DAYS" \
			-newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
			-keyout "$SELF/key.new" -out "$SELF/cert.new" 2>"$SELF/openssl.err"
	) || {
		warn "openssl could not make the certificate: $(cat "$SELF/openssl.err")"
		return 1
	}
	chmod 600 "$SELF/key.new"
	chmod 644 "$SELF/cert.new"
	mv "$SELF/key.new" "$SELF/key.pem"
	mv "$SELF/cert.new" "$SELF/cert.pem"
	echo "$names" >"$SELF/names"
	echo "$first" >"$SELF/first"
	log "made a self-signed certificate for: $(echo "$names" | tr '\n' ' ')"
	log "its fingerprint (SHA-256), to check before trusting it: $(openssl x509 -in "$SELF/cert.pem" -noout -fingerprint -sha256 | sed 's/^.*=//')"
}

# Makes or remakes the certificate when it is missing, lacks a wanted name,
# or is near its end. Sets remade=yes when it did.
ensure_self_signed() {
	mkdir -p "$SELF"
	names=$(wanted_names)
	why=""
	if [ ! -s "$SELF/cert.pem" ] || [ ! -s "$SELF/key.pem" ] || [ ! -s "$SELF/names" ]; then
		why="there is none yet"
	elif ! openssl x509 -in "$SELF/cert.pem" -noout -checkend "$RENEW_SECONDS" >/dev/null 2>&1; then
		why="it expires within 30 days"
	else
		missing=$(echo "$names" | while read -r n; do grep -qxF "$n" "$SELF/names" || echo "$n"; done)
		[ -z "$missing" ] || why="it lacks $(echo "$missing" | tr '\n' ' ')"
	fi
	[ -n "$why" ] || return 0
	log "making the self-signed certificate: $why"
	if make_self_signed "$names"; then
		remade=yes
	else
		problem="The self-signed certificate could not be made. See the proxy's log."
	fi
}

# ── Caddy's settings ─────────────────────────────────────────────────────────

dns_block() {
	case "${HC_DNS_PROVIDER:-}" in
	cloudflare) echo "dns cloudflare {env.HC_DNS_TOKEN}" ;;
	duckdns) echo "dns duckdns {env.HC_DNS_TOKEN}" ;;
	desec) printf 'dns desec {\n\t\t\ttoken {env.HC_DNS_TOKEN}\n\t\t}\n' ;;
	porkbun) printf 'dns porkbun {\n\t\t\tapi_key {env.HC_DNS_TOKEN}\n\t\t\tapi_secret_key {env.HC_DNS_SECRET}\n\t\t}\n' ;;
	# Route 53 takes the usual AWS_* variables.
	route53) echo "dns route53" ;;
	"") die "HC_TLS_MODE=dns needs HC_DNS_PROVIDER: cloudflare, duckdns, desec, porkbun or route53" ;;
	*) die "HC_DNS_PROVIDER \"$HC_DNS_PROVIDER\" isn't one this proxy has: cloudflare, duckdns, desec, porkbun or route53" ;;
	esac
}

check_settings() {
	case "$PORT" in '' | *[!0-9]*) die "HC_HTTPS_PORT \"$PORT\" isn't a port number" ;; esac
	case "$MODE" in
	self-signed) ;;
	dns | http)
		[ -n "${HC_DOMAIN:-}" ] || die "HC_TLS_MODE=$MODE needs HC_DOMAIN, the name to get a certificate for"
		is_dns "$(echo "$HC_DOMAIN" | tr 'A-Z' 'a-z')" || die "HC_DOMAIN \"$HC_DOMAIN\" isn't a domain name"
		if [ "$MODE" = dns ]; then
			dns_block >/dev/null
			case "$HC_DNS_PROVIDER" in
			route53) ;;
			*) [ -n "${HC_DNS_TOKEN:-}" ] || die "HC_TLS_MODE=dns needs HC_DNS_TOKEN, the $HC_DNS_PROVIDER API token" ;;
			esac
			if [ "$HC_DNS_PROVIDER" = porkbun ] && [ -z "${HC_DNS_SECRET:-}" ]; then
				die "Porkbun needs HC_DNS_TOKEN (the API key) and HC_DNS_SECRET (the secret API key)"
			fi
		fi
		;;
	files)
		[ -n "${HC_CERT_FILE:-}" ] && [ -n "${HC_KEY_FILE:-}" ] ||
			die "HC_TLS_MODE=files needs HC_CERT_FILE and HC_KEY_FILE, as paths inside this container"
		[ -r "$HC_CERT_FILE" ] || die "HC_CERT_FILE $HC_CERT_FILE can't be read"
		[ -r "$HC_KEY_FILE" ] || die "HC_KEY_FILE $HC_KEY_FILE can't be read"
		;;
	*) die "HC_TLS_MODE \"$MODE\" isn't one of: self-signed, dns, http, files" ;;
	esac
}

write_caddyfile() {
	mkdir -p "$CONF_DIR"
	domain=$(echo "${HC_DOMAIN:-}" | tr 'A-Z' 'a-z')
	{
		echo "# Written by hc-proxy at every start, from the environment. Edits are lost."
		echo "{"
		echo "	admin $ADMIN"
		echo "	persist_config off"
		echo "	https_port $PORT"
		[ "$MODE" = http ] && echo "	http_port ${HC_HTTP_PORT:-80}"
		echo "	auto_https disable_redirects"
		[ "$MODE" != files ] && echo "	default_sni $(cat "$SELF/first")"
		[ -n "${HC_ACME_EMAIL:-}" ] && echo "	email {env.HC_ACME_EMAIL}"
		echo "}"
		echo
		echo "(homecore) {"
		if [ "$MODE" != files ]; then
			# The self-signed certificate, for a device to download and trust.
			echo "	handle /.well-known/homecore/certificate.crt {"
			echo "		header Content-Type application/x-x509-ca-cert"
			echo "		header Cache-Control no-store"
			echo "		rewrite * /homecore.crt"
			echo "		root * $PUBLIC"
			echo "		file_server"
			echo "	}"
		fi
		echo "	reverse_proxy $UPSTREAM"
		echo "}"
		echo
		case "$MODE" in
		dns)
			echo "https://$domain:$PORT {"
			echo "	tls {"
			echo "		$(dns_block)"
			# Public resolvers to see the record: a home DNS server may
			# answer for the domain itself and never show it.
			echo "		resolvers 1.1.1.1 9.9.9.9"
			echo "	}"
			echo "	import homecore"
			echo "}"
			echo
			;;
		http)
			echo "https://$domain:$PORT {"
			echo "	tls {"
			echo "		issuer acme {"
			echo "			disable_tlsalpn_challenge"
			echo "		}"
			echo "	}"
			echo "	import homecore"
			echo "}"
			echo
			;;
		esac
		echo "https://:$PORT {"
		if [ "$MODE" = files ]; then
			echo "	tls {env.HC_CERT_FILE} {env.HC_KEY_FILE}"
		else
			echo "	tls $SELF/cert.pem $SELF/key.pem"
		fi
		echo "	import homecore"
		echo "}"
	} >"$CADDYFILE.new"
	mv "$CADDYFILE.new" "$CADDYFILE"
}

# ── What is served, for the app ──────────────────────────────────────────────

json_str() { printf '"%s"' "$(echo "$1" | sed 's/\\/\\\\/g; s/"/\\"/g')"; }

# One certificate as JSON: kind, file.
cert_json() {
	kind=$1
	file=$2
	end=$(openssl x509 -in "$file" -noout -enddate -dateopt iso_8601 2>/dev/null | sed 's/^notAfter=//')
	fp=$(openssl x509 -in "$file" -noout -fingerprint -sha256 2>/dev/null | sed 's/^.*=//')
	issuer=$(openssl x509 -in "$file" -noout -issuer -nameopt oneline 2>/dev/null | sed 's/^issuer=//')
	names=$(openssl x509 -in "$file" -noout -ext subjectAltName 2>/dev/null | tail -n +2 |
		tr ',' '\n' | sed 's/^ *//; s/^DNS://; s/^IP Address://' | grep -v '^$' || true)
	printf '{"kind":%s,"expires":%s,"fingerprint_sha256":%s,"issuer":%s,"names":[' \
		"$(json_str "$kind")" "$(json_str "$end")" "$(json_str "$fp")" "$(json_str "$issuer")"
	sep=""
	for n in $names; do
		printf '%s%s' "$sep" "$(json_str "$n")"
		sep=","
	done
	printf ']}'
}

acme_cert_file() {
	domain=$(echo "$HC_DOMAIN" | tr 'A-Z' 'a-z')
	find "$DATA/caddy/certificates" -name "$domain.crt" 2>/dev/null | head -n 1
}

# The certificate checks that can't happen at start: a Let's Encrypt
# certificate that never came or isn't being renewed, your own one running out.
check_served() {
	case "$MODE" in
	dns | http)
		f=$(acme_cert_file)
		if [ -z "$f" ]; then
			if [ $(($(date +%s) - started)) -gt "$ACME_GRACE" ]; then
				problem="No certificate for $HC_DOMAIN from Let's Encrypt yet. The proxy's log says why."
			fi
		elif ! openssl x509 -in "$f" -noout -checkend "$WARN_SECONDS" >/dev/null 2>&1; then
			problem="The certificate for $HC_DOMAIN runs out within 14 days and hasn't been renewed. The proxy's log says why."
		fi
		;;
	files)
		if ! openssl x509 -in "$HC_CERT_FILE" -noout -checkend 0 >/dev/null 2>&1; then
			problem="Your certificate ($HC_CERT_FILE) has run out. Replace it with a new one."
		elif ! openssl x509 -in "$HC_CERT_FILE" -noout -checkend "$WARN_SECONDS" >/dev/null 2>&1; then
			problem="Your certificate ($HC_CERT_FILE) runs out within 14 days. Replace it with a new one."
		fi
		;;
	esac
	[ -z "$problem" ] || warn "$problem"
}

write_status() {
	mkdir -p "$PUBLIC"
	if [ -s "$SELF/cert.pem" ]; then
		cp "$SELF/cert.pem" "$PUBLIC/homecore.crt.new"
		mv "$PUBLIC/homecore.crt.new" "$PUBLIC/homecore.crt"
	fi
	{
		printf '{"mode":%s,"https_port":%s,"checked":%s,' \
			"$(json_str "$MODE")" "$PORT" "$(json_str "$(date -u +%Y-%m-%dT%H:%M:%SZ)")"
		printf '"problem":%s,"certificates":[' "$(json_str "$problem")"
		sep=""
		case "$MODE" in
		dns | http)
			f=$(acme_cert_file)
			if [ -n "$f" ]; then
				cert_json lets-encrypt "$f"
				sep=","
			fi
			;;
		files)
			cert_json files "$HC_CERT_FILE"
			sep=","
			;;
		esac
		if [ "$MODE" != files ] && [ -s "$SELF/cert.pem" ]; then
			printf '%s' "$sep"
			cert_json self-signed "$SELF/cert.pem"
		fi
		printf ']}\n'
	} >"$PUBLIC/status.json.new"
	mv "$PUBLIC/status.json.new" "$PUBLIC/status.json"
}

# ── Run ──────────────────────────────────────────────────────────────────────

files_stamp() { [ "$MODE" != files ] || cat "$HC_CERT_FILE" "$HC_KEY_FILE" | cksum; }

reload() {
	log "reloading Caddy: $1"
	"$CADDY" reload --config "$CADDYFILE" --adapter caddyfile --address "$ADMIN" --force ||
		warn "Caddy didn't take the new certificate; it keeps serving the old one"
}

check_settings
mkdir -p "$DATA" "$PUBLIC"
[ "$MODE" = files ] || ensure_self_signed
[ "$MODE" = files ] || [ -s "$SELF/cert.pem" ] || die "there is no certificate to serve"
write_caddyfile
"$CADDY" validate --config "$CADDYFILE" --adapter caddyfile >/dev/null 2>"$DATA/validate.err" ||
	die "Caddy refused the settings: $(grep -v '"level":"info"' "$DATA/validate.err" | tail -n 3)"
check_served
write_status
log "serving https on port $PORT ($MODE), passing it to $UPSTREAM"

rm -f "$DATA/admin.sock"
"$CADDY" run --config "$CADDYFILE" --adapter caddyfile &
caddy_pid=$!
trap 'kill -TERM "$caddy_pid" 2>/dev/null; wait "$caddy_pid"; exit $?' TERM INT

stamp=$(files_stamp)
while :; do
	sleep "$CHECK_EVERY" &
	wait $! || true
	if ! kill -0 "$caddy_pid" 2>/dev/null; then
		wait "$caddy_pid" && code=0 || code=$?
		die "Caddy stopped (exit $code)"
	fi
	problem=""
	remade=""
	[ "$MODE" = files ] || ensure_self_signed
	if [ "$remade" = yes ]; then
		write_caddyfile
		reload "the self-signed certificate was remade"
	fi
	if [ "$MODE" = files ]; then
		now=$(files_stamp)
		if [ "$now" != "$stamp" ]; then
			stamp=$now
			reload "the certificate files changed"
		fi
	fi
	check_served
	write_status
done
