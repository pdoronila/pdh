---
workspace: minor
---
The GUI and the TUI share what command results, mode changes and approving a plan do (ADR 0045, phase 1). In the TUI, approving a plan no longer sends it when the mode change fails, `/new` keeps the agent, title, codemax and code mode, `/mode` alone sets ask or auto for every session as the GUI's chip does, and a failed fork no longer leaves its message for the next session. In both, approving a plan gives back what you had typed in the composer.
