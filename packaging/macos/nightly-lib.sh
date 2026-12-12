# shellcheck shell=bash
# Shared checks for the Apple-silicon Nightly scripts (nightly.sh, nightly-sign.sh, nightly-verify.sh).
# Stable packaging (package.sh) does not source this file. The text checks take tool output
# as arguments, so packaging/macos/nightly_sign_tests.py runs them without macOS.

MAC_NIGHTLY_APP='LoopCraft Nightly.app'
MAC_NIGHTLY_ID='ai.storyteller.loopcraft.nightly'
# The release environment's names, as stable release.yml passes them (packaging/macos/import-cert.sh).
MAC_NIGHTLY_SECRETS=(APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD KEYCHAIN_PASSWORD APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID)

mac_nightly_die() { printf 'error: %s\n' "$*" >&2; exit 2; }

mac_nightly_cpu() {
  case "$1" in
    aarch64) echo arm64 ;;
    x86_64) echo x86_64 ;;
    *) return 1 ;;
  esac
}

# The exact prepared version from the feed asset name, or failure.
mac_nightly_version_from_asset() {
  local name="$1" version
  [[ "$name" =~ ^loopcraft-(.+)-macos-(aarch64|x86_64)-nightly\.zip$ ]] || return 1
  version="${BASH_REMATCH[1]}"
  [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[0-9]+\.[0-9]+\.g[0-9a-f]{12}$ ]] || return 1
  printf '%s\n' "$version"
}

# Every signing and notarization value is set, and the team is one Apple team ID. No ad-hoc fallback.
mac_nightly_require_secrets() {
  local name
  for name in "${MAC_NIGHTLY_SECRETS[@]}"; do
    [[ -n "${!name:-}" ]] || mac_nightly_die "$name is not set: Nightly signing and notarization are required, with no ad-hoc fallback"
  done
  [[ "$APPLE_TEAM_ID" =~ ^[A-Z0-9]{10}$ ]] || mac_nightly_die 'APPLE_TEAM_ID is not an Apple team ID'
  if [[ -n "${NIGHTLY_APPLE_TEAM_ID:-}" && "$NIGHTLY_APPLE_TEAM_ID" != "$APPLE_TEAM_ID" ]]; then
    mac_nightly_die 'the signing team differs from the reviewed Nightly team (NIGHTLY_APPLE_TEAM_ID)'
  fi
}

# One line of `security find-identity -v -p codesigning`: the identity is a Developer ID Application of the team.
mac_nightly_identity_is_team() {
  local line="$1" identity="$2" team="$3"
  [[ "$line" == *" $identity "* && "$line" == *'"Developer ID Application: '*" ($team)\""* ]]
}

# `codesign -d --verbose=2` of the signed bundle: the Nightly identifier, a Developer ID Application of the
# team, a secure timestamp and the hardened runtime.
mac_nightly_check_signature() {
  local details="$1" team="$2" ok=0
  grep -Fqx "Identifier=$MAC_NIGHTLY_ID" <<<"$details" || { echo "error: the bundle is not signed as $MAC_NIGHTLY_ID" >&2; ok=1; }
  grep -q '^Authority=Developer ID Application:' <<<"$details" || { echo 'error: not signed with a Developer ID Application identity' >&2; ok=1; }
  grep -qx "TeamIdentifier=$team" <<<"$details" || { echo 'error: signed by a different team' >&2; ok=1; }
  grep -q '^Timestamp=' <<<"$details" || { echo 'error: the signature has no secure timestamp' >&2; ok=1; }
  grep -Eq '^CodeDirectory .*flags=0x[0-9a-f]+\([^)]*runtime' <<<"$details" || { echo 'error: not signed with the hardened runtime' >&2; ok=1; }
  return "$ok"
}

# `spctl --assess --type execute -vv`: Gatekeeper accepts the bundle as notarized.
mac_nightly_check_assessment() {
  grep -q 'accepted' <<<"$1" && grep -qx 'source=Notarized Developer ID' <<<"$1"
}

MAC_NIGHTLY_ZIP_MAX_ARCHIVE=$((1024 * 1024 * 1024))
MAC_NIGHTLY_ZIP_MAX_EXPANDED=$((2 * 1024 * 1024 * 1024))
MAC_NIGHTLY_ZIP_MAX_ENTRIES=20000

mac_nightly_check_zip_entries() {
  python3 -I - "$1" "$MAC_NIGHTLY_APP" "$MAC_NIGHTLY_ZIP_MAX_ARCHIVE" "$MAC_NIGHTLY_ZIP_MAX_EXPANDED" "$MAC_NIGHTLY_ZIP_MAX_ENTRIES" <<'PY' \
    || mac_nightly_die 'the archive has an entry outside the bundle, a link, a special file or more data than a Nightly bundle holds'
import os, stat, struct, sys, zipfile, zlib
archive, app = sys.argv[1:3]
max_archive, max_expanded, max_entries = map(int, sys.argv[3:6])
if os.path.getsize(archive) > max_archive:
    sys.exit("the archive is larger than a Nightly bundle")
CHUNK = 1 << 20
with zipfile.ZipFile(archive) as z, open(archive, "rb") as raw:
    infos = z.infolist()
    if len(infos) > max_entries:
        sys.exit(f"too many entries: {len(infos)}")
    if sum(info.compress_size for info in infos) > os.path.getsize(archive):
        sys.exit("entries share compressed data")
    expanded = 0
    for info in infos:
        name = info.filename
        parts = name.rstrip("/").split("/")
        mode = info.external_attr >> 16
        if (name.startswith("/") or "\\" in name or "\0" in name or parts[0] != app
                or any(part in ("", ".", "..") for part in parts)
                or stat.S_IFMT(mode) not in (0, stat.S_IFREG, stat.S_IFDIR)):
            sys.exit(f"refused entry: {name!r}")
        if info.is_dir():
            if info.file_size or info.compress_size:
                sys.exit(f"directory with data: {name!r}")
            continue
        if not info.file_size and not info.compress_size:
            continue
        if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
            sys.exit(f"unsupported compression in {name!r}")
        if info.file_size > max_expanded - expanded:
            sys.exit("the archive expands to more than a Nightly bundle holds")
        raw.seek(info.header_offset)
        header = raw.read(30)
        if len(header) != 30 or header[:4] != b"PK\x03\x04":
            sys.exit(f"bad local header: {name!r}")
        name_len, extra_len = struct.unpack("<HH", header[26:30])
        raw.seek(info.header_offset + 30 + name_len + extra_len)
        left = info.compress_size
        if info.compress_type == zipfile.ZIP_STORED:
            if info.compress_size != info.file_size:
                sys.exit(f"stored entry with a wrong size: {name!r}")
            total = info.file_size
        else:
            inflater = zlib.decompressobj(-15)
            total = 0
            while left > 0 and not inflater.eof:
                data = raw.read(min(CHUNK, left))
                if not data:
                    sys.exit(f"truncated entry: {name!r}")
                left -= len(data)
                pending = data
                while pending:
                    out = inflater.decompress(pending, CHUNK)
                    total += len(out)
                    if total > info.file_size or total > max_expanded - expanded:
                        sys.exit(f"entry expands past its declared size: {name!r}")
                    pending = inflater.unconsumed_tail
            if not inflater.eof or left or inflater.unused_data or total != info.file_size:
                sys.exit(f"entry size does not match its data: {name!r}")
        expanded += total
PY
}

mac_nightly_check_bundle() {
  local cpu
  cpu="$(mac_nightly_cpu "$3")" || mac_nightly_die 'unsupported macOS CPU'
  local payload="$1" version="$2" app entries plist key value
  app="$payload/$MAC_NIGHTLY_APP"
  entries="$(ls -A "$payload")"
  [[ "$entries" == "$MAC_NIGHTLY_APP" && -d "$app" && ! -L "$app" ]] || mac_nightly_die "the archive must hold exactly $MAC_NIGHTLY_APP"
  [[ -z "$(find "$payload" ! -type f ! -type d -print -quit)" ]] || mac_nightly_die 'the bundle contains links or special files'
  [[ "$(ls -A "$app/Contents/MacOS")" == LoopCraft ]] || mac_nightly_die 'Contents/MacOS must hold only the LoopCraft GUI (no CLI)'
  [[ -f "$app/Contents/MacOS/LoopCraft" && -x "$app/Contents/MacOS/LoopCraft" ]] || mac_nightly_die 'missing executable GUI'
  [[ "$(lipo -archs "$app/Contents/MacOS/LoopCraft")" == "$cpu" ]] || mac_nightly_die "the GUI must be thin $cpu"
  plist="$app/Contents/Info.plist"
  for key in CFBundleIdentifier CFBundleExecutable LoopCraftVersion; do
    value="$(plutil -extract "$key" raw -o - "$plist")" || mac_nightly_die "Info.plist has no $key"
    case "$key" in
      CFBundleIdentifier) [[ "$value" == "$MAC_NIGHTLY_ID" ]] ;;
      CFBundleExecutable) [[ "$value" == LoopCraft ]] ;;
      LoopCraftVersion) [[ "$value" == "$version" ]] ;;
    esac || mac_nightly_die "Info.plist $key is not the prepared Nightly identity"
  done
  for key in CFBundleDocumentTypes CFBundleURLTypes UTExportedTypeDeclarations UTImportedTypeDeclarations; do
    if plutil -extract "$key" xml1 -o - "$plist" >/dev/null 2>&1; then mac_nightly_die "Nightly declares $key"; fi
  done
}

mac_nightly_validate_staple() {
  local target="$1" attempt
  for attempt in 1 2 3 4 5; do
    xcrun stapler validate "$target" && return 0
    [[ "$attempt" = 5 ]] || sleep $((attempt * 20))
  done
  return 1
}
