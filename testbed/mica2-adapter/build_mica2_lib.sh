#!/usr/bin/env bash
# Build static library `/tmp/mrv281-upstream/libmrv281_mica2.a` from 100% unmodified
# upstream MICA2 (`github.com/efficient/mica2`, commit d54007c) plus the minimal
# MRV-281 C++ transport adapter (`mrv281_mica2_adapter.cc`).
#
# Run inside `devenv shell` from `/home/hongtao/dev/marvell-mrv281`.
set -euo pipefail

MICA_SRC="${MICA_SRC:-/tmp/mrv281-upstream/mica2}"
ADAPTER_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
OUT_DIR="${OUT_DIR:-/tmp/mrv281-upstream/mica2-objs}"
OUT_LIB="${OUT_LIB:-/tmp/mrv281-upstream/libmrv281_mica2.a}"

if [ ! -d "$MICA_SRC/src/mica" ]; then
    echo "ERROR: $MICA_SRC missing; clone https://github.com/efficient/mica2 first." >&2
    exit 1
fi

# Strictly verify upstream repo has ZERO modifications to tracked files.
UPSTREAM_DIFF="$(git -C "$MICA_SRC" diff --stat)"
if [ -n "$UPSTREAM_DIFF" ]; then
    echo "ERROR: Upstream MICA2 repo $MICA_SRC has local modifications:" >&2
    echo "$UPSTREAM_DIFF" >&2
    exit 1
fi
UPSTREAM_SHA="$(git -C "$MICA_SRC" rev-parse --short=12 HEAD)"

rm -rf "$OUT_DIR" && mkdir -p "$OUT_DIR"

CXXFLAGS="-std=c++14 -faligned-new -DNDEBUG -O3 -march=native -mno-rtm -pthread -I$MICA_SRC/src -I$ADAPTER_DIR -Wno-unused-function -Wno-deprecated-declarations -Wno-class-memaccess"

UPSTREAM_SRCS=(
    src/mica/util/config.cc
    src/mica/util/cityhash/city_mod.cc
    src/mica/util/lcore.cc
    src/mica/util/stopwatch.cc
    src/mica/util/zipf.cc
)

echo "Building 100% unmodified upstream MICA2 ($UPSTREAM_SHA) + thin adapter..."
PIDS=()
for src in "${UPSTREAM_SRCS[@]}"; do
    obj="$OUT_DIR/$(basename "$src" .cc).o"
    g++ $CXXFLAGS -c "$MICA_SRC/$src" -o "$obj" &
    PIDS+=($!)
done
# siphash24.c is compiled as C++ in upstream CMakeLists.txt:126
g++ $CXXFLAGS -x c++ -c "$MICA_SRC/src/mica/util/siphash/siphash24.c" -o "$OUT_DIR/siphash24.o" &
PIDS+=($!)

g++ $CXXFLAGS -c "$ADAPTER_DIR/mrv281_mica2_adapter.cc" -o "$OUT_DIR/mrv281_mica2_adapter.o" &
PIDS+=($!)

for pid in "${PIDS[@]}"; do
    wait "$pid"
done

rm -f "$OUT_LIB"
ar rcs "$OUT_LIB" "$OUT_DIR"/*.o
echo "Built $OUT_LIB ($(stat -c%s "$OUT_LIB") bytes, upstream=$UPSTREAM_SHA, git diff: 0 lines)"
