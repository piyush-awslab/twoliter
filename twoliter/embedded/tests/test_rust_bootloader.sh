#!/usr/bin/env bash
set -eu -o pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
export IMAGE_NAME=test VARIANT=test ARCH=x86_64 VERSION_ID=1 BUILD_ID=1
# shellcheck source=../imghelper
source "${SCRIPT_DIR}/../imghelper"

workdir="$(mktemp -d)"
trap 'rm -rf "${workdir}"' EXIT

for size in 1 1024 16384; do
  head -c "${size}" /dev/zero | tr '\000' '\252' >"${workdir}/key"
  bootloader_trust_object "${workdir}/key" "${workdir}/section"
  python3 - "${workdir}/section" "${size}" <<'PY'
import pathlib
import struct
import sys
section = pathlib.Path(sys.argv[1]).read_bytes()
assert len(section) == 16388
assert struct.unpack_from('<I', section)[0] == int(sys.argv[2])
size = int(sys.argv[2])
assert section[4:4 + size] == bytes([0xaa]) * size
assert section[4 + size:] == bytes(16384 - size)
PY
done
for size in 0 16385; do
  head -c "${size}" /dev/zero >"${workdir}/key"
  if bootloader_trust_object "${workdir}/key" "${workdir}/section"; then
    echo "accepted invalid trust payload size ${size}" >&2
    exit 1
  fi
done

RUST_BOOTLOADER=yes UEFI_SECURE_BOOT=yes UKI_IMAGE=no STANDALONE_IMAGE=no ENCRYPTED_STORAGE=no
validate_rust_bootloader
for incompatible in UKI_IMAGE STANDALONE_IMAGE ENCRYPTED_STORAGE; do
  if (declare "${incompatible}=yes"; validate_rust_bootloader); then
    echo "accepted incompatible ${incompatible}" >&2
    exit 1
  fi
done
if (UEFI_SECURE_BOOT=no; validate_rust_bootloader); then
  echo 'accepted Rust boot without Secure Boot' >&2
  exit 1
fi
printf '%s\n' 'PASS trust payload bounds and encoding; Rust image restrictions'
