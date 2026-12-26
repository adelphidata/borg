/**
 * Ref for a box that may scroll and holds nothing to focus: makes it a Tab stop
 * while its content overflows, so the arrow keys can scroll it. A box that fits
 * stays out of the Tab order.
 */
export function scrollFocus(el: HTMLElement | null): (() => void) | undefined {
  if (!el || typeof ResizeObserver === "undefined") return undefined;
  const sync = () => {
    if (el.scrollHeight > el.clientHeight || el.scrollWidth > el.clientWidth) el.tabIndex = 0;
    else el.removeAttribute("tabindex");
  };
  // A box at its height cap does not resize when text is added to it.
  const resized = new ResizeObserver(sync);
  const edited = new MutationObserver(sync);
  resized.observe(el);
  edited.observe(el, { childList: true, characterData: true, subtree: true });
  sync();
  return () => {
    resized.disconnect();
    edited.disconnect();
  };
}
