# AGENTS.md

## Проверки

- Все cargo-команды (test, build, clippy, fmt, check) выполняются ТОЛЬКО через GitHub CI (GitHub Actions). Локально cargo не запускать — нагрузка на ПК пользователя.
- Процесс верификации: commit -> push origin feature/core -> проверка статуса CI через `gh run list` / `gh run view`.
