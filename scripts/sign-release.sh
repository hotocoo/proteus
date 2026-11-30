#!/bin/sh
# Signs release packages for `proteus update`, which installs only a package whose signature the
# public key in crates/vmm/src/config.rs (RELEASE_PUBLIC_KEY) checks.
#
# usage: sign-release.sh <file>...   -> <file>.sig beside each (64 raw bytes, Ed25519 of the file)
#
# The private key comes from the macOS login Keychain (generic password "proteus-release-signing-key",
# the PEM file base64-encoded), or from the PEM file PROTEUS_SIGNING_KEY names. Needs an OpenSSL
# with Ed25519 (Homebrew's; macOS's LibreSSL has none); OPENSSL overrides where it is.
set -eu
[ "$#" -gt 0 ] || { echo "usage: $0 <file>..." >&2; exit 2; }
openssl=${OPENSSL:-/opt/homebrew/opt/openssl@3/bin/openssl}
service=proteus-release-signing-key
key=$(mktemp "${TMPDIR:-/tmp}/proteus-sign.XXXXXX")
trap 'rm -f "$key"' EXIT
if [ -n "${PROTEUS_SIGNING_KEY:-}" ]; then
    cp "$PROTEUS_SIGNING_KEY" "$key"
else
    security find-generic-password -s "$service" -w | base64 -d > "$key"
fi
public=$(mktemp "${TMPDIR:-/tmp}/proteus-public.XXXXXX")
trap 'rm -f "$key" "$public"' EXIT
"$openssl" pkey -in "$key" -pubout -out "$public"
for file in "$@"; do
    "$openssl" pkeyutl -sign -rawin -inkey "$key" -in "$file" -out "$file.sig"
    # Checked at once, so a signature that would make every update fail never ships.
    "$openssl" pkeyutl -verify -rawin -pubin -inkey "$public" -in "$file" -sigfile "$file.sig" >/dev/null
    echo "signed $file"
done
