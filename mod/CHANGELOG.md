# Changelog

## 1.2.1 — Quick Look bar view switch

- **Quick Look bar view** (Settings → General, on by default): Robo and the
  mini mascots sit where the Ambxst logo was in the bar, as before. Turn it
  off and the bar shows the stock Ambxst logo again; Robo stays in the notch.

## 1.2.0 — Hermes in the notch

- **Hermes in the chat**: pick **Hermes** in the chat's provider list (right
  after Claude Code) to talk to your own [Hermes Agent](https://github.com/NousResearch/hermes-agent)
  from the notch. It runs `hermes acp` with your Hermes setup and model
  (or one you pick), streams its answer, shows its tool steps on the
  conversation's mini, continues the same Hermes session turn after turn,
  and Stop interrupts it. Hermes's edit approvals and questions come up as
  the chat's cards.
- **Hermes approvals from the notch**: the Hermes plugin now answers
  Hermes's command approvals, so Allow / Always / Deny work from the notch
  for Hermes in a terminal, the TUI, Desktop or the chat. Approvals for chats
  on Telegram, Discord and other gateways stay on that platform, and if Robo
  isn't running (or nobody answers), Hermes asks in its own prompt as before.
- **One-click Hermes setup**: *Agents → Hermes Agent* now also turns the
  plugin on and selects it for approvals (`hermes plugins enable` and
  `hermes config set`), and removing it undoes exactly that.

## 1.1.3 — Always, YOLO and fixes

- **Always on chat permission cards**: next to Deny / Allow (key A). It
  allows that request for the rest of that one conversation, as Claude
  Code's own "don't ask again" does (the command, and its folder when it is
  outside the working ones); every other chat still asks.
- **YOLO permission level**, one above Auto and shown in red: the chat runs
  Claude Code with `--dangerously-skip-permissions`, so nothing is checked or
  asked. Questions from Claude still come up as a card.
- The OpenCode plugin loads in OpenCode 2 (a default export with an `id` and
  `setup`, from upstream Coucou), without sending its events twice.
- Pill labels no longer run under the little mascot.
- A chat's question card offers **Skip** again instead of "Answer in
  terminal".

## 1.1.2 — clean greeting hands

- The greeting's hands no longer show a pale square around them (the shading
  used a clip and an even-odd fill that Qt's threaded Canvas ignores).
- The settings button on the chat page now opens Ambxst's settings on the AI
  tab, as it already did from the home page.
- When Claude Code exits straight away (not logged in, a bad flag…), the chat
  shows what it said instead of "Broken pipe".

## 1.1.1 — new greeting hands

- **New hands in the launch greeting**: Robo waves with simple hands, one
  short rounded bar each beside his head, in his own shell colour and lit
  like it. Axenide gets round hands in his colour.

## 1.1.0 — installs itself

Installing or updating the mod in Ambxst is now all there is to do: no Rust,
no build, no service to set up.

- **The mod sets up its daemon**: on shell start it checks `ambxst-robo` and,
  when it is missing or not the mod's version, downloads the matching
  release build (x86_64 or aarch64), checks its SHA-256, installs it in
  `~/.local/bin`, writes and enables the user service and starts it. Where no
  ready-made build fits, it builds the release's sources with `cargo` if it
  can. The notch and Robo's tab show "Setting up Robo…", "Updating Robo's
  core…" or what went wrong, with **Retry**.
- **Updates follow the mod**: after a mod update the daemon is replaced by the
  same version, restarted once no chat reply is under way. Until then Robo's
  tab says the update is waiting, and the island takes the new daemon's
  settings as soon as it answers.
- **Claude Code in one click**: the first time, Robo's tab offers to connect
  Claude Code (its hooks, with a backup of `~/.claude/settings.json`).
  Installed hooks and the hook relay now follow the daemon's version on their
  own.
- The daemon answers a new `version` request; the user service refreshes the
  hook relay on every start (`AMBXST_ROBO_INSTALL_RELAY=1`).
- Releases are built by GitHub Actions (`.github/workflows/release.yml`) and
  attached to each tag's release with `SHA256SUMS`.
- **Smoother notch**: opening the notch onto a chat lays the conversation out
  once, at its final size, instead of re-wrapping and re-scrolling it on every
  frame of the spring; older messages fill in above without moving what you
  see.
- The finished popup no longer shows stray scrollbar arrows beside a short
  answer.
- GitHub card errors are logged once, with GitHub's own message, instead of
  a bare count every 5 minutes.
- README: a "reply at a glance" demo.
- The manifest no longer requires `ambxst-robo` on `PATH` (a fresh system
  could not enable the mod), and declares that the mod installs its daemon.
  This update therefore asks for a review in Ambxst.

Upgrading from 1.0.0: the update replaces the daemon you built in
`~/.local/bin` and rewrites `~/.config/systemd/user/ambxst-robo.service`
(keep your own changes in a drop-in). Developers: `touch
~/.config/ambxst-robo/dev` keeps the mod off your own builds.

## 1.0.0 — first public release

Ambxst Robo puts Coucou's island in Ambxst's notch, with a Rust daemon in
place of Coucou's Tauri backend.

- **Agents in the notch**: Claude Code, Codex, Gemini CLI, Cursor Agent,
  GitHub Copilot CLI and others, hooked through a small relay; one pill per
  session, with what it is doing and when it finished.
- **Approve and answer without switching windows**: permission requests
  (with their diffs) and agents' questions open the notch on their own,
  without taking the keyboard; Allow / Deny or pick an answer from there.
- **Chat**: with Claude through the Claude Code CLI (in a folder you choose,
  asking before each tool or in read-only, edit or auto mode), the API, or a
  local OpenAI-compatible server (Ollama, LM Studio, your own); saved chats
  and history.
- **Drop files** on the notch or the bar to hand them to the chat.
- **Two mascots**: Axenide (the Ambxst logo come to life, the default) and
  Robo, a TV-headed robot whose shape, antenna and colours you pick in
  Settings → Style; they react to what your agents do, greet you, sleep and
  can live on the desktop.
- **Integrations and pills**: GitHub, Vercel, Resend, n8n, Spotify and other
  media, Claude and Codex plan usage, a weekly recap you can share.
- **Settings inside Ambxst** (its AI tab): agents and hooks, chat providers
  and keys (kept in the Secret Service), integrations, shortcuts, sounds and
  style, in the languages Coucou ships.
- `ambxst-robo --migrate-from-coucou` copies settings, chats, keys and hooks
  over from Coucou on Linux.

Tested on Ambxst 1.3.12 (Hyprland).
