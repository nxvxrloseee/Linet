# Linet

Связь Android-смартфона и Linux-компьютера в духе экосистемы Apple. Как устроено — в
[docs/DESIGN.md](docs/DESIGN.md).

- файлы в обе стороны, с проверкой SHA-256 и докачкой после обрыва;
- уведомления телефона на компьютере: кнопки, ответ, смахивание; фильтр по приложениям;
- общий буфер обмена: текст и картинки;
- Handoff: страница из браузера на телефон и обратно;
- экран телефона на компьютере (`scrcpy`) и экран компьютера на телефоне (`wayvnc`, в Hyprland — также режим второго монитора);
- прозрачный роуминг между домашним Wi-Fi и Tailscale / WireGuard без повторного сопряжения (включая работу «паузами» через шторку VPN на Android без расхода батареи вне сети и автоматический возврат на локальную сеть дома);
- опциональная автоблокировка (`--autolock`), заряд телефона в трее и JSON-поток состояния для любых панелей, обновление приложения по сети.

## Совместимость и обновление

Для соединения Linet требуется TLS 1.3 с гибридным обменом ключами X25519MLKEM768.
Обновите и телефон, и Linux-демон. Если обновляете по сети, передайте новый APK
через ещё работающую старую пару **до** перезапуска демона с новой версией.
До обновления второй стороны связь прервётся. Сохранённые сопряжения остаются
действительными. Для нового сопряжения создайте QR-код заново.

При подключении Android показывает группу обмена ключами под статусом связи.
Подписи сертификатов остаются Ed25519. Отдельные каналы VNC и scrcpy не изменились.

## Состав

| Путь | Что это |
|---|---|
| `crates/linet-core` | Протокол, криптография, транспорт. Общий для Linux и Android |
| `crates/linetd` | Демон на Linux, D-Bus API `org.linet.Daemon` |
| `crates/linetctl` | CLI; `linet-nmh` — host для браузерного расширения |
| `crates/linet-ffi` | Обёртка ядра для Android (uniffi) |
| `crates/linet-sim` | Симулятор телефона для проверок |
| `android/` | Android-приложение (Kotlin, Compose) |
| `extension/` | Расширение для Firefox/Chromium |

## Linux

Для сборки AWS-LC нужны компилятор C и CMake.

Зависимости по используемым функциям: `wl-clipboard` (буфер Wayland), `fuzzel`/`rofi`/`wofi`/`zenity`/`kdialog` (диалоги ввода и выбора файлов), `scrcpy` + `android-tools` (экран телефона), `wayvnc` + `openssl` (экран компьютера).

```sh
python3 scripts/install-user.py
```

Единый путь программ — `~/.local/bin`. Установщик обновляет пользовательский unit `linetd.service` (`WantedBy=graphical-session.target`), ярлыки, сценарий Nautilus и манифесты native messaging; старые пути в `~/.cargo/bin/linet*` становятся ссылками. Трей (`StatusNotifierItem`) и уведомления восстанавливаются при перезапуске панели/оболочки без перезапуска демона. Данные и сопряжения не сбрасываются. Логи: `journalctl --user -u linetd -f`.

Состояние блокировки определяется через `org.freedesktop.login1` (`/org/freedesktop/login1/session/auto`) и типовые Wayland-локеры (`hyprlock`, `swaylock`, `waylock`, `gtklock`), либо переопределяется переменными `LINET_LOCK_STATUS_CMD` и `LINET_LOCK_CMD` в drop-in сервиса. Интеграция с оболочкой Ryoku (виджет QS Bar, drop-in и правила окон) вынесена в отдельный репозиторий `linet-ryoku`. Правила firewall установщиком не меняются: локальной связи нужны UDP 47321, UDP 5353 (mDNS), TCP 5910 (VNC).

```sh
linetctl pair                 # QR-код для телефона, затем «Сопрячь» в уведомлении
linetctl devices              # устройства и заряд
linetctl send файл…           # на телефон; --pick — выбрать в окне
linetctl screen [--pick-app]  # экран телефона или приложение с него
linetctl open <url>           # открыть страницу на телефоне
linetctl update-phone         # обновить приложение на телефоне
linetctl stats                # подключения, трафик, память, разряд телефона
linetctl lock-status          # состояние и возможности адаптера блокировки (JSON)
linetctl watch                # поток событий состояния/батареи/передач (NDJSON)
```

## Телефон

Сборка: CMake, Android SDK + NDK, `cargo-ndk`, rustup с `aarch64-linux-android`, JDK 17.

```sh
scripts/build-android-lib.sh
cd android && JAVA_HOME=/usr/lib/jvm/java-17-openjdk ./gradlew assembleRelease
```

Первая установка — по USB (`adb install`), дальше `linetctl update-phone`. Один раз по USB:

```sh
adb shell pm grant org.linet android.permission.WRITE_SECURE_SETTINGS   # экран телефона по Wi-Fi
```

На Xiaomi: в приложении «Снять ограничение» (батарея), «Автозапуск», «Контроль активности → Нет ограничений», закрепить Linet в недавних. Для экрана компьютера нужен AVNC.

### Работа вне дома (Tailscale / WireGuard)

Достаточно включить системный `tailscaled` (или `wg`) на компьютере и официальное приложение Tailscale / WireGuard на телефоне. При любом локальном подключении ноутбук автоматически передаёт телефону свои адреса `tailscale*`/`wg*` (и рассылает `PeerAddrs`, если Tailscale запущен уже во время сеанса). Вне Wi-Fi при выключенном VPN телефон полностью паркуется без фоновых таймеров; при включении плитки Tailscale в шторке Android — подключается за 1–2 с и позволяет в том числе открывать экран компьютера через AVNC (`wayvnc` привязывается к адресу ноутбука на `tailscale0`). Если Tailscale был поднят впервые уже вдали от дома, адрес `100.x.y.z` или имя MagicDNS можно один раз указать вручную в карточке устройства («Указать адрес (Tailscale / IP)»).

#### StealthSurf в режиме root-прокси

В карточке ноутбука включите «Tailscale через root-прокси» и разрешите Linet root в KernelSU/Magisk.
Режим выключен по умолчанию. Root используется только для установки firewall-защиты; соединение,
проверка сертификата ноутбука и передача файлов выполняются с обычными правами приложения.
Защита запрещает прямой выход Linet в `100.64.0.0/10` через физические интерфейсы, разрешая loopback
для TPROXY и туннели `tun*`, `tailscale*`, `wg*`. Если установка защиты не удалась, режим не включается.
Правило остаётся после выключения режима до перезагрузки; при восстановлении режима проверяется заново.
Внешний root-прокси разрешает только Tailscale CGNAT-адреса, другие VPN-адреса требуют системного VPN.
В этом режиме QUIC keepalive отправляется каждые 15 секунд для сохранения UDP-ассоциации прокси;
мёртвый сеанс закрывается через 45 секунд без ответа. Это увеличивает фоновую активность по сравнению
с обычным режимом. Linet не определяет автоматически состояние StealthSurf: при его остановке соединение пропадёт,
но правило блокирует отправку Tailscale-пакетов напрямую в сеть оператора.

Подпись APK: ключ в `~/.config/linet/` (`signing.properties` + `.jks`) — держать в бэкапе.

## Браузер

```sh
scripts/install-browser-host.sh     # регистрирует linet-nmh
scripts/sign-firefox.sh             # подпись unlisted, ключи AMO в ~/.config/linet/amo.env
```

Firefox: `about:addons` → «Установить дополнение из файла» → `dist/firefox/*.xpi`.
Chromium: `chrome://extensions` → режим разработчика → «Загрузить распакованное» → `extension/`.

## Проверка

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
python3 scripts/test-install.py
(cd android && JAVA_HOME=/usr/lib/jvm/java-17-openjdk ./gradlew testDebugUnitTest)
```

Полная сквозная проверка без телефона:

```sh
LINET_E2E_SKIP_VNC=1 bash scripts/e2e.sh
```
