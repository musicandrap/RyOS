#!/bin/bash

set -e

ARCHIVE="vendor.tar.xz"     # 写死的压缩包名
TARGET_DIR="vendor"         # 解压后文件夹名

case "$1" in
  extract)
    echo "unpacking $ARCHIVE to $TARGET_DIR ..."
    rm -rf "$TARGET_DIR"
    mkdir "$TARGET_DIR"
    tar -xJf "$ARCHIVE" -C "$TARGET_DIR"
    echo "finish!"
    ;;
  pack)
    echo "packing $TARGET_DIR to $ARCHIVE ..."
    # macOS/Docker Desktop may materialize extended attributes as AppleDouble
    # `._*` files.  They are not crate contents and make official extraction
    # noisy, so keep the submitted vendor archive free of both forms.
    COPYFILE_DISABLE=1 tar --no-xattrs --exclude='._*' -cJf "$ARCHIVE" -C "$TARGET_DIR" .
    echo "finish!"
    ;;
  *)
    echo "usage: $0 [extract|pack]"
    exit 1
    ;;
esac
