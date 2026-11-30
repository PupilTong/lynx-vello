#!/bin/sh
# The linker of every macOS build (`.cargo/config.toml`); docs/lto.md says why.
#
# A link without `-Clinker-plugin-lto` (every dev build, build script and proc
# macro) is passed to `cc` unchanged. One with it, a production build, is
# linked by the Rust toolchain's own `ld64.lld`, whose LLVM reads the bitcode
# both rustc and Clang emit. rustc puts the toolchain's `rust-lld` on PATH.

set -eu

opt_level=
for argument in "$@"; do
  case "$argument" in
    -Wl,-plugin-opt=O[0-3],*) opt_level=${argument#-Wl,-plugin-opt=O} opt_level=${opt_level%%,*} ;;
  esac
done
if [ -z "$opt_level" ]; then
  exec cc "$@"
fi

rust_lld=$(command -v rust-lld) || {
  echo "macos-linker.sh: rustc did not put rust-lld on PATH" >&2
  exit 1
}

# rustc sends every `-plugin-opt`, which `ld64.lld` does not know, in one
# argument. The target CPU needs no replacement: every function carries it.
for argument in "$@"; do
  shift
  case "$argument" in
    -Wl,-plugin-opt=*) set -- "$@" "-Wl,--lto-O$opt_level" ;;
    *) set -- "$@" "$argument" ;;
  esac
done

# `compiler_builtins` is machine code that names `rust_eh_personality`, and the
# linker may load it only after LTO, when the unused definition is gone.
exec cc "$@" "-fuse-ld=${rust_lld%/*}/gcc-ld/ld64.lld" -Wl,-u,_rust_eh_personality
