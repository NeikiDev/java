#!/usr/bin/env bash
# Print the contents of release-checksums.json for one release.
#
# Usage: scripts/release-checksums.sh <tag> <assets-dir>
#
# <assets-dir> holds the release's java-lsp-proxy-*, intellij-lsp-proxy-* and
# gradle-lsp-bridge-* archives. For each archive the script hashes the program inside it, which is
# what the extension checks after Zed has unpacked the download.
set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "usage: $0 <tag> <assets-dir>" >&2
  exit 2
fi
tag=$1
assets=$2

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum | cut -d' ' -f1
  else
    shasum -a 256 | cut -d' ' -f1
  fi
}

entries=()
shopt -s nullglob
for asset in "$assets"/java-lsp-proxy-* "$assets"/intellij-lsp-proxy-* "$assets"/gradle-lsp-bridge-*; do
  name=$(basename "$asset")
  case $name in
    java-lsp-proxy-*) program=java-lsp-proxy ;;
    intellij-lsp-proxy-*) program=intellij-lsp-proxy ;;
    gradle-lsp-bridge-*) program=gradle-lsp-bridge ;;
  esac
  case $name in
    *.zip) hash=$(unzip -p "$asset" "$program.exe" | sha256) ;;
    *.tar.gz) hash=$(tar -xzOf "$asset" "$program" | sha256) ;;
    *)
      echo "unexpected asset: $name" >&2
      exit 1
      ;;
  esac
  entries+=("    \"$name\": \"$hash\"")
done

if [ "${#entries[@]}" -eq 0 ]; then
  echo "no release assets found in $assets" >&2
  exit 1
fi

printf '{\n  "version": "%s",\n  "sha256": {\n' "$tag"
last=$((${#entries[@]} - 1))
for i in "${!entries[@]}"; do
  if [ "$i" -lt "$last" ]; then
    printf '%s,\n' "${entries[$i]}"
  else
    printf '%s\n' "${entries[$i]}"
  fi
done
printf '  }\n}\n'
