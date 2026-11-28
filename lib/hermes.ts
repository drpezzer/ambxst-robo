// Port-only chat provider: the user's own Hermes Agent (ambxst-robo
// hermes_chat.rs, over ACP). Like Claude Code (claudecode.ts) it needs no key
// and no address: Hermes's own setup answers. Upstream's providers.ts is left
// untouched: its PROVIDERS list gets Hermes right after Claude Code at load.

import { PROVIDERS, type ProviderDef } from "@coucou/core/providers";
import { N_ } from "@coucou/i18n/i18n";
import { CLAUDE_CODE_ID } from "./claudecode";

export const HERMES_ID: string = "hermes";
/** "Hermes's own model" (hermes_chat.rs DEFAULT_MODEL): no switch is asked. */
export const HERMES_DEFAULT_MODEL = "hermes-default";

export const HERMES: ProviderDef = {
  id: HERMES_ID as ProviderDef["id"],
  name: "Hermes",
  accent: "#C084FC",
  key: null,
  urlField: null,
  defaultModel: HERMES_DEFAULT_MODEL,
  prefer: HERMES_DEFAULT_MODEL,
};

/** The picker's status line while Hermes is the chosen provider. */
export const HERMES_NOTE = N_("Uses your Hermes setup");
/** The picker's label for Hermes's own model (hermes_chat.rs models()). */
export const HERMES_DEFAULT_LABEL = N_("Hermes's own model");

/** The model's label: Hermes's own, or the id it goes by. */
export function hermesModelLabel(id: string): string {
  return !id || id === HERMES_DEFAULT_MODEL ? HERMES_DEFAULT_LABEL : id;
}

/**
 * Providers that run an agent on this machine (a CLI with its own login and
 * tools): they work in a folder (the folder chip, a folder too big to attach)
 * and end their turn with a ChatTurnDone hook.
 */
export function isAgentProvider(id: string): boolean {
  return id === CLAUDE_CODE_ID || id === HERMES_ID;
}

const list = PROVIDERS as ProviderDef[];
if (!list.some((p) => p.id === HERMES_ID)) {
  const at = list.findIndex((p) => p.id === CLAUDE_CODE_ID);
  list.splice(at + 1, 0, HERMES);
}
