#!/usr/bin/env bash
# Keeps the factory's keys encrypted on this host, so they are typed once.
#
#   deploy/keys.sh test                     try it with a made-up value; asks for no key
#   deploy/keys.sh set [NAME...]            type keys (default: the three of the free builder)
#   deploy/keys.sh check [NAME...]          say which saved keys open; prints no value
#   deploy/keys.sh run NAME[,NAME...] -- COMMAND [ARG...]
#                                           run one command with only these keys set
#
# Each key is one file in FACTORY_KEYS (default ~/.local/share/factory/credentials),
# encrypted by systemd-creds for this user on this host. A copy of the file is useless on
# another host, and after this one is installed again: then type the keys again.
#
# Any program that runs as this user can open the keys too. Only a separate Linux user for
# the factory changes that. Needs systemd 256 or newer.
set -euo pipefail
set +x
mask=$(umask)
umask 077
ulimit -c 0

known="FACTORY_GITHUB_TOKEN FACTORY_FORK_TOKEN OPENROUTER_API_KEY OPENCODE_GO_API_KEY"
default="FACTORY_GITHUB_TOKEN FACTORY_FORK_TOKEN OPENROUTER_API_KEY"
dir=${FACTORY_KEYS:-$HOME/.local/share/factory/credentials}

die() { echo "keys: $*" >&2; exit 1; }
known_name() { case " $known " in *" $1 "*) ;; *) die "unknown key: $1 (known: $known)" ;; esac; }
# The host's own key, not the TPM: a firmware update can lock a TPM key out.
seal() { systemd-creds encrypt --user --with-key=host --name="$1" - "$2"; }
unseal() { systemd-creds decrypt --user --name="$1" "$2" -; }

# Saves what stdin holds as key $1. The new file must open before it replaces the old one,
# which is kept in old/.
save() {
    local name=$1 value new=$dir/$1.new
    IFS= read -r value || [ -n "$value" ] || die "$name is empty; nothing was saved"
    case $value in "" | *[[:space:]]* | *[[:cntrl:]]*) die "$name is empty or has a space in it; nothing was saved" ;; esac
    mkdir -p "$dir/old"
    chmod 700 "$dir" "$dir/old"
    rm -f "$new"
    printf '%s' "$value" | seal "$name" "$new" || die "systemd-creds could not encrypt $name"
    [ "$(unseal "$name" "$new")" = "$value" ] || die "$name did not open again; nothing was replaced"
    [ ! -e "$dir/$name" ] || cp -p "$dir/$name" "$dir/old/$name.$(date -u +%Y%m%dT%H%M%S.%N)"
    mv -f "$new" "$dir/$name"
}

# Runs a command with the named keys, and no other known key, in its environment.
run() {
    local names=$1 name value
    shift
    for name in $known; do unset "$name"; done
    for name in ${names//,/ }; do
        known_name "$name"
        [ -f "$dir/$name" ] || die "$name is not saved; run: $0 set $name"
        value=$(unseal "$name" "$dir/$name") || die "$name does not open; run: $0 set $name"
        [ -n "$value" ] || die "$name is empty; run: $0 set $name"
        export "$name=$value"
    done
    unset value
    # The command's own files are its own affair: a sandbox user must be able to read some.
    umask "$mask"
    exec "$@"
}

tmp=
selftest() {
    local real=$dir fake="made-up-$$-$RANDOM" out
    tmp=$(mktemp -d)
    trap 'rm -rf -- "$tmp"' EXIT
    export FACTORY_KEYS=$tmp/keys
    dir=$FACTORY_KEYS
    ok() { echo "ok: $1"; }
    # The single quotes below are for the inner shell.
    # shellcheck disable=SC2016
    {
        printf '%s\n' "$fake" | save OPENROUTER_API_KEY
        out=$(bash "$0" run OPENROUTER_API_KEY -- sh -c 'printf %s "$OPENROUTER_API_KEY"')
        [ "$out" = "$fake" ] || die "the value came back changed"
        ok "a saved key comes back unchanged"
        ! grep -rqF "$fake" "$tmp" || die "the value is readable in a file"
        ok "no file holds it in plain text"
        out=$(FACTORY_FORK_TOKEN=x bash "$0" run OPENROUTER_API_KEY -- sh -c 'echo "${FACTORY_FORK_TOKEN-unset}"')
        [ "$out" = unset ] || die "a key nobody named was passed on"
        ok "the command gets only the keys named"
        out=$(umask 0027; bash "$0" run OPENROUTER_API_KEY -- sh -c umask)
        [ "$out" = 0027 ] || die "the command's file mode changed"
        ok "the command keeps the caller's file mode"
        ! (printf '\n' | save OPENROUTER_API_KEY) 2>/dev/null || die "an empty key was saved"
        printf '%s\n' "$fake-2" | save OPENROUTER_API_KEY
        [ "$(bash "$0" run OPENROUTER_API_KEY -- sh -c 'printf %s "$OPENROUTER_API_KEY"')" = "$fake-2" ] || die "the new value is not used"
        [ "$(unseal OPENROUTER_API_KEY "$dir"/old/OPENROUTER_API_KEY.*)" = "$fake" ] || die "the old file is lost"
        ok "a new value replaces the old one, which is kept"
        cp "$dir/OPENROUTER_API_KEY" "$dir/FACTORY_FORK_TOKEN"
        ! bash "$0" run FACTORY_FORK_TOKEN -- true 2>/dev/null || die "a key opened under another name"
        echo broken >"$dir/OPENROUTER_API_KEY"
        ! bash "$0" run OPENROUTER_API_KEY -- true 2>/dev/null || die "a broken file opened"
        ! bash "$0" run OPENCODE_GO_API_KEY -- true 2>/dev/null || die "a missing key did not stop the command"
        ok "a renamed, broken or missing key stops the command"
    }
    dir=$real
    unset FACTORY_KEYS
    echo "Passed. No real key was read."
}

cmd=${1:-}
[ $# -eq 0 ] || shift
command -v systemd-creds >/dev/null || die "systemd-creds is missing (systemd 256 or newer)"
case $cmd in
test) selftest ;;
set)
    [ -t 0 ] || die "type the keys in a terminal"
    # shellcheck disable=SC2086
    [ $# -gt 0 ] || set -- $default
    for name in "$@"; do known_name "$name"; done
    # Off for the whole time, so a key pasted before its question does not show either.
    terminal=$(stty -g)
    trap 'stty "$terminal"' EXIT
    stty -echo
    (selftest >/dev/null) || die "the trial with a made-up value failed; no key was asked for"
    echo "Nothing shows while you type. Press Enter alone to keep the saved key."
    for name in "$@"; do
        read -rsp "$name: " value
        echo
        if [ -z "$value" ] && [ -f "$dir/$name" ]; then echo "  kept"; continue; fi
        printf '%s\n' "$value" | save "$name"
        unset value
        echo "  saved"
    done
    ;;
check)
    # shellcheck disable=SC2086
    [ $# -gt 0 ] || set -- $default
    bad=0
    for name in "$@"; do
        known_name "$name"
        if [ ! -f "$dir/$name" ]; then echo "$name: not saved"; bad=1
        elif unseal "$name" "$dir/$name" >/dev/null 2>&1; then echo "$name: opens"
        else echo "$name: does not open"; bad=1; fi
    done
    exit $bad
    ;;
run)
    if [ $# -lt 3 ] || [ "$2" != -- ]; then die "use: $0 run NAME[,NAME...] -- COMMAND [ARG...]"; fi
    names=$1
    shift 2
    run "$names" "$@"
    ;;
*) sed -n '2,11s/^# \{0,1\}//p' "$0"; exit 1 ;;
esac
