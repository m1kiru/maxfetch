# Quality policy implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** сохранить запасные варианты после отказа lossless и выполнять выбранную политику для каждого трека.

**Architecture:** `Pipeline` сортирует ответы и определяет момент перехода. CLI и TUI подтверждают переход и показывают результат. Журнал пополняется в транзакции регистрации файла.

**Tech Stack:** Rust, Serde, Tokio, Ratatui, SQLite. Новых зависимостей нет.

**Spec:** `docs/superpowers/specs/2026-12-22-quality-policy-design.md`

## Global Constraints

Только GitHub Actions: commit, push `origin feature/core`, `gh run list`, `gh run view`. Локально Cargo не запускать. Старые конфигурации используют `best`.

## Review Focus

- Источник не отвечает: остальные результаты сохраняются.
- Отбракованный FLAC и рабочий MP3: один успех, причина записана.
- Только lossy: строгий режим не начинает передачу.
- Несколько lossy: один вопрос, по умолчанию отказ.
- Закрытие запроса или смена задания не означает согласия.

### Task 1: Политика от сбора кандидатов до результата

**Files:** `src/{config,quality,pipeline,dedup,cli}.rs`, `src/tui/{worker,mod,views/settings}.rs`, `README.md`.

**Interfaces:** `download.quality_policy`: `best`, `lossless_only`, `ask`. `DownloadResult` разделяет путь, историю отказов и причину выбора lossy. Подтверждение относится к одному вызову загрузки.

- [x] Закрепить в `tests/{pipeline_diagnostics,quality_ranking,soundcloud_original}.rs` запасной MP3 и строгий фильтр. Проверить RED в CI.
- [x] Ограничить ожидание каждого источника, отсортировать все варианты, проверить политику перед скачиванием и зарегистрировать причину. Проверить отказы и подтверждение на аудиофайлах из `tests/fixtures/probe`.
- [x] Подключить интерактивное подтверждение в CLI и TUI, настройку в TUI и отчёт о результате. Проверить нажатия и отсутствие запроса в машинном режиме. Описать режимы в README.
- [ ] Проверить `git diff --check`, отправить в CI и проверить fmt, build, test и clippy для последнего коммита.
