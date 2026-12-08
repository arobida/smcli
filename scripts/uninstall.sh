#!/bin/bash
# Removes smcli completely: exports your recorded history first, stops the service, removes the shell hooks, the
# executables, the database, search index, settings and service socket. Native Bash, Zsh and Fish history is never
# touched. Installed as `smcli-uninstall` next to smcli.
#
# Usage: smcli-uninstall [--export DIR] [--no-export] [--keep-data] [--prefix DIR] [--yes]
#   --export DIR   where the export goes (default ~/smcli-export-<date>)
#   --no-export    delete the history without exporting it
#   --keep-data    remove the program and hooks but keep the history, index and settings
#   --prefix DIR   where smcli is installed (default: this script's directory, else ~/.local/bin)
#   --yes          don't ask for confirmation
set -euo pipefail
umask 077

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
prefix=""
export_dir="$HOME/smcli-export-$(date +%Y%m%d-%H%M%S)"
no_export=""
keep_data=""
yes=""
while (( $# )); do
    case $1 in
        --export) export_dir=${2:?--export needs a directory}; shift 2 ;;
        --no-export) no_export=1; shift ;;
        --keep-data) keep_data=1; shift ;;
        --prefix) prefix=${2:?--prefix needs a directory}; shift 2 ;;
        --yes|-y) yes=1; shift ;;
        -h|--help) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) printf 'smcli-uninstall: unknown option %s (see --help)\n' "$1" >&2; exit 2 ;;
    esac
done

say() { printf '==> %s\n' "$*"; }
die() { printf 'smcli-uninstall: %s\n' "$*" >&2; exit 1; }

if [[ -z $prefix ]]; then
    if [[ -x $here/smcli || -x $here/smcli-uninstall ]]; then prefix=$here; else prefix="$HOME/.local/bin"; fi
fi
smcli="$prefix/smcli"
# Explicit SMCLI_DB is used as given (no canonicalize). Default matches Path::join (no // if HOME ends in /).
# Mirrors CapturedHistory::location: the old default (or an export of it) means XDG state, unless only the old one exists.
legacy="${HOME%/}/.local/share/smcli/history.db"
state=${XDG_STATE_HOME:-}; [[ $state == /* ]] || state="${HOME%/}/.local/state"
if [[ -n ${SMCLI_DB:-} && $SMCLI_DB != "$legacy" ]]; then db=$SMCLI_DB; else db="$state/smcli/history.db"; fi
if [[ $db == "$state/smcli/history.db" && ! -e $db && -e $legacy ]]; then db=$legacy; fi
# Only the default database touches both default locations (state, legacy and the kept pre-xdg copy);
# a custom SMCLI_DB never does.
state_db="$state/smcli/history.db"
dbs=("$db"); extras=()
if [[ $db == "$state_db" || $db == "$legacy" ]]; then
    for extra in "$state_db" "$legacy" "$state_db.pre-xdg"; do
        [[ $extra == "$db" ]] || { dbs+=("$extra"); extras+=("$extra"); }
    done
fi
config="${SMCLI_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/smcli/config.json}"
# A directory at any data path means misconfiguration; refuse before step 4 deletes anything.
if [[ -z $keep_data ]]; then
    for base in "${dbs[@]}"; do
        for path in "$base" "$base-wal" "$base-shm" "$base-journal" "$base.v7.bak" "$base.migration.lock"; do
            [[ ! -d $path ]] || die "refusing to remove $path: it is a directory"
        done
    done
    # Default family only (smcli writes it nowhere else); the pre-xdg files are covered by their own base in dbs.
    (( ${#extras[@]} == 0 )) || [[ ! -d $state_db.moving ]] || die "refusing to remove $state_db.moving: it is a directory"
    [[ ! -d $config ]] || die "refusing to remove $config: it is a directory"
fi
begin='# >>> smcli >>>'
end='# <<< smcli <<<'
rc_files=("${ZDOTDIR:-$HOME}/.zshrc" "$HOME/.bashrc" "${XDG_CONFIG_HOME:-$HOME/.config}/fish/config.fish")

printf 'This removes smcli from %s and the smcli lines from your shell startup files.\n' "$prefix"
if [[ -z $keep_data ]]; then
    printf 'It also deletes %s (with its search index) and %s.\n' "$db" "$(dirname "$config")"
    for extra in ${extras[@]+"${extras[@]}"}; do
        [[ -e $extra ]] && printf 'It also deletes %s.\n' "$extra"
    done
    if [[ -n $no_export ]]; then printf 'Your recorded history will NOT be exported.\n'
    else
        printf 'History is exported to %s first.\n' "$export_dir"
        printf 'Commands run in open terminals during the uninstall may be missing from the export.\n'
    fi
fi
if [[ -z $yes ]]; then
    [[ -t 0 ]] || die "not a terminal; pass --yes to confirm"
    read -r -p "Continue? [y/N] " answer
    [[ $answer == [yY]* ]] || { echo "Nothing changed."; exit 1; }
fi

# 1. Export, before anything is removed. A failed export stops the uninstall.
# Other databases of the default family (never -wal or -shm) that exist as real files.
present=()
for extra in ${extras[@]+"${extras[@]}"}; do [[ -f $extra ]] && present+=("$extra"); done
if [[ -z $keep_data && -z $no_export && ( -f $db || ${#present[@]} -gt 0 ) ]]; then
    command -v sqlite3 > /dev/null || die "sqlite3 is needed to export history; install it or pass --no-export"
    mkdir -p "$export_dir"
    chmod 700 "$export_dir"
    # A consistent copy of the live database (including recent writes still in its WAL): restorable with SMCLI_DB.
    safe=${export_dir//\'/\'\'}
    copy_db() { # $1: source, $2: name in the export
        sqlite3 "$1" ".backup '$safe/$2'" || die "could not copy $1; nothing removed"
        # .backup keeps WAL mode, so every later open would create sidecars or fail on read-only media.
        [[ $(sqlite3 -noheader -list "$export_dir/$2" 'PRAGMA journal_mode=DELETE') == delete ]] \
            || die "could not finalize $export_dir/$2; nothing removed"
        rm -f "$export_dir/$2-wal" "$export_dir/$2-shm"
    }
    if [[ -f $db ]]; then
        copy_db "$db" history.db
    fi
    for extra in ${present[@]+"${present[@]}"}; do
        case $extra in
            "$legacy") copy=history-legacy.db ;;
            "$state_db") copy=history-state.db ;;
            *) copy=history-pre-xdg.db ;;
        esac
        copy_db "$extra" "$copy"
        chmod 600 "$export_dir/$copy"
    done
    # Readable JSON of every recorded command with its directory, exit code, times and session.
    if [[ -x $smcli && -f $db ]]; then
        SMCLI_SERVICE=off SMCLI_DB="$db" "$smcli" history --json > "$export_dir/history.json" \
            || die "could not export history as JSON; nothing removed (the copy is in $export_dir)"
    fi
    [[ -f $config ]] && cp "$config" "$export_dir/config.json"
    for file in "$export_dir/history.db" "$export_dir/history.json" "$export_dir/config.json"; do
        if [[ -f $file ]]; then chmod 600 "$file"; fi
    done
    say "Exported history to $export_dir"
fi

# 2. Stop the service (it would otherwise keep the database open until it idles out).
[[ -x $smcli ]] && SMCLI_DB="$db" "$smcli" service stop > /dev/null 2>&1 || true

validate_block() {  # $1: file
    [[ -f $1 ]] || return 0
    local state=closed line
    while IFS= read -r line || [[ -n $line ]]; do
        if [[ $line == "$begin" ]]; then
            [[ $state == closed ]] || return 1
            state=open
        elif [[ $line == "$end" ]]; then
            [[ $state == open ]] || return 1
            state=closed
        fi
    done < "$1"
    [[ $state == closed ]]
}

# Resolve symlinks so rename replaces the target, not the link itself.
resolve_rc() {
    local path=$1 link count=0
    while [[ -L $path ]]; do
        (( count += 1 ))
        (( count <= 40 )) || return 1
        link=$(readlink "$path") || return 1
        if [[ $link == /* ]]; then path=$link; else path="$(dirname "$path")/$link"; fi
    done
    printf '%s\n' "$path"
}
remove_hook() (
    local target tmp
    target=$(resolve_rc "$1") || exit 1
    if [[ -f $target ]]; then
        local links
        if [[ $(uname) == Darwin ]]; then
            links=$(stat -f %l "$target") || exit 1
        else
            links=$(stat -c %h "$target") || exit 1
        fi
        if [[ $links != 1 ]]; then
            printf 'refusing to replace hard-linked startup file %s\n' "$target" >&2
            exit 1
        fi
    fi
    tmp=$(mktemp "$target.smcli.XXXXXX") || exit 1
    trap 'rm -f "$tmp"' EXIT
    cp -p "$target" "$tmp" || exit 1
    awk -v b="$begin" -v e="$end" '$0 == b {skip = 1; next} skip && $0 == e {skip = 0; next} !skip' "$target" > "$tmp" || exit 1
    mv -f "$tmp" "$target"
)

# 3. Shell hooks: only the marked block install.sh wrote; the rest of each file is kept as is.
for file in "${rc_files[@]}"; do
    [[ -f $file ]] && grep -qxF "$begin" "$file" || continue
    validate_block "$file" || die "malformed smcli block in $file; not modifying"
    remove_hook "$file" || die "could not update $file; not modifying"
    rm -f "$file.smcli-backup"
    say "Removed the smcli hooks from $file"
done
for file in "${rc_files[@]}" "$HOME/.bash_profile" "$HOME/.profile"; do
    [[ -f $file ]] && grep -q 'shell-init' "$file" && grep -q smcli "$file" \
        && printf 'note: %s still mentions smcli shell-init (added by hand?); remove that line yourself.\n' "$file" >&2
done

# Remove the programs first so a hook in an open terminal cannot recreate the state folder afterward.
rm -f "$prefix/smcli" "$prefix/smcli-service"

# 4. Data: database (with its WAL and shared-memory files), search index, settings, service socket.
if [[ -z $keep_data ]]; then
    for base in "${dbs[@]}"; do
        rm -f "$base" "$base-wal" "$base-shm" "$base-journal" "$base.v7.bak" "$base.migration.lock"
        rm -rf "$base.search"
    done
    if (( ${#extras[@]} )); then
        rm -f "$state_db.moving" "$state/smcli/.legacy-move.lock" "$state/smcli/kept-keys-bash" "$state/smcli/kept-keys-zsh" \
            "$state/smcli/kept-keys-fish" "$state/smcli/.bash3-warned" \
            "$(dirname "$legacy")/.bash3-warned"
        rmdir "$(dirname "$legacy")" 2>/dev/null || true
        rmdir "$state/smcli" 2>/dev/null || true
    fi
    rm -f "$(dirname "$db")/.bash3-warned"
    rmdir "$(dirname "$db")" 2>/dev/null || true
    rm -f "$config"
    rmdir "$(dirname "$config")" 2>/dev/null || true
    # Same FNV-1a name as service_location.rs (bytes, LC_ALL=C): only this database's socket/lock.
    service_fp=$(export LC_ALL=C; h=$((0xcbf29ce484222325)); t=$db
        for ((i = 0; i < ${#t}; i++)); do printf -v c '%d' "'${t:i:1}"; (( c >= 0 )) || c=$((c + 256)); h=$(( (h ^ c) * 0x100000001b3 )); done
        printf '%016x' "$h")
    # Absolute dirs only, same precedence filters as ServiceLocation::new.
    runtime_dirs=()
    if [[ ${SMCLI_RUNTIME_DIR:-} == /* ]]; then runtime_dirs+=("$SMCLI_RUNTIME_DIR")
    elif [[ ${XDG_RUNTIME_DIR:-} == /* ]]; then runtime_dirs+=("$XDG_RUNTIME_DIR/smcli")
    else
        if [[ ${TMPDIR:-} == /* ]]; then runtime_dirs+=("$TMPDIR/smcli-$(id -u)")
        else runtime_dirs+=("/tmp/smcli-$(id -u)")
        fi
    fi
    for runtime in "${runtime_dirs[@]}"; do
        if [[ -d $runtime ]]; then
            rm -f "$runtime/service-${service_fp}.sock" "$runtime/service-${service_fp}.lock"
            rmdir "$runtime" 2>/dev/null || true
        fi
    done
    say "Deleted smcli's history, search index and settings"
fi

# 5. The rest of the install, this script last.
rm -rf "$prefix/blink-shell" "$prefix/potion-shell-16m"
rm -rf "$prefix/smcli-data"
# Old layout: delete only the files smcli shipped, and the folder only if that empties it.
for old in "tldr tldr.jsonl LICENSE.md" "cheat cheat.jsonl LICENSE.txt"; do
    set -- $old
    d="$prefix/$1"; shift
    [[ -d $d && ! -L $d ]] || continue
    for name in "$@"; do rm -f "$d/$name"; done
    rmdir "$d" 2>/dev/null || true
done
say "Removed smcli. Open a new terminal (the current one keeps the old hooks until it exits)."
rm -f "$prefix/smcli-uninstall"
