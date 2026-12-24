# Releasing

Сборка SDH — Gitea Actions, публикация и автообновление — GitHub Releases. Порядок шагов и восстановление: [поток выпуска](flows/release.md). Работоспособность конкретной установки Gitea подтверждает ручная репетиция, а не наличие YAML.

## Подключение один раз

1. `origin` — `SgonnovDmGit/solo-dev-hub` на GitHub. В Gitea нужен пустой **приватный** `solo-dev-hub` с Actions, без pull mirror или инициализации README. Доступ к push — только у доверенных авторов. Не переносить запросы из форков на host-раннеры. Защитить `dev`, `master` и `v*` от посторонней записи. Не импортировать все старые теги: они могут запустить сборки.
2. На машине владельца (Node.js 22+): `GT_HOST` — базовый HTTPS URL Gitea, `GT_USER` — владелец репозитория, `GT_TOKEN` — доступ к репозиторию и спискам раннеров. Установщик Windows требует прав администратора **репозитория**. Скрипты читают три значения из окружения или из локального `.env` при отсутствии `GT_TOKEN` в окружении. Образец без значений — `.env.example`. Ограничить доступ к `.env` текущим пользователем и проверить `git check-ignore .env`. Не переносить его на раннер. Для подключения remote из PowerShell при заданных переменных адреса и владельца:

   ```powershell
   git remote add gitea "$($env:GT_HOST.TrimEnd('/'))/$env:GT_USER/solo-dev-hub.git"
   ```

3. В Gitea, Settings → Actions → Secrets: `TAURI_SIGNING_PRIVATE_KEY` — действующий ключ обновлений SDH из резервной копии (не генерировать новый); `GH_RELEASE_TOKEN` — отдельный fine-grained GitHub token только для этого репозитория с Contents: Read and write. Не использовать токен приложения. Подпись обновлений Tauri не заменяет Authenticode или нотарификацию.
4. Windows и Mac используют [Gitea Runner](https://docs.gitea.com/runner/installation/binary/) уровня репозитория. Linux — Docker-раннер владельца. Нужна передача артефактов v4 (runner 3+ с поддержкой cache v2 и совместимый сервер). Не задавать общий изменяемый `CARGO_TARGET_DIR` для разных сборок.
5. При первичном подключении владелец отправляет актуальный `master` без тегов в пустую Gitea. Отправить проверенный `dev` в оба remote; для первого ручного запуска выбрать `dev`, где уже есть `.gitea/workflows/build.yml`. Если Gitea показывает workflow только из основной ветки, назначить `dev` основной веткой этой сборочной копии. Основная ветка GitHub не меняется.

### Раннеры

| Метка | Среда |
|---|---|
| `ubuntu-latest` | Linux x64, Docker. Тесты и сборка AppImage и `.deb` в Ubuntu 22.04. Финальная проверка в отдельном контейнере. |
| `sdh-windows` | Windows x64, PowerShell, MSVC Build Tools с C++ и Windows SDK, WebView2, Rust `x86_64-pc-windows-msvc`. |
| `sdh-macos` | macOS с Xcode, Command Line Tools, рабочим `xcrun --sdk macosx --show-sdk-path`, двумя целями Rust. Intel и ARM собираются последовательно. |

В Linux системные пакеты ставятся только в контейнер задания. Скрипт `scripts/setup-linux-ci.sh` проверяет загруженные инструменты по SHA-256. В Ubuntu 22.04 штатный Git 2.34.1 не поддерживает `worktree list --porcelain -z`, поэтому при отсутствии этой функции скрипт собирает Git из исходников. Перед Rust-тестами `setpriv` запрещает обход прав на каталог и проверяет отказ чтения каталога с правами `000`.

Тесты общего Sync также требуют `git check-attr --source` (Git 2.40+). Если штатный Git не поддерживает хотя бы одну из двух команд, установщики Linux и Intel Mac собирают Git 2.56.1 с проверкой SHA-256. На уже настроенной Intel-ВМ выполнить `bash scripts/setup-macos-runner.sh --prepare-git` между заданиями: обновится только Git в каталоге раннера, без изменения системного Git и повторной регистрации. Если экран заблокирован, тот же шаг запускается при отправке проверенного коммита в `ci/macos-git` на Gitea.

Общий раннер не может создать `/.cache` при подготовке внешних Actions до первого шага. Поэтому задания Linux используют Git с токеном задания и встроенный ArtifactService v4 Gitea. Для проверки транспорта локально — `python -B scripts/test_gitea_artifacts.py`; на сервере проверить скачивание архивов по номеру запуска.

Для Windows на доверенной машине с Git, Node.js 22+, npm, Rust и MSVC:

```powershell
& ".\scripts\setup-windows-runner.ps1"           # только проверка
& ".\scripts\setup-windows-runner.ps1" -Install  # регистрация и запуск
```

`-Install` проверяет SHA-256 Gitea Runner, регистрирует `sdh-windows:host` для приватного SDH и запускает задачу `SoloDevHub-Gitea` при входе текущего пользователя без повышения прав. Каталог: `%LOCALAPPDATA%\Programs\SoloDevHubRunner`. Файл `.runner` содержит учётные данные, не копировать его. Host-задания имеют доступ к файлам пользователя, поэтому не допускать в репозиторий недоверенные workflow. Остановить задачу: `Stop-ScheduledTask -TaskName SoloDevHub-Gitea`.

Для отдельного прогона Windows и Linux:

```powershell
node scripts/release.mjs --check-pair
node scripts/release.mjs --push-check
```

Вторая команда отправляет текущий чистый `dev` только в `ci/runner-check` на Gitea. Проверить оба задания и артефакты `windows` и `linux` для этого SHA. Пакеты проверочные: без подписи обновлений, без публикации и без `latest.json`. Это не приёмка полного релиза.

На Intel Mac войти в графический сеанс пользователя с установленным Xcode. Для изоляции предпочтительна отдельная учётная запись: `:host` даёт заданию права этого пользователя. Перед регистрацией проверить доступ к Gitea из гостя. В каталоге проекта:

```bash
bash scripts/setup-macos-runner.sh --prepare
bash scripts/setup-macos-runner.sh --install
```

`--prepare` устанавливает в `~/.sdh-gitea-runner` Node.js, rustup, Rust для Intel и ARM и Gitea Runner. Скрипт сверяет SHA-256 загруженных инструментов, компилирует и линкует пробную программу для каждой архитектуры, проверяет обе через `lipo` и запускает только Intel. Это проверка инструментов, не сборка приложения. `--install` включает подготовку; если всё уже установлено в пользовательском `PATH`, запуск без флага проверяет имеющиеся инструменты.

Для новой регистрации ввести HTTPS-адрес Gitea и **токен регистрации раннера репозитория SDH** из Settings → Actions → Runners, не `GT_TOKEN`. Не копировать `.env` на Mac. В каталоге раннера `.runner` содержит его учётные данные. Сервис `app.solodevhub.gitea-runner` работает при входе пользователя через `launchd`; после выключения ВМ нужно включить её и открыть этот сеанс. Проверить `launchctl print "gui/$UID/app.solodevhub.gitea-runner"` и статус `sdh-macos` в Gitea. При ошибке смотреть `runner.err` в каталоге раннера. Нативный запуск ARM на Intel не проверяется.

Отдельная проверка Mac из чистого `dev`: `node scripts/release.mjs --push-macos-check`. Команда отправляет текущий коммит только в `ci/macos-check` на Gitea. В артефакте `macos-check` проверить два `.dmg` (x64 и aarch64) и `build.json` с тем же SHA и `runnerCheck: true`. Проверочные образы без подписи обновлений не используются в релизе.

## Перед выпуском

1. Закрыть задачи, проверить `npm run check`, `npm test`, `node --test scripts/release-tests.mjs`, Rust-тесты. После изменений общего транспорта перед push — полный `cargo test --lib sync:: -- --include-ignored` из `src-tauri`. Linux запускает полный набор с Git, кроме генератора схемы.
2. Согласовать версии в `package.json`, `package-lock.json`, `src-tauri/Cargo.toml`, `src-tauri/Cargo.lock`, `src-tauri/tauri.conf.json`. В обоих Changelog перенести изменения в `## [X.Y.Z] — YYYY-MM-DD`; английская секция используется для релиза. Сохранить closure-коммит в `dev`.
3. Отправить `git push origin dev`, затем `git push gitea dev`. В Gitea проверить результаты всех заданий **этого SHA**. Перед первым выпуском и после изменений сборки запустить **SDH builds → Run workflow → dev**. Проверить `verified-release`: 13 файлов, 9 ключей в `latest.json`, отсутствие нового GitHub Release. Проверить запуск установщиков на целевых машинах. Установленный `.deb` обновляется вручную через `dpkg -i`; автоматическое обновление Linux — у AppImage.
4. Из чистого `dev` выполнить проверку без записи:

   ```powershell
   & ".\scripts\release.ps1" -Check
   ```

   `online` подтверждает связь, но не исправность сборки; занятый раннер ставит работу в очередь. Отсутствие метки или выключенная ВМ останавливает выпуск до merge.
5. **Только владелец** после приёмки:

   ```powershell
   & ".\scripts\release.ps1" -Version X.Y.Z -Description "<короткое описание>"
   ```

   Доставка тега ещё не релиз. Проверить завершение `assemble` в Gitea, публичный GitHub Release и обновление предыдущей установки через «О программе». При отказе второго remote повторить ту же команду из того же клона. Если тег уже на обоих серверах, повтор скрипта не запускает новую сборку: смотреть существующий запуск в Gitea. Не удалять теги и не перезаписывать опубликованные файлы.

## Ключи подписи

### Генерация (уже сделана для 0.15.0 — повторять не нужно)

```bash
mkdir -p .tauri
npm run tauri signer generate -- -w .tauri/signing-key.pem
```

Выхлоп:
- `.tauri/signing-key.pem` — **приватный**, зашифрован паролем. В `.gitignore`. **НИКОГДА не коммитить.**
- `.tauri/signing-key.pem.pub` — **публичный**. Его base64-блок копируется в `tauri.conf.json → plugins.updater.pubkey`.

### Backup policy (критично)

Потеря приватника = installed users застряли на последней подписанной версии. Восстановление невозможно без manual reinstall.

**Обязательно:**
1. Сохранить содержимое `.pem` + пароль в password manager (1Password / KeePass / Bitwarden).
2. Дополнительно скопировать `.pem` на отдельный физический носитель (external SSD / флешка), пароль записать отдельно.

### Ротация ключа (когда понадобится — например, при компрометации или переходе на v2.0.0)

**Если старый приватник жив:**
1. Сгенерировать новую пару ключей.
2. В `tauri.conf.json` поменять `pubkey` на **новый**.
3. В Gitea Actions оставить **старый** `TAURI_SIGNING_PRIVATE_KEY`. До переходного выпуска отдельно подготовить проверку подписи по старому публичному ключу: штатный сборщик сверяет подпись с ключом из текущего `tauri.conf.json` и при их несовпадении остановится.
4. Выпустить release `vX.Y.Z` — installed users доверяют старому ключу → примут update (в его `tauri.conf.json` уже новый pubkey).
5. Следующий release — секрет `TAURI_SIGNING_PRIVATE_KEY` меняем на **новый** приватник; цепочка доверия переехала.

**Если старый приватник потерян:**
- Installed users на старой версии застряли. Единственный путь вперёд — ручная переустановка `.exe` (скачать новый installer с GitHub Releases). Документировать в Changelog → Migration notes.
