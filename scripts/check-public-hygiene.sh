#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Verify public repository hygiene (Apache-2.0 LICENSE, SPDX headers, and zero
# internal infrastructure hostnames or private IPs across all tracked files).
set -euo pipefail

root=.
license_pattern="Apache License"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --root) root="${2:?missing value for --root}" ;;
    --license) license_pattern="${2:?missing value for --license}" ;;
    *) echo "error: unknown option: $1" >&2; exit 2 ;;
  esac
  shift 2
done

cd "$root"
if [ ! -f LICENSE ] || ! grep -q "$license_pattern" LICENSE; then
  echo "error: LICENSE missing or does not match '${license_pattern}'" >&2
  exit 1
fi

if ! grep -qF 'license = "Apache-2.0"' Cargo.toml; then
  echo 'error: Cargo.toml must declare license = "Apache-2.0"' >&2
  exit 1
fi

pattern='(\.hf40\.de|ci-cache[a-z0-9-]*\.forgejo-ci|\.forgejo-ci\.svc(\.cluster\.local)?|edirectory\.local|https?://(10\.|172\.(1[6-9]|2[0-9]|3[01])\.|192\.168\.|100\.(6[4-9]|[7-9][0-9]|1[01][0-9]|12[0-7])\.)[0-9])'

list_files() {
  if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    git ls-files -z
  else
    find . -type f -not -path '*/.git/*' -not -path '*/target/*' -not -path '*/dist/*' -print0 | sed -z 's|^\./||'
  fi
}

checked=0
violations=0
while IFS= read -r -d '' file; do
  [ -f "$file" ] || continue
  checked=$((checked + 1))
  if matches=$(grep -nIE -- "$pattern" "$file" 2>/dev/null); then
    while IFS= read -r line; do
      [[ "$line" == *"public-hygiene: allow"* ]] && continue
      printf '%s:%s\n' "$file" "$line" >&2
      violations=$((violations + 1))
    done <<< "$matches"
  fi
  case "$file" in
    *.rs)
      if ! head -n 5 "$file" | grep -qE '^// SPDX-License-Identifier: Apache-2\.0$'; then
        echo "error: missing Apache-2.0 SPDX header in $file" >&2
        violations=$((violations + 1))
      fi
      ;;
    *.sh)
      if ! head -n 5 "$file" | grep -qE '^# SPDX-License-Identifier: Apache-2\.0$'; then
        echo "error: missing Apache-2.0 SPDX header in $file" >&2
        violations=$((violations + 1))
      fi
      ;;
  esac
done < <(list_files)

if [ "$violations" -gt 0 ]; then
  echo "error: public-hygiene: ${violations} violation(s) detected across ${checked} file(s)" >&2
  exit 1
fi

echo "public-hygiene: ${checked} file(s) passed"
