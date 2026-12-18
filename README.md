# myScreenpipe

A personal fork of [screenpipe](https://github.com/screenpipe/screenpipe).

**For what screenpipe is, how to install it and how to use it, read the
[original README](https://github.com/screenpipe/screenpipe/blob/main/README.md).**

This branch (`myScreenpipe`) tracks upstream `main` and adds the changes below.
They are for personal, non-commercial use under LICENSE.md section 2. Build and
install details, and exactly what the personal build flag changes, are in
[PERSONAL.md](PERSONAL.md).

## How this branch differs

### Personal build

- `NEXT_PUBLIC_SCREENPIPE_PERSONAL_BUILD=1` turns off telemetry (Sentry,
  PostHog, resource telemetry) and seeds new settings with ChatGPT / Codex and
  Ollama presets instead of Screenpipe Cloud.
- Personal builds never auto-update, and show their commit in the app.
- `personal/mac-build.sh` builds the app on a Mac; `personal/mac.sh install`
  signs it with a stable local certificate (so macOS permissions survive
  rebuilds), swaps it in and rolls back if it doesn't come up healthy.

### Data stays local

- Pipes run only on Codex (ChatGPT sign-in) or a model on this machine.
  Screenpipe Cloud and other remote providers are refused, and pipe tokens
  can't call the local routes that forward to the cloud.
- Each pipe run gets its own Pi config holding only the provider it uses;
  provider API keys from the app's environment are removed.
- Audio is transcribed only on this device, including for paid accounts.

### Added features

- **Semantic search:** a local embedding model (all-MiniLM-L6-v2), a
  background embedding worker and a hybrid `GET /search/semantic` endpoint.
- **Ask-memory recall** in the app chat and the MCP server; chat links each
  claim about past activity to the moment it happened.
- **Project tagging:** rules-based tagging of captured frames by project
  (`personal/project-rules.json`).
- **Workstream and standup pipes** (`personal/pipes/`): hourly and daily
  per-project summaries, and a `day-recap` standup built from them and meeting
  transcripts.
- **Code snippet capture** (opt-in) from clipboard copies, with a secret
  filter, local titling via Ollama, and a search-snippets MCP tool.
- **Parallels VM context:** a helper that labels frames with the app running
  inside a Windows VM.

### Fixes not (yet) in upstream

- Pipe fallback no longer marks a model "out of credits" because the run's
  text contains a word like "quotations"; it reads only provider errors.
- A run whose final answer is a tool call written as text counts as failed,
  not successful.
- Each pipe run's header includes its execution id and trigger.
- On macOS, bun/Pi trust the system certificate store, so pipes work behind a
  TLS-inspecting VPN.
- Speaker-embedding CoreML fixes (CPU fallback, stale temp-folder cleanup).
- Privacy filters and input capture still apply to apps the accessibility
  denylist skips.

## Keeping up with upstream

Upstream `main` is merged into `myScreenpipe` periodically. Everything outside
the list above behaves as upstream does.
