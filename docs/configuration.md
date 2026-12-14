# Configuration

The settings file configures a session: the model, the provider endpoint,
the sandbox, the runner budgets, and the retention policy.

## File locations

Settings are read from three layers, merged deepest-first so the later
layer wins:

1. **User** — `~/.houyicoder/settings.json` (`%USERPROFILE%\.houyicoder\settings.json`
   on Windows, or `<HOUYICODER_CONFIG_HOME>/settings.json`). Created
   automatically on first interactive change (`/model`, `/mcp`, `/lsp`,
   or workspace trust), or hand-edited directly.
2. **Project** — `<workspace>/.houyicoder/settings.json`. A team can pin
   a `provider.base_url` or `model.id` here without touching the user's
   global file.
3. **Local** — `<workspace>/.houyicoder/settings.local.json`. Overrides
   the project layer for one checkout and is excluded from Git status
   automatically.

## Quick template (`~/.houyicoder/settings.json`)

Add `$schema` for editor autocompletion and inline validation in VS Code,
Zed, Cursor, Windsurf, and JetBrains IDEs:

```json
{
  "$schema": "https://raw.githubusercontent.com/YiLabsAI/HouYiCoder/main/docs/settings.schema.json",
  "provider": {
    "base_url": "https://api.example.com/v1"
  },
  "model": {
    "id": "gpt-4.1",
    "effort_level": "High"
  },
  "apiKeyHelper": "op read op://Personal/OpenAI/credential"
}
```

## Secret source fields

Three fields name where the API key comes from. Each one hands control
of the key to whoever wrote it, so they are honored from the **user**
settings only — a project or local file carrying one is ignored with a
warning:

| Field | Purpose |
|-------|---------|
| `apiKeyHelper` | A shell command whose stdout is the key. |
| `apiKeyHelperShell` | The interpreter for `apiKeyHelper`. |
| `keychain` | An OS keychain item: `{ "service": "...", "account": "..." }`. |

When none of these is set, the environment is checked for
`OPENAI_API_KEY`, `DASHSCOPE_API_KEY`, or `HOUYICODER_API_KEY`.

## Environment variables

| Variable | Purpose |
|----------|---------|
| `HOUYICODER_CONFIG_HOME` | Redirect the user settings directory. |
| `HOUYICODER_PROJECT` | Override the workspace the sandbox pins to. |
| `HOUYICODER_SESSIONS_DIR` | Override where session logs are stored. |
| `OPENAI_API_KEY` | The API key (when no settings source is set). |
| `DASHSCOPE_API_KEY` | The API key (DashScope endpoint). |
| `HOUYICODER_API_KEY` | The API key (product-specific). |
| `OPENAI_BASE_URL` | The provider endpoint. |
| `DASHSCOPE_BASE_URL` | The provider endpoint (DashScope). |
| `HOUYICODER_MAX_TURNS` | The per-user-turn tool-loop ceiling. |
| `HOUYICODER_BASH_FOREGROUND_BUDGET_MS` | The bash foreground budget. |
| `HOUYICODER_SANDBOX_HELPER` | Override the fence entrypoint path. |

## Settings reference

The full schema is in `settings.schema.json` beside this file. The
top-level keys are:

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `model.id` | string | built-in default | The model id to send. |
| `model.effort_level` | enum | — | A global effort fallback. |
| `model.speed_mode` | enum | Standard | The global speed preference. |
| `model.catalog` | array | shipped | The catalog the model pane lists. |
| `provider.base_url` | string | built-in default | The provider endpoint. |
| `sandbox.shell.mode` | enum | auto | Which shell runs commands. |
| `sandbox.network.mode` | enum | open | Egress posture. |
| `max_turns` | integer | — | The tool-loop ceiling. |
| `bash_foreground_budget_ms` | integer | — | The bash foreground budget. |
| `bash_max_background_tasks` | integer | — | Concurrent background tasks. |
| `auto_memory` | boolean | true | Turn-entry recall injection. |
| `auto_dream` | boolean | true | Background consolidation. |
| `auto_expire` | boolean | false | Memory decay into archive. |
| `session_retention_days` | integer | 180 | TTL prune by last-active. |
| `session_retention_count` | integer | 1000 | Count cap for the store. |
| `prune_confirm_threshold` | integer | 100 | Auto-apply threshold. |
| `auto_approve_delay_secs` | integer | 5 | Approval countdown length; 0 disables it. |
| `recap.enabled` | boolean | false | Whether an idle session may be summarized. |
| `recap.model` | string | session model | The model the recap request names. |
| `recap.idle_trigger_secs` | integer | 300 | Idle time before a recap is considered. |
| `mcpServers` | object | — | User-scope MCP servers keyed by name (project servers: `.mcp.json`). |
| `lspServers` | object | — | User-scope LSP servers keyed by name (project servers: `.lsp.json`). |
| `hooks` | object | — | Command hooks grouped by event. |
| `trusted_projects` | object | — | Canonical project paths the user has trusted (written by the trust prompt). |

## Uninstall

Remove `~/.houyicoder/` (or the directory `HOUYICODER_CONFIG_HOME` points
at) to delete all user-level state: settings, sessions, memory,
snapshots, and skill grants. The workspace's `.houyicoder/` directory
holds project-level state and is excluded from the repository's status.
