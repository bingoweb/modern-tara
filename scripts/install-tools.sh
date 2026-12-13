#!/usr/bin/env bash
# Installs the external tools modern-tara runs, at the exact versions in
# tools.toml, for the current user only (Linux and macOS). Every download is checked
# against its SHA-256 in tools.toml. Safe to run again: a tool that is already
# at its pinned version is left alone.
#
#   ruff, ast-grep    GitHub release archive for this platform, the executable
#                     copied to $MODERN_TARA_BIN (default ~/.local/bin)
#   PSScriptAnalyzer  only when pwsh exists: install-tools.ps1 -Only PSScriptAnalyzer
#   clang-tidy        official LLVM x64 Linux archive; otherwise PATH only
#   npm set           npm ci --ignore-scripts in js/ (from js/package-lock.json), when
#                     js/node_modules differs from that lock
#
# --only <part,...> runs some of these parts (ruff, ast-grep, PSScriptAnalyzer, npm).
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
toml="$root/tools.toml"
bin_dir="${MODERN_TARA_BIN:-$HOME/.local/bin}"

fail() {
  echo "install-tools: $*" >&2
  exit 1
}

only="ruff,ast-grep,PSScriptAnalyzer,npm,clang-tidy"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --only)
      [ "$#" -ge 2 ] || fail "--only needs a list of parts"
      only="$2"
      shift 2
      ;;
    --only=*)
      only="${1#--only=}"
      shift
      ;;
    *) fail "unknown argument: $1 (usage: install-tools.sh [--only ruff,ast-grep,PSScriptAnalyzer,npm,clang-tidy])" ;;
  esac
done
IFS=, read -r -a parts <<<"$only"
[ "${#parts[@]}" -gt 0 ] || fail "--only needs a list of parts"
for part in "${parts[@]}"; do
  case "$part" in
    ruff | ast-grep | PSScriptAnalyzer | npm | clang-tidy) ;;
    *) fail "unknown part: $part (parts: ruff, ast-grep, PSScriptAnalyzer, npm, clang-tidy)" ;;
  esac
done

# wanted <part>: whether --only names it.
wanted() {
  local part
  for part in "${parts[@]}"; do
    [ "$part" = "$1" ] && return 0
  done
  return 1
}

# pairs <section>: "key value" for every `key = "value"` line of a tools.toml section.
pairs() {
  awk -v section="$1" '
    /^[[:space:]]*(#|$)/ { next }
    /^[[:space:]]*\[/ { s = $0; gsub(/[][[:space:]]/, "", s); current = s; next }
    current == section {
      k = $0; sub(/[[:space:]]*=.*/, "", k); gsub(/^[[:space:]]+|"/, "", k)
      v = $0; sub(/^[^=]*=[[:space:]]*"/, "", v); sub(/".*/, "", v)
      print k " " v
    }' "$toml"
}

# value <section> <key>
value() {
  pairs "$1" | awk -v key="$2" '$1 == key { print $2; exit }'
}

# The x.y.z in the first line a tool prints, or nothing when it cannot run.
version_of() {
  [ -x "$1" ] || return 0
  "$1" --version 2>/dev/null | head -n 1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -n 1 || true
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# install_release <tool> <version> <url> <asset>: a release archive, SHA-256
# checked, its executable copied to $bin_dir.
install_release() {
  local tool="$1" version="$2" url="$3" asset="$4"
  if [ "$(version_of "$bin_dir/$tool")" = "$version" ]; then
    echo "$tool $version: already installed"
    return
  fi
  local want got out exe
  want="$(value sha256 "$asset")"
  [ -n "$want" ] || fail "tools.toml: [sha256] has no entry for $asset"
  curl -fsSL --retry 3 --connect-timeout 30 --max-time 600 -o "$tmp/$asset" "$url"
  if command -v sha256sum >/dev/null 2>&1; then
    got="$(sha256sum "$tmp/$asset" | cut -d ' ' -f 1)"
  elif command -v shasum >/dev/null 2>&1; then
    got="$(shasum -a 256 "$tmp/$asset" | cut -d ' ' -f 1)"
  else
    fail "sha256sum or shasum is required to verify downloads"
  fi
  [ "$got" = "$want" ] || fail "$asset: SHA-256 is $got, tools.toml expects $want"
  out="$tmp/$tool"
  mkdir -p "$out"
  case "$asset" in
    *.zip)
      command -v unzip >/dev/null 2>&1 || fail "unzip not found"
      unzip -q -o "$tmp/$asset" -d "$out"
      ;;
    *.tar.gz) tar -xzf "$tmp/$asset" -C "$out" ;;
  esac
  exe="$(find "$out" -type f -name "$tool" | head -n 1)"
  [ -n "$exe" ] || fail "$asset: no $tool inside"
  mkdir -p "$bin_dir"
  install -m 0755 "$exe" "$bin_dir/$tool"
  echo "$tool $version: installed to $bin_dir/$tool"
}

[ -f "$toml" ] || fail "$toml not found"
ruff_v="$(value tools ruff)"
sg_v="$(value tools ast-grep)"
[ -n "$ruff_v" ] && [ -n "$sg_v" ] && [ -n "$(value tools PSScriptAnalyzer)" ] ||
  fail "tools.toml: [tools] needs ruff, ast-grep and PSScriptAnalyzer"
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) fail "no release for $(uname -m)" ;;
esac
case "$(uname -s)" in
  Linux) platform=unknown-linux-gnu ;;
  Darwin) platform=apple-darwin ;;
  *) fail "no release for $(uname -s)" ;;
esac

if wanted ruff; then
  ruff_asset="ruff-$arch-$platform.tar.gz"
  install_release ruff "$ruff_v" "https://github.com/astral-sh/ruff/releases/download/$ruff_v/$ruff_asset" "$ruff_asset"
fi
if wanted ast-grep; then
  sg_asset="app-$arch-$platform.zip"
  install_release ast-grep "$sg_v" "https://github.com/ast-grep/ast-grep/releases/download/$sg_v/$sg_asset" "$sg_asset"
fi


# Retain LLVM's layout: resource headers and shared libraries are required.
# macOS has no official 23.1.7 binary asset, so it uses only PATH.
if wanted clang-tidy; then
  llvm_v="$(value tools clang-tidy)"
  if [ "$platform" = unknown-linux-gnu ] && [ "$arch" = x86_64 ]; then
    llvm_asset="LLVM-$llvm_v-Linux-X64.tar.xz"
    llvm_dir="$bin_dir/llvm-$llvm_v"
    llvm_exe="$llvm_dir/bin/clang-tidy"
    installed_llvm=""
    if [ -x "$llvm_exe" ]; then
      installed_llvm="$("$llvm_exe" --version | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -n 1 || true)"
    fi
    if [ "$installed_llvm" = "$llvm_v" ]; then
      echo "clang-tidy $llvm_v: already installed"
    else
      want="$(value sha256 "$llvm_asset")"
      [ -n "$want" ] || fail "tools.toml: [sha256] has no entry for $llvm_asset"
      curl -fsSL --retry 3 --connect-timeout 30 --max-time 1200 -o "$tmp/$llvm_asset" \
        "https://github.com/llvm/llvm-project/releases/download/llvmorg-$llvm_v/$llvm_asset"
      if command -v sha256sum >/dev/null 2>&1; then
        got="$(sha256sum "$tmp/$llvm_asset" | cut -d ' ' -f 1)"
      elif command -v shasum >/dev/null 2>&1; then
        got="$(shasum -a 256 "$tmp/$llvm_asset" | cut -d ' ' -f 1)"
      else
        fail "sha256sum or shasum is required to verify LLVM"
      fi
      [ "$got" = "$want" ] || fail "$llvm_asset: SHA-256 is $got, tools.toml expects $want"
      mkdir -p "$tmp/llvm" "$bin_dir"
      tar -xJf "$tmp/$llvm_asset" -C "$tmp/llvm"
      native="$(find "$tmp/llvm" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
      [ -x "$native/bin/clang-tidy" ] || fail "$llvm_asset: no clang-tidy inside"
      actual="$("$native/bin/clang-tidy" --version | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -n 1)"
      [ "$actual" = "$llvm_v" ] || fail "LLVM archive has the wrong clang-tidy version or cannot run"
      # The owned version folder is the only target replaced.
      case "$llvm_v" in *[!0-9.]* | "") fail "invalid clang-tidy version" ;; esac
      rm -rf "$llvm_dir"
      mv "$native" "$llvm_dir"
      echo "clang-tidy $llvm_v: installed with its libraries and headers to $llvm_dir"
    fi
    ln -sf "$llvm_dir/bin/clang-tidy" "$bin_dir/clang-tidy"
  elif command -v clang-tidy >/dev/null 2>&1; then
    echo "clang-tidy: using PATH; tools.toml pins $llvm_v"
  else
    echo "clang-tidy: PATH-only on this platform (no verified official LLVM $llvm_v asset); cpp will be skipped"
  fi
fi

# PSScriptAnalyzer, only where PowerShell 7 exists.
if wanted PSScriptAnalyzer; then
  if command -v pwsh >/dev/null 2>&1; then
    pwsh -NoProfile -NonInteractive -File "$root/scripts/install-tools.ps1" -Only PSScriptAnalyzer -BinDir "$bin_dir"
  else
    echo "PSScriptAnalyzer: skipped (pwsh not found; the PowerShell stack will be skipped)"
  fi
fi

# npm_set_matches: whether js/node_modules holds every package of js/package-lock.json
# at its locked version (npm writes what it installed to node_modules/.package-lock.json);
# an optional package may be missing, as npm leaves out other platforms' builds.
npm_set_matches() {
  command -v node >/dev/null 2>&1 || return 1
  node -e '
const fs = require("node:fs");
const path = require("node:path");
const read = (file) => JSON.parse(fs.readFileSync(file, "utf8")).packages;
let want, have;
try {
  want = read(path.join(process.argv[1], "package-lock.json"));
  have = read(path.join(process.argv[1], "node_modules", ".package-lock.json"));
} catch {
  process.exit(1);
}
if (!want || !have) process.exit(1);
for (const [key, entry] of Object.entries(want)) {
  if (!key.startsWith("node_modules/")) continue;
  const got = have[key];
  if (got ? got.version !== entry.version : !entry.optional) process.exit(1);
}
' "$1"
}

# The npm set: npm ci only when js/node_modules differs from the lock; no install scripts run.
if wanted npm; then
  js="$root/js"
  if npm_set_matches "$js"; then
    echo "npm set: already installed"
  else
    command -v npm >/dev/null 2>&1 || fail "npm not found: install Node.js 26 or newer first."
    # The set is devDependencies: --include=dev keeps them under NODE_ENV=production.
    (cd "$js" && npm ci --ignore-scripts --include=dev --no-audit --no-fund)
  fi
fi
