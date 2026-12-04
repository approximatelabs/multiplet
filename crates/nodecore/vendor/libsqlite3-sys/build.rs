//! Build the SQLite amalgamation used by the project's sandboxed node interpreter.
use std::{env, fs, io, io::Read, path::PathBuf};
fn main() -> io::Result<()> {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let source = out.join("sqlite3.c");
    let mut compressed = flate2::read::GzDecoder::new(fs::File::open("sqlite3.c.gz")?);
    let mut sqlite = String::new();
    compressed.read_to_string(&mut sqlite)?;
    // rebuildPage moves live cells, leaving their former bytes in the unused gap.
    // A later secure deletion of the cell must also erase any such copy.
    let old = "  put2byte(&aData[hdr+5], pData - aData);\n  aData[hdr+7] = 0x00;";
    assert_eq!(sqlite.matches(old).count(), 1, "SQLite rebuildPage changed");
    let scrub = "  if( pPg->pBt->btsFlags & BTS_FAST_SECURE ){\n    memset(pCellptr, 0, pData - pCellptr);\n  }\n";
    fs::write(&source, sqlite.replace(old, &format!("{scrub}{old}")))?;
    fs::copy("bindgen.rs", out.join("bindgen.rs"))?;
    let mut build = cc::Build::new();
    build.file(source).warnings(false);
    for flag in ["SQLITE_ENABLE_DBSTAT_VTAB", "SQLITE_ENABLE_FTS3",
                 "SQLITE_ENABLE_FTS3_PARENTHESIS", "SQLITE_ENABLE_FTS4",
                 "SQLITE_ENABLE_FTS5", "SQLITE_ENABLE_GEOPOLY",
                 "SQLITE_ENABLE_MATH_FUNCTIONS", "SQLITE_ENABLE_RTREE"] {
        build.define(flag, "1");
    }
    build.compile("sqlite3");
    println!("cargo:rustc-link-lib=m");
    println!("cargo:rerun-if-changed=sqlite3.c.gz");
    println!("cargo:rerun-if-changed=bindgen.rs");
    Ok(())
}
