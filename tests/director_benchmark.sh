#!/usr/bin/env bash
# Copyright 2026 Spunky Tensor
# SPDX-License-Identifier: Apache-2.0
set -euo pipefail
binary=${REELMAESTRO_BINARY:-target/debug/reelmaestro}
catalog=()
if [[ -n ${CATALOG:-} ]]; then catalog=(--catalog "$CATALOG"); fi
while IFS='|' read -r scenario topic; do
  for tier in draft standard premium; do
    for treatment in classic auto; do
      flags=(--video --music-gen)
      if [[ $treatment == auto ]]; then
        flags=(--director auto --video-scenes 2 --hero-shot --effects --score)
      fi
      "$binary" --no-dotenv --studio-estimate --topic "$topic" --quality "$tier" "${catalog[@]}" "${flags[@]}" |
        jq -c --arg scenario "$scenario" --arg tier "$tier" --arg mode "$treatment" \
          '{scenario:$scenario,tier:$tier,mode:$mode,total_usd,script_usd,narration_usd,images_usd,video_usd,music_usd}'
    done
  done
done <<'STORIES'
dialogue|A baker and her apprentice disagree about a missing recipe. Alternate speakers.
documentary|Explain why a lunar eclipse turns the moon red.
continuity|Follow the same red-collared dog from a kitchen to a train station and back.
action|A falling domino triggers an elaborate miniature machine that rings a bell.
emotion|A lighthouse keeper closes the station after 37 years. End with a silent pause.
STORIES
