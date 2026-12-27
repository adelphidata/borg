/**
 * Stands in for `@borg/ui`'s code highlighter in the viewer build.
 *
 * The highlighter loads a grammar for each language when it is first needed.
 * The viewer is one script in one file and loads nothing, so code in a view's
 * text is shown plain.
 */
export function peekHighlight(_code: string, _tag: string | undefined): string | undefined {
  return undefined;
}

export async function highlight(_code: string, _tag: string | undefined): Promise<string | null> {
  return null;
}
