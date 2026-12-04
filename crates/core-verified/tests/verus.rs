//! Runs the Verus proofs (verify.sh). Without Verus installed this passes and says the
//! proofs were not checked; `verify.sh --require` is the form for a release gate.
use std::process::Command;

#[test]
fn proofs_check_with_verus() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/verify.sh");
    let out = Command::new(script).output().expect("run verify.sh");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    match out.status.code() {
        Some(0) => println!("{text}"),
        Some(77) => eprintln!("SKIPPED: {text}"),
        _ => panic!("the Verus proofs failed:\n{text}"),
    }
}
