#!/bin/sh
# Linked with the pinned Crabc static libc product; copied from xsh dev/crabc-linker.sh (revision 9fd9ac281), XSH_CRABC renamed to XGIT_CRABC.
set -eu
root=${XGIT_CRABC:?XGIT_CRABC names the extracted Crabc static product}
lib=$root/sysroot/usr/lib
fail() { printf 'crabc-linker: %s\n' "$1" >&2; exit 1; }
classify() {
  case $1 in
    -o|-L) echo value ;;
    -L?*) echo native ;;
    */libcompiler_builtins-*.rlib) echo builtins ;;
    *.o) echo object ;;
    *.rlib|*.a) echo archive ;;
    -lunwind|-lgcc_s|-lgcc|-lgcc_eh) echo unwind ;;
    -lc|-lpthread|-lm|-ldl|-lrt|-lutil) echo libc ;;
    -l?*) echo native ;;
    -static-pie|-pie) echo pie ;;
    -B?*|-static|-no-pie|-nodefaultlibs|-nostartfiles|-m64|-Wl,--as-needed|-Wl,-Bstatic|-Wl,-Bdynamic|-Wl,--eh-frame-hdr|-Wl,-z,noexecstack|-Wl,--gc-sections|-Wl,-z,relro,-z,now|-Wl,-O1) echo implied ;;
    -mfix-cortex-a53-843419|-Wl,--strip-all|-Wl,--strip-debug|--build-id=sha1|-Wl,--build-id=sha1|--icf=safe|-Wl,--icf=safe|--defsym=__isoc23_*|-Wl,--defsym=__isoc23_*) echo option ;;
    *) echo unadmitted ;;
  esac
}
output='' unwind='' pie='' next=''
for argument do
  if [ -n "$next" ]; then
    [ "$next" = -o ] && output=$argument
    next=
    continue
  fi
  case $(classify "$argument") in
    value) next=$argument ;;
    unwind) unwind=1 ;;
    pie) pie=1 ;;
    unadmitted) fail "unadmitted argument: $argument" ;;
  esac
done
[ -z "$next" ] || fail "missing value for $next"
[ -n "$output" ] || fail "no output"
[ -n "$pie" ] || fail "Crabc links only static PIE executables"
original=$#
set -- "$@" -static -pie --no-dynamic-linker --no-undefined --eh-frame-hdr --gc-sections \
  -z text -z noexecstack -z relro -z now -e _start --trace -o "$output"
for category in option start object archive native; do
  [ "$category" = start ] && { set -- "$@" "$lib/rcrt1.o" "$lib/crti.o"; continue; }
  remaining=$original next=''
  for argument do
    [ "$remaining" -gt 0 ] || break
    remaining=$((remaining - 1))
    if [ -n "$next" ]; then
      [ "$next" = -L ] && [ "$category" = native ] && set -- "$@" "-L$argument"
      next=
      continue
    fi
    kind=$(classify "$argument")
    case $kind in
      value) next=$argument ;;
      "$category")
        case $argument in
          -mfix-cortex-a53-843419) set -- "$@" --fix-cortex-a53-843419 ;;
          -Wl,*) set -- "$@" "${argument#-Wl,}" ;;
          *) set -- "$@" "$argument" ;;
        esac ;;
    esac
  done
done
[ -z "$unwind" ] || set -- "$@" "$root/unwind/libcrabc-unwind.a"
set -- "$@" "$lib/libc.a" "$lib/libcrabc-builtins.a" "$lib/crtn.o"
shift "$original"
mold "$@" > "$output.crabc-link-trace"
