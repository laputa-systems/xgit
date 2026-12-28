#!/bin/sh
# C compiler for the Crabc sysroot; copied from xsh dev/crabc-cc.sh (revision 9fd9ac281), XSH_CRABC renamed to XGIT_CRABC.
set -eu
resource=$(clang-23 -print-resource-dir)
exec clang-23 --target="${TARGET:?}" -nostdinc -isystem "${XGIT_CRABC:?}/sysroot/usr/include" \
  -isystem "$resource/include" "$@"
