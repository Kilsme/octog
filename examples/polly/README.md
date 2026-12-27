# examples/polly

A trimmed copy of upstream `omnigent-ai/omnigent` `examples/polly` at commit
`176d324ae36dfc3528a06120aefcf5c8c536b19e`, adapted for octog (Phase 23, P23-B B-01).

Upstream: https://github.com/omnigent-ai/omnigent/tree/176d324ae36dfc3528a06120aefcf5c8c536b19e/examples/polly

octog supports only `claude_code` and `codex` as coding workers. This copy keeps
`agents/claude_code/config.yaml` and `agents/codex/config.yaml`, removes the other five worker
directories, and updates the root prompt and three skills to route only between those two
workers.

## Changes against upstream

| Surface | Change |
| --- | --- | --- |
| Worker roster | Removed `agy`, `cursor`, `hermes`, `opencode`, and `pi` from `agents/`, `tools.agents`, the prompt, and the skills |
| `executor.config.yolo`, `executor.config.permission_mode` | Removed from the two remaining workers |
| `os_env.type`, `os_env.sandbox` (every depth) | Removed; `os_env` keeps only `cwd` |
| `terminals` (whole block) | Removed |
| `guardrails.policies.*.type`, `guardrails.policies.*.function.path` | Removed; `function.arguments` becomes `arguments` |
| `guardrails.policies.headless_subagent_purpose_guard` | Renamed to the octog named policy `purpose_guard`; same `allowed_purposes` |
| Root `spawn` comment | Reworded: `config_path` custom sub-agents are rejected by octog |
| Skills and root prompt | Updated to reference only `claude_code` and `codex` |

## What this is not

This copy proves only that the **declarations** compile (F1). It does not prove that polly runs on
octog; the end-to-end run (T1–T8) is P23-D.
