# 0025: Codemax as a session switch, and the model lists pickers show

Status: accepted (2026-11-22). Supersedes ADR 0018's `codemaxing` profile.

Extended by ADR 0029: `[codemax]` in `settings.toml` also holds the review model, four stage switches (`plan_first`, which decides whether turning codemax on enters plan mode; `switch_on_approval`, which decides the non-plan modes' model), the limits and `[codemax.friction]`.

## Context
- **Codemaxing was buried in a profile.** `profiles/codemaxing.toml` (`coding` plus `default_mode = "plan"` and the router's `mode_models`) meant picking a different profile for each kind of work.
- **A pick broke it.** A model picked with `/model` or the picker is a `model.selected` override the router ranks first. After a pick, approving a plan no longer moved the session to Sonnet.
- **The pickers were noisy.** They listed every catalog model of every provider the session had.

## Decisions
1. **Codemax is a session setting.** `codemax: bool` lives in `sessions/<id>/settings.json`, set by:
   - `session.create {codemax}` (`None` takes Settings' default);
   - `session.configure {codemax}`;
   - the New session dialog's checkbox, the header's Codemax chip, TUI `/codemax [on|off]` and `pdh run --codemax`.

   Turning it on also enters plan mode.
2. **Routing:** when `codemax` is on, `settings::compose` sets the router's `mode_models` before the mode is applied:
   - `plan` = [plan model, …the profile's models];
   - `ask` and `auto` = [implement model, …the profile's models].

   So the profile's own list stays as fallbacks. With codemax off nothing is added, and modes don't change the model.
3. **A pick lasts until the mode changes.** In a codemax session, every mode change (plan approval, `/mode`, Shift-Tab) emits `model.selected {provider: null, cleared: true}`, which the router folds as no override. Sessions without codemax keep their pick across modes.
4. **Settings → Models** (in `settings.toml`):
   - `[codemax] plan`, `implement`: defaults `claude-plan/claude-opus-5-5` and `claude-plan/claude-sonnet-5-5`;
   - `[codemax] on_by_default`;
   - `models`: the ticked `provider/model` ids.
5. **Model lists:**
   - **`settings.models {provider}`** lists every model the provider's saved key reaches. It uses the same requests as Test (`keys::list`). `claude-plan` comes from the shipped catalog, since `claude -p` can't list models.
   - **`settings.pick {ids, on}`** ticks or unticks.
   - **`model.list`** keeps only ticked ids, plus the codemax models of a codemax session. When nothing is ticked, it keeps everything.
6. **Ticked models bring their provider.** At `session.create`, a ticked or codemax model whose provider slot the profile lacks adds `providers/<name>.toml`, but only when its key is saved (or, for Bedrock, an AWS profile). `claude-plan`, Ollama and LM Studio need no key.
7. **The profile goes.** `profiles/codemaxing.toml` is removed. The name `codemaxing` is an alias (`profile::alias`) for `coding` with codemax on, for `pdh run --profile` and a saved default profile.

## Consequences
- **No kernel or WIT change.** The protocol change is additive.
- **The router plugin is unchanged.** A null provider already folds to no override; a test now pins that.
- **Not done:** a per-session list of ticked models, and prices for models the shipped catalog doesn't know.
