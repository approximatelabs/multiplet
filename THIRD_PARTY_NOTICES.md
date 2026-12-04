# Third-Party Notices

Multiplet incorporates or bundles the following third-party components and open-source assets.
Multiplet itself is licensed under the Multiplet Source License (see [LICENSE](LICENSE)).

## Affordance (Agent Runtime)

- **Repository:** https://github.com/approximatelabs/affordance
- **License:** Apache License 2.0
- **Pin:** `node/runtime/affordance.lock.json`
- Staged releases include Affordance's `LICENSE` and `THIRD_PARTY_NOTICES.md` under `runtime/affordance/`.

## SQLite Amalgamation & `libsqlite3-sys`

- **Location:** `crates/nodecore/vendor/libsqlite3-sys/`
- **SQLite 3.50.4 Amalgamation:** Public Domain (https://sqlite.org/copyright.html), built with a `rebuildPage` scrubbing patch for `secure_delete` (see `crates/nodecore/vendor/libsqlite3-sys/SOURCE.md`).
- **`libsqlite3-sys` 0.30.1 Rust bindings:** MIT License (reproduced below):

```text
Copyright (c) 2014-2021 The rusqlite developers

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.
```

## Viewer Web Fonts

- **Location:** `viewer/static/fonts/`
- **Archivo** (`archivo-500.woff2`): SIL Open Font License 1.1 (`viewer/static/fonts/licenses/archivo-OFL.txt`)
- **IBM Plex Mono** (`ibm-plex-mono-400.woff2`): SIL Open Font License 1.1 (`viewer/static/fonts/licenses/ibmplexmono-OFL.txt`)
- **Manrope** (`manrope-400.woff2`, `manrope-500.woff2`): SIL Open Font License 1.1 (`viewer/static/fonts/licenses/manrope-OFL.txt`)

## Runtime & Build Dependencies

- **Rust crates:** Declared with exact versions and checksums in `Cargo.lock` (permissive licenses: MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0, Unlicense, BSL-1.0, 0BSD, bzip2-1.0.6).
- **Firecracker & Linux guest kernel:** Fetched at install time by `images/fetch.sh` from upstream pinned releases (Firecracker: Apache License 2.0; Linux kernel: GPL-2.0-only).
- **Host system packages:** Installed at install time via `apt` (`nfs-ganesha`, `xfsprogs`, `nftables`, `iptables`, `debootstrap`, etc.) under their respective upstream licenses.
