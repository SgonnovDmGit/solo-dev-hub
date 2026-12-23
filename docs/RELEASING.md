# Releasing

Сборка SDH — Gitea Actions, публикация и автообновление — GitHub Releases. Порядок шагов и восстановление: [поток выпуска](flows/release.md). Работоспособность конкретной установки Gitea подтверждает ручная репетиция, а не наличие YAML.

## Подключение один раз

1. `origin` — `SgonnovDmGit/solo-dev-hub` на GitHub. В Gitea нужен пустой **приватный** `solo-dev-hub` с Actions, без pull mirror или инициализации README. Доступ к push — только у доверенных авторов. Не переносить запросы из форков на host-раннеры. Защитить `dev`, `master` и `v*` от посторонней записи. Не импортировать все старые теги: они могут запустить сборки.
2. В окружении PowerShell владельца: `GT_HOST` — базовый HTTPS URL Gitea, `GT_USER` — владелец репозитория. `GT_TOKEN` с доступом к чтению списка раннеров передавать из хранилища секретов только на время проверки/выпуска. Не сохранять токен в URL, `.env`, профиле или истории команд. Git для обоих remote использует системное хранилище учётных данных. Для существующего клона:

   ```powershell
   git remote add gitea "$($env:GT_HOST.TrimEnd('/'))/$env:GT_USER/solo-dev-hub.git"
   git ls-remote gitea
   ```

3. В Gitea, Settings → Actions → Secrets: `TAURI_SIGNING_PRIVATE_KEY` — действующий ключ обновлений SDH из резервной копии (не генерировать новый); `GH_RELEASE_TOKEN` — отдельный fine-grained GitHub token только для этого репозитория с Contents: Read and write. Не использовать токен приложения. Подпись обновлений Tauri не заменяет Authenticode или нотарификацию.
4. Зарегистрировать на уровне репозитория три [Gitea Runner](https://docs.gitea.com/runner/installation/binary/) с уникальными метками ниже. Нужна передача артефактов v4 между заданиями (runner 3+ с поддержкой cache v2 и совместимый сервер). У всех — Git, Node.js 22 LTS, npm, стабильный Rust, доступ к Gitea, GitHub, npm, crates.io и загрузкам Tauri. Кеши Cargo/npm держать в домашней папке выделенного пользователя, не в общей рабочей директории. Не задавать общий изменяемый `CARGO_TARGET_DIR` для разных сборок.
5. При первичном подключении владелец отправляет актуальный `master` без тегов в пустую Gitea. Отправить проверенный `dev` в оба remote; для первого ручного запуска выбрать `dev`, где уже есть `.gitea/workflows/build.yml`. Если Gitea показывает workflow только из основной ветки, назначить `dev` основной веткой этой сборочной копии. Основная ветка GitHub не меняется.

### Раннеры

| Метка | Среда |
|---|---|
| `sdh-linux` | x86_64 Ubuntu 22.04, системные зависимости ниже, `gh` с поддержкой release assets и их digest. Собирает AppImage и `.deb`, выполняет полный набор тестов и финальную проверку. |
| `sdh-windows` | Windows x64, PowerShell, MSVC Build Tools с C++ и Windows SDK, WebView2, Rust `x86_64-pc-windows-msvc`. |
| `sdh-macos` | macOS с Xcode, Command Line Tools, рабочим `xcrun --sdk macosx --show-sdk-path`, двумя целями Rust. Intel и ARM собираются последовательно. |

На выделенной машине или в подготовленном образе Linux установить `build-essential curl wget file libssl-dev libxdo-dev libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf libdbus-1-dev pkg-config`. Для Windows и Linux запустить `gitea-runner register` от выделенного пользователя, выбрать URL сервера и токен регистрации из Settings → Actions → Runners, указать `<метка>:host` для подготовленной машины. Запустить `gitea-runner daemon` как службу с тем же рабочим каталогом. У контейнерного раннера метка указывает на готовый образ с перечисленными инструментами.

На Mac войти под отдельным пользователем, установить Gitea Runner и инструменты из таблицы, затем выполнить:

```bash
rustup target add x86_64-apple-darwin aarch64-apple-darwin
bash scripts/setup-macos-runner.sh
```

Регистрация интерактивная. Сервис `launchd` запускается при входе этого пользователя, а не при выключенной ВМ. Не использовать личную связку ключей. Проверить доступ к Gitea из гостя и свободное место в нём. Нативный запуск ARM на Intel не проверяется.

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
