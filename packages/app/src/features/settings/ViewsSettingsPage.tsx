import {
  BackLink,
  DETAIL_COL,
  PageChrome,
  SETTINGS_SCROLL_DESKTOP_PADDING,
  scrollCol,
  useIsMobile,
} from "@borg/ui";
import type { artifacts } from "@borg/client";
import { type DaemonSetting, useSettings } from "../../lib/settings";
import { useQuery } from "../../lib/useDaemon";
import { CARD, KeyField, MoreOptions, SelectSetting, Status, Switch, TextSetting } from "./fields";

/** The daemon's key for the switch. On unless it was turned off. */
export const VIEWS_ENABLED_KEY = "artifacts.enabled";
/** Whether the owner may make a link to a view. On unless it was turned off. */
export const SHARING_ENABLED_KEY = "artifacts.sharing_enabled";
/** How many days a new link lasts. "0": until it is taken back. */
export const SHARE_DAYS_KEY = "artifacts.share_default_expiry_days";
/** Whether a link may let whoever opens it ask for another layout. Off unless turned on. */
export const VIEWER_REQUESTS_KEY = "artifacts.viewer_requests_enabled";
/** The choices for it. One the daemon holds that is not here is added. */
const SHARE_DAYS = ["1", "7", "30", "0"];
/** The sites a page may reach, apart by commas. Empty: none. */
export const PAGE_HOSTS_KEY = "artifacts.page_allowed_hosts";

/** The decision model that plans a layout. "none": Borg lays a view out itself. */
export const DECISION_PROVIDER_KEY = "decision.provider";
export const DECISION_MODEL_KEY = "decision.model";
export const DECISION_ADDRESS_KEY = "decision.base_url";

/**
 * The decision model that plans the layout of a view, for the people who
 * have one. The providers come from the daemon; the page names none.
 */
function LayoutPlanner({
  settings,
  save,
}: {
  settings: Map<string, DaemonSetting>;
  save: (key: string, value: string) => Promise<boolean>;
}) {
  const value = (key: string) => settings.get(key)?.value ?? "";
  // A saved key is no setting, so the catalog is also asked again by hand.
  const fingerprint = [DECISION_PROVIDER_KEY, DECISION_MODEL_KEY, DECISION_ADDRESS_KEY]
    .map(value)
    .join("\n");
  const catalog = useQuery((borg) => borg.artifacts.getDecisionCatalog({}), [fingerprint]);
  if (catalog.state !== "ready") return null;

  const chosen = value(DECISION_PROVIDER_KEY) || "none";
  const provider: artifacts.DecisionProvider | undefined = catalog.data.providers.find(
    (p) => p.id === chosen,
  );
  return (
    <>
      <SelectSetting
        label="Decision model"
        hint="Picks the numbers and charts of a view from what you asked for, and warns you before you share one that looks private. It is sent your request, the column names of your data and a few sample values, or the first words of a page. Off, Borg lays each view out itself."
        value={chosen}
        options={[
          ["none", "Off"],
          ...catalog.data.providers.map((p): [string, string] => [p.id, p.label]),
        ]}
        onPick={(id) => void save(DECISION_PROVIDER_KEY, id)}
      />
      {provider && (
        <>
          {provider.needsBaseUrl && (
            <TextSetting
              label="Address"
              value={value(DECISION_ADDRESS_KEY)}
              placeholder="http://127.0.0.1:8080"
              onCommit={(address) => save(DECISION_ADDRESS_KEY, address)}
            />
          )}
          <KeyField
            key={provider.id}
            provider={{
              // The key is filed under a name of its own: `custom` is also
              // a chat provider, and its key must not come here.
              id: provider.keyId,
              label: provider.label,
              needsKey: provider.needsKey,
              keyUrl: provider.keyUrl,
              defaultModel: provider.defaultModel,
              defaultVoice: "",
              requiresCommand: false,
              hasKey: provider.hasKey,
              keyLabel: provider.keyLabel,
            }}
            onSaved={catalog.refetch}
          />
          <TextSetting
            label="Model"
            value={value(DECISION_MODEL_KEY)}
            placeholder={provider.defaultModel}
            onCommit={(model) => save(DECISION_MODEL_KEY, model)}
          />
          <Status ok={catalog.data.ready} okText="Ready" problem={sentence(catalog.data.problem)} />
        </>
      )}
    </>
  );
}

/** How long a new share link lasts unless the person picks otherwise. */
function ShareDays({ value, onPick }: { value: string; onPick: (days: string) => void }) {
  const choices = SHARE_DAYS.includes(value) ? SHARE_DAYS : [value, ...SHARE_DAYS];
  return (
    <SelectSetting
      label="A new link lasts"
      value={value}
      options={choices.map((days): [string, string] => [
        days,
        days === "0" ? "Until I take it back" : days === "1" ? "1 day" : `${days} days`,
      ])}
      onPick={onPick}
    />
  );
}

/** The daemon's reason, with a capital to start it. */
function sentence(text: string): string {
  return text === "" ? "" : text[0]!.toUpperCase() + text.slice(1);
}

/**
 * Settings → Views. One switch: whether Borg may build a view beside the
 * conversation. Off, the agent has no tool for it and answers in text.
 *
 * One step deeper: the sites a page Borg wrote may reach, and the decision
 * model that plans a layout. None of either by default, and most people
 * never need one.
 */
export function ViewsSettingsPage() {
  const isMobile = useIsMobile();
  const { settings, save, saveError } = useSettings();
  // A hosted Borg makes no links, and no setting changes that: it gets no
  // switch for them. Until the daemon says so, the switch shows.
  // What the reach says of requests follows the decision model, so it is
  // asked again when that changes.
  const decision =
    settings.state === "ready"
      ? [DECISION_PROVIDER_KEY, DECISION_MODEL_KEY, DECISION_ADDRESS_KEY]
          .map((key) => settings.data.get(key)?.value ?? "")
          .join("\n")
      : "";
  const reach = useQuery((borg) => borg.artifacts.getShareReach({}), [decision]);
  const links = !(reach.state === "ready" && !reach.data.linksOffered);
  const noModel = reach.state === "ready" && !reach.data.requestsPossible;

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
              {saveError.message.replace(/^(artifacts|decision)\.[a-z_.]+:\s*/, "")}
            </div>
          )}
          {settings.state === "ready" && (
            <div className={CARD}>
              <Switch
                label="Let Borg build views"
                on={settings.data.get(VIEWS_ENABLED_KEY)?.value !== "false"}
                onChange={(on) => void save(VIEWS_ENABLED_KEY, String(on))}
              />
              {links && (
                <Switch
                  label="Let me share views by link"
                  on={settings.data.get(SHARING_ENABLED_KEY)?.value !== "false"}
                  onChange={(on) => void save(SHARING_ENABLED_KEY, String(on))}
                />
              )}
              <MoreOptions>
                {links && (
                  <ShareDays
                    value={settings.data.get(SHARE_DAYS_KEY)?.value ?? "7"}
                    onPick={(days) => void save(SHARE_DAYS_KEY, days)}
                  />
                )}
                <TextSetting
                  label="Sites a page may use"
                  hint="A page Borg builds cannot reach the internet. It can load from and send to the sites named here."
                  value={settings.data.get(PAGE_HOSTS_KEY)?.value ?? ""}
                  placeholder="cdn.example.com, fonts.example.com"
                  onCommit={(value) => save(PAGE_HOSTS_KEY, value)}
                />
                <LayoutPlanner settings={settings.data} save={save} />
                {links && (
                  <Switch
                    label="Let people I share with ask for other layouts"
                    warning={
                      noModel && settings.data.get(VIEWER_REQUESTS_KEY)?.value === "true"
                        ? "This needs a decision model."
                        : undefined
                    }
                    on={settings.data.get(VIEWER_REQUESTS_KEY)?.value === "true"}
                    onChange={(on) => void save(VIEWER_REQUESTS_KEY, String(on))}
                  />
                )}
              </MoreOptions>
            </div>
          )}
        </div>
      </div>
    </PageChrome>
  );
}
