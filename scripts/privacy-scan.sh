#!/usr/bin/env bash
# Fail if tracked files (or an explicit list of paths) contain material that
# must never be published: private keys, personal emails, absolute user paths,
# private network addresses. Patterns are generic on purpose; this file must
# never contain a real name, hostname or address.
#
# Usage: scripts/privacy-scan.sh [path ...]   (default: every tracked file)
set -u

if [ "$#" -gt 0 ]; then
  files=("$@")
else
  mapfile -t files < <(git ls-files -z | tr '\0' '\n')
fi

fail=0
report() { printf 'privacy-scan: %s: %s\n' "$1" "$2" >&2; fail=1; }

scan() { # description, pattern, [extra grep args]
  local desc="$1" pattern="$2"
  shift 2
  local hits
  hits=$(grep -InE "$@" -e "$pattern" -- "${files[@]}" 2>/dev/null | grep -v 'privacy-scan:allow' | head -5)
  [ -n "$hits" ] && report "$desc" "$(printf '%s' "$hits" | cut -d: -f1,2 | tr '\n' ' ')"
}

scan "private key block" '-----BEGIN ([A-Z0-9 ]+ )?PRIVATE KEY-----'
scan "Windows user-profile path" '[A-Za-z]:\\\\?Users\\\\?[A-Za-z0-9._-]+'
scan "Unix home path" '(^|[^A-Za-z0-9_])/(home|Users)/[A-Za-z0-9._-]+/'
scan "private IPv4 address" '(^|[^0-9.])(192\.168|10\.[0-9]{1,3}|172\.(1[6-9]|2[0-9]|3[01]))\.[0-9]{1,3}\.[0-9]{1,3}([^0-9]|$)'
# Any email address that is not a documented-safe form.
hits=$(grep -InoE -- '[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}' "${files[@]}" 2>/dev/null \
  | grep -vE '@users\.noreply\.github\.com|noreply@anthropic\.com|noreply@github\.com|@example\.(com|org)$' | head -5)
[ -n "$hits" ] && report "email address" "$(printf '%s' "$hits" | cut -d: -f1,2 | tr '\n' ' ')"

# Files that should never be tracked at all.
for f in "${files[@]}"; do
  case "$f" in
    *.pem|*.key|*.p12|*.pfx|*.pcap|*.pcapng|*.har) report "forbidden file type" "$f" ;;
  esac
done

if [ "$fail" -ne 0 ]; then
  echo "privacy-scan: FAILED (add 'privacy-scan:allow' on a line only for a documented placeholder)" >&2
  exit 1
fi
echo "privacy-scan: ok (${#files[@]} files)"
