#!/bin/sh
# Prove this crate with Verus: every theorem in src/ (see the module docs).
#
# Pinned toolchain (proofs are checked against exactly this):
#   Verus 0.2026.11.02.8bf68ee, release zip verus-0.2026.11.02.8bf68ee-x86-linux.zip
#     sha256 f3a0119292df8855e4435da8130bee1873b0e6a60c306accf81a08ea687bba3c
#   Z3 4.16.0 (bundled in the zip), Rust 1.99.1 through rustup (the repo's toolchain).
#
# Usage: verify.sh [--require]       prove; exit 0 proved, 1 not proved,
#                                    77 Verus not installed (1 with --require)
#        verify.sh --install DIR     download the pinned release into DIR (no root)
#
# Verus is found as $VERUS, else as `verus` on PATH. `cargo test` (tests/verus.rs) skips the
# proofs, saying so, when Verus is absent; a release gate calls `verify.sh --require` itself.
set -eu
version=0.2026.11.02.8bf68ee
sha256=f3a0119292df8855e4435da8130bee1873b0e6a60c306accf81a08ea687bba3c
here=$(cd "$(dirname "$0")" && pwd)

if [ "${1:-}" = --install ]; then
    dir=${2:?usage: verify.sh --install DIR}
    zip=verus-$version-x86-linux.zip
    mkdir -p "$dir/$version"
    curl --proto '=https' --tlsv1.2 -fsSL -o "$dir/$version/$zip" "https://github.com/verus-lang/verus/releases/download/release/$version/$zip"
    echo "$sha256  $dir/$version/$zip" | sha256sum -c -
    unzip -q -o "$dir/$version/$zip" -d "$dir/$version"
    rustup toolchain install 1.99.1 --profile minimal >/dev/null
    echo "installed: VERUS=$dir/$version/verus-x86-linux/verus"
    exit 0
fi

verus=${VERUS:-$(command -v verus || true)}
if [ -z "$verus" ] || [ ! -x "$verus" ]; then
    echo "core-verified: Verus is not installed, so the proofs were NOT checked." >&2
    echo "  install it with: $0 --install DIR, then set VERUS=DIR/$version/verus-x86-linux/verus" >&2
    [ "${1:-}" = --require ] && exit 1
    exit 77
fi
found=$("$verus" --version 2>/dev/null | sed -n 's/^ *Version: *//p')
if [ "$found" != "$version" ]; then
    echo "core-verified: $verus is Verus $found; the proofs are pinned to $version." >&2
    exit 1
fi
start=$(date +%s%N)
"$verus" --crate-type=lib --crate-name core_verified "$here/src/lib.rs"
echo "core-verified: proved with Verus $version in $(( ($(date +%s%N) - start) / 1000000 )) ms"
