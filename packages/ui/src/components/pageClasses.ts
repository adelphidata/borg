/** Class strings shared across pages. */

/**
 * The uppercase micro-label, typography only.
 *
 * Kept separate from the spacing because appending `mb-0` to a string that
 * already carries `mb-3.5` does not reliably win — Tailwind resolves two
 * utilities of equal specificity by stylesheet order, not by their order in
 * the class attribute. A label that needs different spacing composes this with
 * its own margin instead.
 */
export const SECTION_LABEL_TEXT =
  "text-[11px] leading-none font-medium tracking-[0.12em] uppercase text-ink3";

/** The common case: a section label with the standard gap under it. */
export const SECTION_LABEL = `${SECTION_LABEL_TEXT} mb-3.5`;

/**
 * The standard single-line text field, without its width. The border and the
 * focus border use the field and focus tokens, which hold 3:1 against the
 * surface in both themes. Callers add `w-full` or `min-w-0 flex-1`.
 */
export const TEXT_FIELD =
  "rounded-[10px] border border-field bg-surface2 px-4 py-3 text-[13.5px] leading-none text-ink outline-none placeholder:text-ink3 focus:border-focus";

/**
 * The conversation column: transcript, the strip under it, and the composer
 * share one width so the input lines up with what it answers. Wide enough to
 * use a desktop window, capped so a line of prose stays readable.
 */
export const CONVERSATION_COL = "max-w-[880px]";

/** Narrow column used by the connection + setting detail pages. */
export const DETAIL_COL = "flex max-w-[620px] flex-col gap-7";

/** Both settings pages share edge-to-edge 38px desktop padding. */
export const SETTINGS_SCROLL_DESKTOP_PADDING = "p-[38px]";

/**
 * For a page whose rows fill the window: past this width, a row's name and its
 * controls are too far apart to read as one line.
 */
export const WIDE_COL = "[&>*]:max-w-[1120px]";

/** Scrollable page body. Mobile padding is uniform; desktop varies slightly per page. */
export const scrollCol = (isMobile: boolean, desktopPadding: string) =>
  `flex-1 overflow-y-auto ${isMobile ? "px-[22px] py-4" : desktopPadding}`;
