import {
  BackLink,
  DETAIL_COL,
  PageChrome,
  SETTINGS_SCROLL_DESKTOP_PADDING,
  scrollCol,
  useIsMobile,
} from "@borg/ui";
import { useSettings } from "../../lib/settings";
import { CARD, MoreOptions, Switch, TextSetting } from "./fields";

/** The daemon's key for the switch. On unless it was turned off. */
export const VIEWS_ENABLED_KEY = "artifacts.enabled";
/** The sites a page may reach, apart by commas. Empty: none. */
export const PAGE_HOSTS_KEY = "artifacts.page_allowed_hosts";

/**
 * Settings → Views. One switch: whether Borg may build a view beside the
 * conversation. Off, the agent has no tool for it and answers in text.
 *
 * One step deeper: the sites a page Borg wrote may reach. None by default,
 * and most people never need one.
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
              {/* The daemon names the key in front of its reason. A person
                  reads the reason. */}
              {saveError.message.replace(/^artifacts\.[a-z_.]+:\s*/, "")}
            </div>
          )}
          {settings.state === "ready" && (
            <div className={CARD}>
              <Switch
                label="Let Borg build views"
                on={settings.data.get(VIEWS_ENABLED_KEY)?.value !== "false"}
                onChange={(on) => void save(VIEWS_ENABLED_KEY, String(on))}
              />
              <MoreOptions>
                <TextSetting
                  label="Sites a page may use"
                  hint="A page Borg builds cannot reach the internet. It can load from and send to the sites named here."
                  value={settings.data.get(PAGE_HOSTS_KEY)?.value ?? ""}
                  placeholder="cdn.example.com, fonts.example.com"
                  onCommit={(value) => save(PAGE_HOSTS_KEY, value)}
                />
              </MoreOptions>
            </div>
          )}
        </div>
      </div>
    </PageChrome>
  );
}
