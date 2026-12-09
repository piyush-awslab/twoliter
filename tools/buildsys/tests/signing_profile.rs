use std::process::Command;
use tempfile::TempDir;

#[test]
fn signing_profile_query_prints_only_the_selected_profile() {
    for (profile, format, features) in [
        ("grub", "raw", "uefi-secure-boot = true"),
        (
            "rust-bootloader",
            "raw",
            "uefi-secure-boot = true\nrust-bootloader = true",
        ),
        (
            "uki",
            "uki",
            "uefi-secure-boot = true\nin-place-updates = false",
        ),
        ("grub", "raw", "rust-bootloader = false"),
    ] {
        let temp = TempDir::new().unwrap();
        let manifest = temp.path().join("Cargo.toml");
        std::fs::write(
            &manifest,
            format!(
                "[package]\nname = \"test\"\n\n[package.metadata.build-variant]\nimage-format = \"{format}\"\n\n[package.metadata.build-variant.image-features]\n{features}\n"
            ),
        )
        .unwrap();
        for (args, expected) in [(vec!["--signing-profile"], profile), (Vec::new(), format)] {
            let output = Command::new(env!("CARGO_BIN_EXE_buildsys"))
                .arg("variant-image-format")
                .arg("--variant-manifest")
                .arg(&manifest)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("{expected}\n")
            );
        }
    }
}
