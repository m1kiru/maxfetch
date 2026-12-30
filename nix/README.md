# Обновление пакета после релиза

После публикации Linux-архива на GitHub выполните из корня `maxfetch`:

```sh
./nix/update.sh
nix flake check
nix run . -- --version
git diff -- nix/release.json
```

Скрипт использует `gh` и `nix`, читает версию и SHA-256 последнего стабильного
релиза с GitHub. После проверки зафиксируйте `nix/release.json` в Git. Ветка
по умолчанию должна содержать обновлённый файл, чтобы пользователям NixOS
достаточно было обновить вход `maxfetch` в `flake.lock`.
