# Contributing

## Pull request requirements

Every pull request must satisfy all of the following before review:

1. **Scoped diff**: One issue or feature per PR. Keep changes minimal and directly tied to the goal.
2. **Pre-commit hooks pass**: Run `pre-commit run --all-files` (see `.pre-commit-config.yaml`).
3. **Core tests pass**: Run `cargo test --locked` in `core/`.
4. **Build succeeds**: Run `./gradlew :app:assembleDebug` when changing `app/` or JNI bindings.
5. **AI disclosure filled**: Include the AI Disclosure section in the PR description (see below).

## AI-assisted contributions

AI-assisted PRs are accepted only from capable frontier models with human review of every line.
Please, do not generate PRs with small models. They produce a lot of low-quality code and many bugs.

Include this section in every PR description:

```markdown
## AI Disclosure
- AI Tool(s): <!-- Claude Code, Codex, Antigravity -->
- Model(s): <!-- Opus-<version>, Astra-<version>, Gemini-<version> -->
- Level/Effort(s): <!-- Medium, High, Max -->
```

- State exact model names and effort levels used. Ignore if no AI was used.
- Verify every generated line yourself: confirm the change compiles, tests pass, and no dead code, unused abstractions, or unrequested edits remain.

## Reporting issues

Include reproduction steps, expected vs. actual behavior, Android version, head unit / car model, and relevant logs.
