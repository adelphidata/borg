import { useSyncExternalStore } from "react";

/**
 * Whether Borg has made a view yet.
 *
 * Navigation shows "Views" only once there is one. The app's frame asks the
 * daemon as the person moves between pages, and a conversation says so the
 * moment the agent saves one; the sidebar, the phone's More list and the
 * command palette all read the answer here, so none of them asks again.
 */
let has = false;
const listeners = new Set<() => void>();

export function setHasViews(next: boolean): void {
  if (next === has) return;
  has = next;
  listeners.forEach((listener) => listener());
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

const read = () => has;

export function useHasViews(): boolean {
  return useSyncExternalStore(subscribe, read, read);
}
