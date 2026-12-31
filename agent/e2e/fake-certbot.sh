#!/bin/sh
# Stand-in for certbot in the e2e test: checks the webroot challenge over HTTP like Let's Encrypt
# would, then writes a self-signed certificate where certbot puts the real one.
cmd=$1; shift
root=; name=; www=0; domains=
while [ $# -gt 0 ]; do
    case "$1" in
        -w) root=$2; shift ;;
        --cert-name) name=$2; shift ;;
        --email) shift ;;
        -d) case "$2" in www.*) www=1 ;; esac; domains="$domains $2"; shift ;;
    esac
    shift
done
live=/etc/letsencrypt/live/$name
if [ "$cmd" = delete ]; then rm -rf "$live"; exit 0; fi
[ "$www" = 1 ] && exit 1 # pretend www.<domain> has no DNS record
mkdir -p "$root/.well-known/acme-challenge"
echo "token-$$" > "$root/.well-known/acme-challenge/probe"
chmod -R a+rX "$root/.well-known"
sleep 1 # the real check also arrives a moment after nginx was told to reload
ok=1
for d in $domains; do
    case "$d" in nodns.*) ok=0 ;; esac # a domain that points somewhere else
    [ "$(curl -s -H "Host: $d" http://127.0.0.1/.well-known/acme-challenge/probe)" = "token-$$" ] || ok=0
done
rm -rf "$root/.well-known"
[ "$ok" = 1 ] || exit 1
mkdir -p "$live"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=$name" \
    -keyout "$live/privkey.pem" -out "$live/fullchain.pem" 2>/dev/null
