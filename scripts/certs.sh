#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
umask 077
mkdir -p certs
cd certs
if [[ -e ca.key || -e ca.pem ]]; then
    echo 'Existing CA left untouched. Use a fresh directory to rotate demo credentials.' >&2
    exit 1
fi
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -sha256 \
  -subj /CN=Drive-Local-CA -keyout ca.key -out ca.pem \
  -addext 'basicConstraints=critical,CA:TRUE' -addext 'keyUsage=critical,keyCertSign,cRLSign'
for name in relay vehicle console observer; do
  usage=clientAuth
  [[ "$name" != relay ]] || usage=serverAuth
  openssl req -nodes -newkey ec -pkeyopt ec_paramgen_curve:P-256 -new -keyout "$name.key" \
    -subj "/CN=$name" -out "$name.csr"
  openssl x509 -req -days 14 -sha256 -in "$name.csr" -CA ca.pem -CAkey ca.key -CAcreateserial \
    -extfile <(printf "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=%s\nsubjectAltName=DNS:%s.local\n" "$usage" "$name") \
    -out "$name.pem"
  rm "$name.csr"
done
echo 'Local development credentials ready (14 days).'

