#!/usr/bin/env bash
# Signe la somme de contrôle d'une version publiée par GitHub et ajoute SHA256SUMS.sig à la
# version. Avec --stable, la passe ensuite en version stable.
#   scripts/signer.sh 1.0.12 [--stable]
set -euo pipefail
version=${1:?"usage : scripts/signer.sh <version> [--stable]"}
version=${version#v}
key=${ONDELYA_CLE:-$HOME/.config/ondelya-signature/cle-privee.pem}
repo=gabter38/ondelya
[ -f "$key" ] || { echo "clé introuvable : $key" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
gh release download "v$version" --repo "$repo" --dir "$work"
(cd "$work" && sha256sum --check --strict SHA256SUMS)
{ printf 'ondelya %s\n' "$version"; cat "$work/SHA256SUMS"; } > "$work/message"
openssl pkeyutl -sign -rawin -inkey "$key" -in "$work/message" -out "$work/SHA256SUMS.sig"
gh release upload "v$version" "$work/SHA256SUMS.sig" --repo "$repo" --clobber
echo "v$version signée"
if [ "${2:-}" = --stable ]; then
  gh release edit "v$version" --repo "$repo" --prerelease=false --latest
  echo "v$version est la version stable"
fi
