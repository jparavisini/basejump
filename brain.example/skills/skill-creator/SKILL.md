---
name: skill-creator
description: Collaboratively draft and save a new reusable Markdown skill into ~/brain/skills/<name>/SKILL.md with user review before writing.
---
# Skill Creator

When the user asks to save a workflow as a reusable skill:
1. Propose a short kebab-case skill name (e.g. `inbox-triage`), a 1-line `description`, and concise numbered steps grounded in what actually worked.
2. Show the proposed skill outline to the user via `ask(...)` and wait for approval or edits before writing anything.
3. Once approved, write `skills/<name>/SKILL.md` with YAML frontmatter (`name`, `description`) using `write_memory`, and confirm via `done(...)`.
4. Never embed secrets, passwords, or private tokens in a skill file.
