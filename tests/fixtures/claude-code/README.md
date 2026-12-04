# Claude Code-inspired modular config

This is rustbucket, not a Claude Code parity implementation. This config
uses the complete UI extensibility branch: ANSI colors,
content-fit transcript, measured input/footer, read-only agent observation,
grouped agent calls and native approval menus with inline once amendment.
Permission choices remain rustbucket's real once/session/project/deny semantics.

Use `RUSTBUCKET_CONFIG_DIR` pointing at this directory with the candidate binary,
or copy **only `init.lua` and `lua/`** to your config directory. These modules
load through the production modular config loader.
Provider/auth setup is independent; no credentials are included. Nothing here
installs configuration or changes the live daemon.

Engine (daemon/session) and UI acceptance tests load these exact sources.
The sibling `quiet-terminal` fixture preserves the earlier local configuration
and its regression coverage; it is not this current presentation.

The two-row footer shows reported identity and actual permission mode. Shift-Tab
cycles daemon-reported modes (opens the picker until loaded); Alt-G selects a
running agent for read-only observation. Up to four agent rows show only reported
telemetry. Missing usage is not invented. Native approval review suppresses the
footer; ask/plan cards and authorization safeguards stay native. Ctrl-G retains
external editing. No fake auto mode, native scrollback or Claude branding is added.
