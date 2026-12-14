---
workspace: patch
plan: patch
codemax-guard: patch
---
Leaner prompts for newer models: plan mode drops the all-caps heading and the "step by step, and verify" approval line (the plan's Verification section is the done check), a codemax fix turn no longer asks for another check before the review turn that follows it, and Creator mode lists its tools instead of a fixed loop (plugin_promote still needs a passing trial and a human).
