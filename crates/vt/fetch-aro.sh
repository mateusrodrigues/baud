#!/bin/sh
# Puts ghostty's `aro` package in Zig's global cache, from ghostty's own
# mirror. Run it before a build of libghostty-vt that starts without a cache.
#
# ghostty lists aro as lazy, with the mirror's URL, but its translate_c needs
# it and names it by a Codeberg git URL, which is the one Zig 0.17 downloads
# from. When that download fails, Zig 0.17.1 loses the error and crashes
# instead (a segmentation fault, a bus error or a general protection
# exception from `zig build`): the package's path is still undefined when it
# writes the list of dependencies. With the package in the cache, nothing is
# asked of Codeberg.
#
# Not `zig fetch`: in 0.17.1 it caches a tarball with one directory level too
# many, and the build then refuses it for its hash. Zig checks this file's
# contents against the hash in its name, so a wrong one fails the build.
#
# Keep the two values in step with `.aro` in ghostty's build.zig.zon, at the
# commit the bindings pinned in Cargo.toml build. Drop this script once
# ghostty or Zig no longer needs it.
set -eu

commit=d0c8c4d9c55daa7ef6e40cf0f630a5b5e900989b
hash=aro-0.0.0-JSD1QtuBNwCASyBtNF3pqTl_W3oAJQGEVyFAtrBSE_Pa

packages=${ZIG_GLOBAL_CACHE_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/zig}/p
file=$packages/$hash.tar.gz
if [ -e "$file" ]; then
    echo "$file is there already"
    exit 0
fi
mkdir -p "$packages"
# A name of its own until it is whole, so that a failed download leaves
# nothing that Zig would read.
curl -sSfL --retry 5 -o "$file.part" "https://deps.files.ghostty.org/aro-$commit.tar.gz"
mv "$file.part" "$file"
echo "fetched $file"
