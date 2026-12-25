# shellcheck shell=bash
# Collects every fact one host check needs, in a single trip. Fed to `bash -s`
# on stdin, locally or over SSH, so nothing here has to survive another shell's
# quoting rules.
#
# Prints one line per fact: `@@yst <name> <exit status> o:<stdout> e:<stderr>`,
# both streams base64-encoded. Anything else on stdout (a chatty shell profile,
# say) is ignored by the reader, and the closing `end` line is what proves the
# report is complete rather than cut off by a dropped connection.
#
# $1: how many seconds checkupdates may take before it is stopped.

fact() {
    local name=$1 rc
    shift
    "$@" > "$scratch/out" 2> "$scratch/err"
    rc=$?
    printf '@@yst %s %s o:%s e:%s\n' "$name" "$rc" \
        "$(base64 -w0 < "$scratch/out")" "$(base64 -w0 < "$scratch/err")"
}

# Reads "name version ..." lines into the array `names`, keeping only tokens
# that are valid package names.
read_names() {
    local name _rest
    while read -r name _rest; do
        [[ $name =~ ^[A-Za-z0-9@._+][A-Za-z0-9@._+-]*$ ]] && names+=("$name")
    done < "$scratch/out"
}

# With no names pacman would describe every package it knows, hence the guards.
# Unknown names make it exit non-zero while still printing the ones it found.
describe() {
    [ "$#" -eq 0 ] || pacman -Qi -- "$@" | sed -n '/^Name /p; /^Description /p'
}
locate() {
    [ "$#" -eq 0 ] || pacman -Si -- "$@" | sed -n '/^Repository /p; /^Name /p; /^Architecture /p'
}

list_everything() { pacman -Qq > /dev/null; }
find_helper() { command -v yay; }

main() {
    # The reader matches pacman's English field names.
    export LC_ALL=C.UTF-8
    scratch=$(mktemp -d) || exit 3
    trap 'rm -rf "$scratch"' EXIT

    local release
    local -a names=() repo_names

    # checkupdates syncs a throwaway copy of the databases, so it is the one
    # step that depends on a mirror answering.
    fact updates timeout -k 5 "$1" checkupdates
    read_names
    repo_names=("${names[@]}")

    fact foreign pacman -Qm
    read_names
    # Tells "no foreign packages" from a database pacman could not read, which
    # `pacman -Qm` reports with the same exit status.
    fact database list_everything

    fact descriptions describe "${names[@]}"
    # Sync-repo names only: the AUR ones are not in the sync databases.
    fact repositories locate "${repo_names[@]}"

    release=$(uname -r)
    fact release uname -r
    fact kernel cat "/usr/lib/modules/$release/pkgbase"
    fact modules test -d "/usr/lib/modules/$release"
    fact helper find_helper

    echo '@@yst end 0 o: e:'
}

# Nothing in main may read stdin: that is where the rest of this script is.
main "$@" < /dev/null
