---
workspace: minor
---
Automatic updates (ADR 0046): release builds look for a newer PDH release on GitHub two minutes after the daemon starts and every six hours, then download it, check its SHA-256 and code signature, install it (the `.app`, a release folder or a lone binary, plus `$PDH_HOME`'s profiles, agents, pipelines and plugins) and hand the daemon over to it without losing a session. A release that speaks another protocol is installed and asks for a restart. Settings → General has an "Automatic updates" switch (on by default), the update state, and Check / Install buttons; `pdh update [--check]` and `daemon.update` do the same on demand.
