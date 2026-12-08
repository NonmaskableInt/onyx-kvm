#!/bin/sh
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
image=${1:?usage: clean-image-artifacts.sh PACKAGED_IMAGE.img}
test "$#" -eq 1
artifact_dir=$(CDPATH= cd -- "$(dirname -- "$image")" && pwd)
image_name=${image##*/}
case "$image_name" in
    *.img) ;;
    *) printf '%s\n' 'Choose the packaged .img file.' >&2; exit 1 ;;
esac

cd "$artifact_dir"
if ! test -f "./$image_name" || test -L "./$image_name"; then
    printf '%s\n' 'Choose the image file itself.' >&2
    exit 1
fi

# The partition artifacts are also the inputs for SD card read-back.
# Run this only after any planned read-back verification.
python3 "$repo_root/image/verify-sd-image.py" \
    "./$image_name" boot.sd rootfs.ext4 fip.bin

if test -L onyx-kvm-phase1.img &&
   test "$(readlink onyx-kvm-phase1.img)" = "$image_name"; then
    rm onyx-kvm-phase1.img
fi
rm -f boot.sd rootfs.ext4 fip.bin phase1.its SHA256SUMS
printf 'Kept verified image: %s/%s\n' "$artifact_dir" "$image_name"
