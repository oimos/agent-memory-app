# Claude Code integration templates

| File | Purpose | How it is installed |
|---|---|---|
| `hooks.settings.template.json` | Hook entries written by `ccmem hooks install` (generated from its `--dry-run` output). `__CCMEM_BIN__` / `__CCMEM_HOME__` are placeholders. | Prefer `ccmem hooks install --scope project --dry-run`, review the diff, then run without `--dry-run`. Only CCMEM-owned entries are added/removed; other hooks are preserved. |
| `skills/recall/SKILL.md` | Opt-in project-local `/recall` skill. | Copy manually into `<enrolled project>/.claude/skills/recall/`. Not installed by any ccmem command. |

Hook behaviour: fail-open (exit 0, bounded time), no model or network calls, no output for
unenrolled projects; SessionStart may add a small bounded context block. Hook event names and the
settings layout follow the Claude Code hooks documentation; they were tested only against
synthetic settings files, not a live Claude Code session (see docs/ACCEPTANCE.md, NOT RUN items).
