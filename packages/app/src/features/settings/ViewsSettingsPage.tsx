import {
  BackLink,
  DETAIL_COL,
  PageChrome,
  SETTINGS_SCROLL_DESKTOP_PADDING,
  scrollCol,
  useIsMobile,
} from "@borg/ui";
import { useSettings } from "../../lib/settings";
import { CARD, Switch } from "./fields";

/** The daemon's key for the switch. On unless it was turned off. */
export const VIEWS_ENABLED_KEY = "artifacts.enabled";

/**
 * Settings → Views. One switch: whether Borg may build a view beside the
 * conversation. Off, the agent has no tool for it and answers in text.
 */
export function ViewsSettingsPage() {
  const isMobile = useIsMobile();
  const { settings, save, saveError } = useSettings();

  return (
    <PageChrome title="Views">
      <div className={scrollCol(isMobile, SETTINGS_SCROLL_DESKTOP_PADDING)}>
        <div className={DETAIL_COL}>
          <BackLink to="/settings" label="Settings" />
          <h2 className="m-0 text-[24px] leading-[1.2] font-light tracking-[-0.025em] text-ink">
            Views
          </h2>
          {saveError && (
            <div
              role="alert"
              className="rounded-[10px] border border-alert bg-alert-soft px-4 py-3 text-[12.5px] leading-[1.45] text-ink2"
            >
              {saveError.message}
            </div>
          )}
          {settings.state === "ready" && (
            <div className={CARD}>
              <Switch
                label="Let Borg build views"
                on={settings.data.get(VIEWS_ENABLED_KEY)?.value !== "false"}
                onChange={(on) => void save(VIEWS_ENABLED_KEY, String(on))}
              />
            </div>
          )}
        </div>
      </div>
    </PageChrome>
  );
}
