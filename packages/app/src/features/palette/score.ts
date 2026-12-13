/** One thing the palette can do. */
export interface Command {
  id: string;
  label: string;
  /** Shown right-aligned: the group, or a chord. */
  hint?: string;
  /** Extra words that should match without being displayed. */
  keywords?: string;
  /**
   * The live state the row acts on, in muted text after the label — `on` /
   * `off` for a toggle. The verb alone never says which way the row will go.
   */
  detail?: string;
  /** Renders a trailing check: this row IS the current value. */
  active?: boolean;
  /**
   * Keeps the palette open after running, for rows you pick by seeing the
   * result — theme being the one that matters.
   */
  keepOpen?: boolean;
  /**
   * Sorts before the score: a lower tier always outranks a higher one, however
   * well the higher one matches. This is how a row with a real name stays
   * above a raw subsystem key that happens to contain the same letters —
   * relevance alone would put `tts.timeout_ms` over "TTS provider enabled".
   * Defaults to 0.
   */
  tier?: number;
  /**
   * Prompt text this row puts in the composer instead of acting on its own.
   *
   * Skills are chosen by the agent, not by the UI: a row that ran one would be
   * the UI deciding, and it has none of what that decision needs. So the row
   * writes what you would have typed and leaves the sending to you.
   *
   * Only a surface that owns a prompt box can honour this, which is why skill
   * rows reach the composer's `/` menu and not ⌘K.
   */
  insert?: string;
  run: () => void;
}

/** Lowercases, and spells every word separator the same way. */
function fold(text: string): string {
  return text.toLowerCase().replace(/[-_.]/g, " ");
}

/**
 * Subsequence match with a relevance score, or null when it does not match.
 *
 * Subsequence rather than substring so "gse" finds "Go to Settings", which is
 * the whole reason to type into a palette instead of reading a menu. The score
 * rewards matches that start a word and that sit close together, so exact
 * prefixes still beat scattered letters.
 *
 * `-`, `_` and `.` read as a space on both sides, so "code review" finds
 * `code-review`. One character folds to one character, which keeps every index
 * into the folded text valid for the original.
 */
export function score(text: string, query: string, options: MatchOptions = {}): number | null {
  if (query === "") return 0;
  const haystack = fold(text);
  const needle = fold(query);

  const positions = options.wordJumps ? wordJumpPositions(haystack, needle) : null;
  if (options.wordJumps && positions === null) return null;

  let total = 0;
  let at = 0;
  let previous = -1;

  for (const [i, char] of [...needle].entries()) {
    const found = positions ? positions[i]! : haystack.indexOf(char, at);
    if (found === -1) return null;

    // A letter starting a word is what the user most likely meant.
    const startsWord = isWordStart(haystack, found);
    if (startsWord) total += 8;
    // Consecutive letters read as a real prefix rather than a coincidence.
    if (found === previous + 1) total += 5;
    else total -= Math.min(found - previous, 6);

    previous = found;
    at = found + 1;
  }

  // Shorter labels matching the same query are the more specific answer.
  return total - haystack.length * 0.05;
}

/** How a query may spread over the text it matches. */
export interface MatchOptions {
  /**
   * Each letter either follows the one before or starts a word: "gse" still
   * finds "Go to Settings", but "notacommand" no longer finds
   * `tunnel.custom.start_command` by picking letters out of the middle of its
   * words. The composer's `/` menu asks for this, since a slash there is just
   * as often the start of a message or a path, and Enter runs what it finds.
   */
  wordJumps?: boolean;
}

function isWordStart(haystack: string, at: number): boolean {
  return at === 0 || /[\s\-_/.]/.test(haystack[at - 1] ?? "");
}

/**
 * Where each letter of `needle` lands when every letter either continues the
 * run before it or starts a word, or `null` when no placement does. Tries the
 * run first and backs off to a later word, so "collab" still finds
 * `conversation.collaboration_mode` after "co" first lands on "conversation".
 */
function wordJumpPositions(haystack: string, needle: string): number[] | null {
  const letters = [...needle];
  const placed: number[] = [];
  // Letter `n` after position `previous` that led nowhere, so each is tried once.
  const dead = new Set<string>();
  const place = (n: number, previous: number): boolean => {
    if (n === letters.length) return true;
    const state = `${n}:${previous}`;
    if (dead.has(state)) return false;
    const char = letters[n]!;
    const attempt = (i: number) => {
      placed[n] = i;
      return place(n + 1, i);
    };
    const run = previous >= 0 && haystack[previous + 1] === char;
    if (run && attempt(previous + 1)) return true;
    for (
      let i = haystack.indexOf(char, previous + 1);
      i !== -1;
      i = haystack.indexOf(char, i + 1)
    ) {
      if (isWordStart(haystack, i) && !(run && i === previous + 1) && attempt(i)) return true;
    }
    dead.add(state);
    return false;
  };
  return place(0, -1) ? placed.slice(0, letters.length) : null;
}

/** How much a keyword-only match gives up to a match on the visible label. */
const KEYWORD_PENALTY = 4;

/** Ranks commands against a query, dropping the ones that do not match. */
export function rank(commands: Command[], query: string, options: MatchOptions = {}): Command[] {
  if (query.trim() === "") return commands;
  const q = query.trim();
  return commands
    .map((command) => {
      // Keywords can match but never out-rank the visible label.
      const direct = score(command.label, q, options);
      const viaKeywords = command.keywords ? score(command.keywords, q, options) : null;
      const candidates = [direct, viaKeywords === null ? null : viaKeywords - KEYWORD_PENALTY];
      const hits = candidates.filter((n): n is number => n !== null);
      return hits.length === 0 ? null : { command, best: Math.max(...hits) };
    })
    .filter((r): r is { command: Command; best: number } => r !== null)
    .sort((a, b) => (a.command.tier ?? 0) - (b.command.tier ?? 0) || b.best - a.best)
    .map((r) => r.command);
}
