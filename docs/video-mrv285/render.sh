#!/usr/bin/env bash
# Full 1080p render -> out/mrv285-host-rx-cpu.mp4. Narration must exist first (see SCRIPT.md "Build").
# Pinned to NUMA node 0 so a render never perturbs measurements on saturn's node-1 cores (cpu40/104).
set -euo pipefail
cd "$(dirname "$0")"
npx tsc -p .
taskset -c 0-31,64-95 npx remotion render src/index.ts Mrv285HostRxCpu out/mrv285-host-rx-cpu.mp4 --concurrency=16 --codec=h264 --audio-codec=aac "$@"
