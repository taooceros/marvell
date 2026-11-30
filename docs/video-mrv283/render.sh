#!/usr/bin/env bash
# Full 1080p render -> out/mrv283-cn106-rx-speedup.mp4. Narration must exist first (see SCRIPT.md "Build").
set -euo pipefail
cd "$(dirname "$0")"
npx tsc -p .
npx remotion render src/index.ts Mrv283RxSpeedup out/mrv283-cn106-rx-speedup.mp4 --concurrency=16 --codec=h264 --audio-codec=aac "$@"
