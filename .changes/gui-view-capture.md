---
workspace: minor
---
The GUI captures views for previews (ADR 0042): it serves `ui.capture`, drawing the requested tree in a brief borderless window and answering with its PNG, so `pdh ui preview <dir> --png out.png` and Creator's `plugin_preview` get an image while the GUI runs (an app's own window: no Screen Recording permission).
