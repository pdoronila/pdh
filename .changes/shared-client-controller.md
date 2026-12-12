---
workspace: minor
---
The GUI and the TUI share what command results, mode changes and approving a plan do (ADR 0045, phase 1). In the TUI, approving a plan no longer sends it when the mode change fails, `/new` keeps the agent, title, codemax and code mode, `/mode` alone sets ask or auto for every session as the GUI's chip does, and a failed fork no longer leaves its message for the next session. In both, approving a plan gives back what you had typed in the composer.

The GUI and the TUI also share how sessions open and messages are sent (ADR 0045, phase 2). Messages go out one at a time per session, in order, and survive a reconnect or a daemon restart; one that may have arrived is shown to you instead of being sent again, and one that was refused comes back to the composer. A second message typed while a session opens is no longer refused as busy. A message to a stopped session resumes it. The GUI tries a session that failed to open again by itself, and the TUI passes a profile's keys on to forks.
