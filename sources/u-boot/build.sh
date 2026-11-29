#!/bin/sh
# Rebuild the SDP/UMS starter images for the Emaldo Power Core (i.MX6ULL).
#
# Produces u-boot-<variant>.imx, loadable by imx_usb:
#
#     imx_usb u-boot-2021.04-evk-vendordcd.imx
#
# The board then enumerates as a UMS block device and the eMMC can be written.
# See docs/RECOVERY_HARDWARE.md for what to do with it once it boots.
#
# Usage:  ./build.sh <variant> [workdir]
#         variants: 2021.04-vendordcd | 2021.04-upstreamdcd | 2024.01-ums
#
# Needs a cross toolchain: gcc-arm-linux-gnueabihf, and on a 64-bit host the
# 32-bit binutils the U-Boot host tools link against (gcc-multilib + lib32).
set -eu

VARIANT=${1:?usage: ./build.sh <variant> [workdir]}
WORK=${2:-${TMPDIR:-/tmp}/uboot-$VARIANT}
HERE=$(cd "$(dirname "$0")" && pwd)

case "$VARIANT" in
  2021.04-*)
    TAG=v2021.04
    EXTRA=          # 2021.04 needs no source changes, only a defconfig
    ;;
  2024.01-ums)
    TAG=v2024.01
    EXTRA=$HERE/0001-imx6ull-cdc-acm-console.patch
    ;;
  *)
    echo "unknown variant: $VARIANT" >&2
    exit 2
    ;;
esac

if [ ! -d "$WORK/.git" ]; then
  git clone --depth 1 --branch "$TAG" \
    https://source.denx.de/u-boot/u-boot.git "$WORK"
fi

cd "$WORK"
git checkout -- . 2>/dev/null || true
if [ -n "$EXTRA" ]; then
  git apply --check "$EXTRA" 2>/dev/null && git apply "$EXTRA" || true
fi

# The defconfig is the authoritative variant selector; the .config files are
# recorded for diffing when a defconfig alone does not reproduce an image.
DEFCONFIG=$HERE/$VARIANT_defconfig
[ -f "$DEFCONFIG" ] || DEFCONFIG=$HERE/$VARIANT-ums_defconfig
cp "$DEFCONFIG" "configs/emaldo_$VARIANT_defconfig"

make CROSS_COMPILE=arm-linux-gnueabihf- "emaldo_$VARIANT_defconfig"
make CROSS_COMPILE=arm-linux-gnueabihf- -j"$(nproc)"

OUT="$HERE/u-boot-$VARIANT.imx"
cp u-boot-dtb.imx "$OUT"
sha256sum "$OUT"
