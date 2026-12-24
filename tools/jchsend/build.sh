#!/bin/sh
set -eu

if [ "$#" -gt 1 ]; then
    printf '%s\n' '用法：sh tools/jchsend/build.sh [输出文件路径]' >&2
    exit 1
fi

src=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
output=${1-"$src/bin/jchsend"}
if [ "$#" = 0 ]; then
    mkdir -p "$src/bin"
fi
"${CC:-cc}" -std=c11 -O2 -Wall -Wextra -Werror -march=x86-64 -fPIE -pie \
    -Wl,--wrap=__libc_start_main -Wl,-z,nopack-relative-relocs -Wl,--hash-style=both \
    "$src/jchsend.c" "$src/vft.c" "$src/sha256.c" "$src/glibc-start.S" \
    -l:libX11.so.6 -o "$output"
