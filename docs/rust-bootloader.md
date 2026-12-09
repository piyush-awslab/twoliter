# Rust bootloader image feature

The experimental `rust-bootloader` image feature selects the direct Rust UEFI loader for fresh images.
It requires `uefi-secure-boot = true` and the standard, unencrypted partition layout.
It rejects UKI, EIF, `standalone-image`, and `encrypted-storage` combinations.
It preserves the A/B layout when `in-place-updates` is enabled and keeps the separate x86 BIOS GRUB path.

```toml
[package.metadata.build-variant.image-features]
rust-bootloader = true
uefi-secure-boot = true
in-place-updates = true
```

The loader package supplies `/boot/efi/EFI/BOOT/brboot{x64,aa64}.efi`.
Image assembly embeds public trust and signs the loader, then installs it at the firmware fallback path `EFI/BOOT/boot{x64,aa64}.efi`.
The Rust ESP contains no shim, GRUB EFI binary, or MokManager.
The BOOT partition retains the vendor-signed `vmlinuz`, signed `grub/grub.cfg`, and detached signature that installed GRUB loaders consume.
The PRIVATE partition retains the opaque `bootconfig.data` initrd for kernel and init settings.
Ordinary OS updates continue to leave the installed ESP unchanged.

The signing profile contains a `bootloader-sign` identity issued by the firmware `db` CA.
For an otherwise complete local profile, the build adds this identity with the existing `db` key.
The existing trust keys, certificates, and firmware variables remain unchanged.
The `code-sign` identity remains issued by the separate vendor CA.
Local profiles provide both identities' `.key` and `.crt` files.
AWS profiles configure `bootloader-sign-key` and `code-sign-key` tokens in `kms-sign.json`.
Both profiles also provide the existing PK, KEK, db, and vendor certificates, `config-sign.key`, and EFI variable files.
The Rust path does not require `shim-sign` keys.

The `.brboot` section contains the 16-byte marker `BRBOOT\0\0\x01\0\0\0\0\0\0\0`.
Each of `.brcfg` and `.brvend` reserves 16,388 bytes.
A four-byte little-endian length precedes up to 16,384 bytes of public OpenPGP key or DER vendor certificate, respectively.
Image assembly fills these sections before it signs the PE image.
It does not enroll the vendor certificate into firmware db.

[The PCR prediction reference](../tools/pcrsys/README.md) describes the Rust chain and the omitted PCR 9 prediction.
Firmware handoff and measured boot still require validation on each target platform.
