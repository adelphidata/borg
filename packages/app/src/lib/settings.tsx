import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  type ReactNode,
} from "react";
import type { BorgError } from "@borg/client";
import { useMutation, useQuery, type QueryResult } from "./useDaemon";

/** One daemon setting: its effective value and whether it differs from the default. */
export interface DaemonSetting {
  key: string;
  value: string;
  /** True when the value is a DB override rather than the compiled default. */
  overridden: boolean;
  /**
   * Curated display metadata from the daemon's settings table. Empty for a key
   * that table does not name — the great majority — which is what marks a
   * setting as internal rather than something to put in front of someone.
   */
  label: string;
  /** `bool` | `float` | `uint` | `select` | `text` | `secret`, or empty. */
  kind: string;
  group: string;
}

interface SettingsContextValue {
  /** Full registry snapshot from `Admin.GetSettings`, keyed by setting key. */
  settings: QueryResult<Map<string, DaemonSetting>>;
  /** Writes one key via `Admin.SetSetting`, then refreshes the snapshot. */
  save: (key: string, value: string) => Promise<boolean>;
  /** Clears one key back to its default via `Admin.UnsetSetting`, then refreshes. */
  clear: (key: string) => Promise<boolean>;
  saving: boolean;
  saveError: BorgError | undefined;
  resetSaveError: () => void;
}

const SettingsContext = createContext<SettingsContextValue | null>(null);

/**
 * The daemon is the source of truth for every setting except the theme, which
 * stays in localStorage because it must apply before first paint.
 */
export function SettingsProvider({ children }: { children: ReactNode }) {
  // The last snapshot the daemon gave, and whether the next fetch is only a
  // refresh nobody asked for. A refresh that fails (the tab came back before
  // the daemon did) keeps what is on screen rather than replacing every
  // setting with an error nothing would retry.
  const last = useRef<Map<string, DaemonSetting> | undefined>(undefined);
  const quiet = useRef(false);
  const settings = useQuery(async (borg) => {
    const background = quiet.current;
    quiet.current = false;
    let snapshot;
    try {
      snapshot = await borg.admin.getSettings({});
    } catch (error) {
      if (background && last.current) return last.current;
      throw error;
    }
    last.current = new Map(
      snapshot.entries.map((e) => [
        e.key,
        {
          key: e.key,
          value: e.value,
          overridden: e.category === "db",
          label: e.label,
          kind: e.kind,
          group: e.group,
        },
      ]),
    );
    return last.current;
  });

  // Another window (the TUI, a second tab) can change a setting, and nothing
  // pushes that here. Coming back to this window is when it gets looked at.
  const { refetch } = settings;
  useEffect(() => {
    const onVisible = () => {
      if (document.visibilityState === "visible") {
        quiet.current = true;
        refetch();
      }
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  }, [refetch]);

  const write = useMutation(
    (borg, vars: { key: string; value: string | null }) =>
      vars.value === null
        ? borg.admin.unsetSetting({ key: vars.key })
        : borg.admin.setSetting({ key: vars.key, value: vars.value }),
    { onSuccess: () => settings.refetch() },
  );

  const save = useCallback(
    async (key: string, value: string) => (await write.run({ key, value })) !== undefined,
    [write.run],
  );
  const clear = useCallback(
    async (key: string) => (await write.run({ key, value: null })) !== undefined,
    [write.run],
  );

  const value = useMemo(
    () => ({
      settings,
      save,
      clear,
      saving: write.pending,
      saveError: write.error,
      resetSaveError: write.reset,
    }),
    [settings, save, clear, write.pending, write.error, write.reset],
  );

  return <SettingsContext.Provider value={value}>{children}</SettingsContext.Provider>;
}

export function useSettings(): SettingsContextValue {
  const ctx = useContext(SettingsContext);
  if (!ctx) throw new Error("useSettings must be used within SettingsProvider");
  return ctx;
}

/**
 * The settings context where one may not exist. A card that renders both
 * inside the app and in isolation (a transcript cell in a test, a failure
 * reported before the provider mounts) uses this to degrade, not throw.
 */
export function useOptionalSettings(): SettingsContextValue | null {
  return useContext(SettingsContext);
}
