use std::path::PathBuf;
use std::process::Command;

#[test]
fn rust_bootloader_trust_and_feature_contract() {
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("embedded/tests/test_rust_bootloader.sh");
    let output = Command::new("bash").arg(script).output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
