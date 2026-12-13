/**
 * The markers an agent answers with to mean "nothing to say": `[SILENT]` (the
 * scheduled-task sentinel), `<SILENT>` and `HEARTBEAT_OK`. Mirrors
 * `is_silent_interactive` in `crates/cortex/src/agent/silence.rs`, which a
 * channel uses to not deliver such a reply; the conversation view hides it the
 * same way, so a person never reads the protocol token as Borg's answer.
 */
const MARKERS = ["[SILENT]", "<SILENT>", "HEARTBEAT_OK"] as const;

/** Format characters that change nothing on screen (`[​SILENT]`). */
const INVISIBLE = /[​-‍⁠﻿]/g;

/** True when the whole reply is one marker, with at most punctuation after it. */
export function isSilentReply(text: string): boolean {
  const reply = text.replace(INVISIBLE, "").trim();
  return MARKERS.some((marker) => {
    const head = reply.slice(0, marker.length);
    // Only a bracketed marker folds case: `heartbeat_ok` is an ordinary word.
    const opens = marker.startsWith("HEARTBEAT") ? head === marker : head.toUpperCase() === marker;
    return opens && /^[\p{P}\p{S}\s]*$/u.test(reply.slice(marker.length));
  });
}
