# Shell functions that stage libraries for the image. Sourced by stage.sh
# and makemkv.sh in the build stages; not a program.

copy_elf() {
    # copy_elf SOURCE DEST: dereferenced, stripped, read-only for all.
    cp -L "$1" "$2"
    strip --strip-unneeded "$2"
    chmod 0644 "$2"
}

copy_debian() {
    # copy_debian LIB STAGE: the build stage's Debian library LIB, to the
    # same folder in STAGE, with its package's copyright file. Its path there
    # is left in $dest.
    multiarch=/usr/lib/$(uname -m)-linux-gnu
    dest="$2$multiarch/$1"
    mkdir -p "$2$multiarch"
    copy_elf "$multiarch/$1" "$dest"
    pkg=$(dpkg -S "$(readlink -f "$multiarch/$1")" | head -n 1 | cut -d: -f1)
    [ -f "/usr/share/doc/$pkg/copyright" ] || { echo "$1: no copyright file for package $pkg" >&2; exit 1; }
    mkdir -p "$2/usr/share/licenses/$pkg"
    cp "/usr/share/doc/$pkg/copyright" "$2/usr/share/licenses/$pkg/copyright"
}

copy_needed() {
    # copy_needed BUILT DEST BASE STAGE OBJECT...
    #
    # Copy every shared library the objects need, found from their DT_NEEDED
    # entries, and what those need in turn: from the folder BUILT, where the
    # image's own libraries were built, to DEST; otherwise from the build
    # stage's Debian system folder to the same folder in STAGE, unless the
    # base image has it in BASE. Each library is copied under its SONAME as a
    # plain file and stripped.
    built=$1 built_dest=$2 base=$3 stage=$4
    shift 4
    multiarch=/usr/lib/$(uname -m)-linux-gnu
    queue=$*
    seen=" "
    while [ -n "$queue" ]; do
        next=
        for obj in $queue; do
            for lib in $(objdump -p "$obj" | awk '$1 == "NEEDED" { print $2 }'); do
                case "$seen" in *" $lib "*) continue ;; esac
                seen="$seen$lib "
                if [ -e "$built/$lib" ]; then
                    dest="$built_dest/$lib"
                    [ -e "$dest" ] || copy_elf "$built/$lib" "$dest"
                elif [ -e "$base/$lib" ]; then
                    continue
                elif [ -e "$multiarch/$lib" ]; then
                    copy_debian "$lib" "$stage"
                else
                    echo "$obj needs $lib, which is nowhere" >&2
                    exit 1
                fi
                next="$next $dest"
            done
        done
        queue=$next
    done
}
