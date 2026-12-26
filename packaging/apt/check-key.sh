#!/usr/bin/env bash
# Stop a release whose signing key expires within a year. The .deb carries the
# public key, so an install that gets no newer .deb before the key expires
# cannot update through apt any more, and its own update check is off.
#
# usage: packaging/apt/check-key.sh <gpg key>
# <gpg key> is a key in the caller's keyring. A key without an expiry passes.
set -euo pipefail

if [ $# -ne 1 ]; then
  echo "usage: $0 <gpg key>" >&2
  exit 2
fi

keys="$(gpg --batch --with-colons --list-keys "$1")"
limit=$(($(date +%s) + 365 * 24 * 60 * 60))
found=0
# The primary key and the subkeys that sign: field 7 is the expiry, empty for
# none, and field 12 what the key itself can do, in lower case.
while IFS=: read -r type _ _ _ id _ expires _ _ _ _ can _; do
  case "$type" in pub) ;; sub) [[ "$can" == *s* ]] || continue ;; *) continue ;; esac
  found=1
  if [ -n "$expires" ] && [ "$expires" -lt "$limit" ]; then
    echo "::error::signing key $id expires on $(date -u -d "@$expires" +%F), in less than a year:" \
      "extend it with gpg --quick-set-expire and update the GPG_PRIVATE_KEY secret"
    exit 1
  fi
done <<< "$keys"
[ "$found" = 1 ] || { echo "::error::no key $1" >&2; exit 1; }
