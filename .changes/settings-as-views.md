---
workspace: minor
---
Forms in the TUI can be filled in: ↑↓ walk a form's fields, Enter types into a text, number or secret field (Esc drops the change), ←/→ or Space change a switch or a choice, and a long panel scrolls to what is selected. In the GUI, a form field follows the value its view draws, so a change made elsewhere shows.

Settings is the same in both clients, drawn from views the daemon sends (ADR 0045, phase 4): General, Agent CLIs, Models, Codemax, Plugins, Budgets, Skills and Spend. New in the TUI (`/settings`, or the Settings pane; Tab or `[` `]` changes section): budgets, ticking models and their compaction limits, codemax's models, stages and rules, the profile, step limit and archive days. A change made in one client, or by hand in settings.toml, shows in the other at once. In the GUI, ticking models and logging in to Claude Code moved to Models and Agent CLIs, web search's switch moved to General, and a window's own choices have their own section. Providers & keys stays a GUI page: a key goes straight to the keychain, never through a view. Views can offer `open: {kind: "login", id}`, an agent CLI's own sign-in.
