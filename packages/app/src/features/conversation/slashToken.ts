/**
 * When a `/` in the composer means "show me what Borg can do".
 *
 * Leading position only, and only while the draft is that one unbroken token.
 * A slash anywhere else is ordinary prose — a path, a date, "and/or" — and a
 * menu that opened on those would be worse than no menu at all. The first space
 * ends it, so "/goal ship the thing" is a sentence again.
 */
const SLASH_TOKEN = /^\/(\S*)$/;

/** The query after a leading `/`, or null when the draft is not a slash token. */
export function slashQuery(draft: string): string | null {
  const match = SLASH_TOKEN.exec(draft);
  return match ? (match[1] ?? "") : null;
}

/**
 * Several words after a leading `/`, on one line: "/plan mode", "/undo file".
 * Null for a single token (that is [`slashQuery`]'s) and for anything else.
 */
const SLASH_PHRASE = /^\/(\S+(?:[ \t]+\S+)+)[ \t]*$/;

export function slashPhrase(draft: string): string | null {
  return SLASH_PHRASE.exec(draft)?.[1] ?? null;
}

/** Lowercase, `-`/`_`/`.` as spaces, runs of space as one. */
function words(text: string): string {
  return text.toLowerCase().replace(/[-_.]/g, " ").replace(/\s+/g, " ").trim();
}

/**
 * Whether `phrase` is how `label` begins, word for word: "undo file" starts
 * "Undo file changes", "plan mode" is "Plan mode". Typed out, a row's name is
 * that row, not a message — sent, "/undo file" reached the model, which went
 * for `git checkout -- .`. A prefix, not the menu's letter-by-letter match:
 * that one finds something in almost any sentence after a slash.
 */
export function phraseNames(label: string, phrase: string): boolean {
  const said = words(phrase);
  const name = words(label);
  return said !== "" && name.startsWith(said);
}
