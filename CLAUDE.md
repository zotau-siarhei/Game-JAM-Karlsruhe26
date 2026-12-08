# Space Guard

Игра для Game Jam Karlsruhe 2026: аркадный 3D-шутер с видом сверху, луноход на холмистой
планете с разрушаемым ландшафтом. Rust, Bevy 0.20.1.

## Где что лежит

- `docs/requirements.md` — исходные требования к игре и порядок приоритетов.
- `openspec/config.yaml` — контекст проекта и правила для артефактов OpenSpec.
- `openspec/specs/` — принятые спецификации.
- `openspec/changes/` — изменения в работе: `proposal.md`, `design.md`, `tasks.md` и дельты спецификаций.
- `assets/voice/`, `assets/sfx/`, `assets/music/` — реплики, звуки и музыка: список JSON и mp3 рядом.
  Формат и соглашение о вариантах — в `assets/voice/README.md`.
- Забег — `src/run.rs`: состояния `GameState::{Loading, Menu, Playing, Paused, GameOver}`, игра открывается
  загрузкой (`src/loading.rs`), потом меню, рестарт по Enter. Пока идёт загрузка, ничего не звучит и мир скрыт
  чёрным занавесом (`src/fade.rs`); звуки списков она ждёт через `loading::Preload`. Начало забега, рестарт
  и выход в меню — только через `RunWorld::start_run` / `open_menu`: они идут через затемнение, мир
  перестраивается под занавесом. Новый экран — корень с `fade::Appear`, чтобы проявлялся плавно. Сущность, которая живёт один забег, получает компонент `RunScoped`.
- Перестройка мира — сообщение `WorldRebuilt { seed }` из `src/run.rs`. Его шлёт `RunWorld::reset`
  при начале забега, рестарте и выходе в меню, а при запуске игры — `run`: рельеф уже новый,
  сущности с `RunScoped` удалены, луноход на старте. Всё, что хранит состояние мира или забега
  (ресурс с картой, списком сущностей, таймером, счётчиком; компонент, оставшийся на луноходе),
  сбрасывается по нему системой в `GameSet::Reset`. `RunStarted` (без полей) приходит следом
  только в начале забега: на него подписывай лишь то, чего не должно быть в меню (приветствие штаба).
- Порядок кадра — наборы `GameSet` из `src/frame.rs`. Каждая система в `Update` стоит в одном из
  них: `.in_set(GameSet::…)`. Наборы идут цепочкой, между ними применяются команды:
  - `Screens` — экраны и переходы забега (`run.rs`); `Reset` — сброс по `WorldRebuilt`. Работают всегда.
  - `Input` — ввод игрока: езда, выбор оружия, спуск. `Simulation` — игровая логика: враги, волны,
    снаряды, таймеры. `Damage` — взрывы и попадания превращаются в `Damage`, кратеры и
    `TerrainChanged`. `ApplyDamage` — одна система `combat::apply_damage`, сюда ничего не ставить.
    `Death` — читатели `Died`. `Cleanup` — удаление погибших и отставших. Эти шесть наборов
    работают только в `GameState::Playing`: своего `run_if(in_state(Playing))` системе не нужно.
  - `Streaming` — подгрузка мира по `VisibleChunks` после `terrain::stream_chunks`.
    `Presentation` — камера, интерфейс, эффекты, звук. Работают всегда: в меню, на паузе
    и на экране конца забега. Что показывается только в забеге, само проверяет `State<GameState>`.
  - `SimulationShared` (после `Simulation`) — то, что в сетевой игре нужно и клиенту: выталкивание машин,
    полёт снарядов без взрыва, оседание домов, лава, клиентские системы «по ключу от хоста». `Simulation`,
    `ApplyDamage`, `Death`, `Cleanup` идут только при `netplay::authority` (одиночная игра и хост); в `Damage`
    урон и разрушение стоят под `authority` сами, кратеры — у всех (раздел «Сетевая игра»).
  - Пауза останавливает `Time<Virtual>`: `Res<Time>` в `Update` на паузе даёт нулевой шаг.
    По реальному времени (`Time<Real>`) считай только то, что должно идти и на паузе.
  - Сообщение игрового мира (взрыв, урон, выстрел, появление врага) регистрируй через
    `app.add_run_message::<T>()` из `frame::RunMessages`: непрочитанные сообщения стираются при
    перестройке мира. Сообщения звука и экранов — обычным `add_message`.
- Фокус — ресурс `Focus` из `src/camera.rs`: точка, за которой идут камера и подгрузка мира.
  В забеге это луноход, в меню — точка, летящая над планетой; луноход в меню спрятан и стоит на
  старте. Подгрузка мира читает `Focus` или `VisibleChunks`, а не луноход.
- Урон — только сообщением `Damage { target, amount, source_team, by }` из `src/combat.rs`; здоровье
  напрямую не менять. `by` — игрок, чей луноход выстрелил (`None` — не игрок): его несут выстрелы, снаряды
  и `Explosion` оружия игрока, по нему счёт игроков (`src/player_stats.rs`, таблица на экране конца забега —
  `src/stats_table.rs`, живые портреты врагов — `src/portraits.rs`). Новое оружие игрока передаёт `by`
  стрелка до своего `Damage`. Гибель приходит сообщением `Died { entity, position, killer, by }`: место гибели,
  команда и игрок, чьё попадание добило. Читатель, которому нужны компоненты погибшего, стоит в `GameSet::Death`;
  удаляй погибшую сущность в `GameSet::Cleanup`, как враги, чтобы её застали все читатели.
  Читателю в `GameSet::Presentation` доступны только поля сообщения. Время забега — ресурс `SurvivalTime`.
- Кратер роет взрыв у земли: в воздухе он мельче, от 0,85 радиуса над землёй рельеф цел (`craters::dig_share`).
  Взрыв, который должен оставить кратер, ставь на землю (`terrain.height_at`).
- Рельеф меняй и сразу после этого шли `TerrainChanged { center, radius }` из `src/subsidence.rs`:
  так делает `craters::dig_craters`. Читатель, которому нужен рельеф этого кадра, стоит в
  `GameSet::Damage` с `.after(craters::dig_craters)`.
  Исключение — колеи (`src/tracks.rs`): машины проминают рельеф на сантиметры без `TerrainChanged`
  (его читатели рассчитаны на кратеры), трава узнаёт о колее из `GroundPressed`, меши участков
  пересобираются пачкой. Следы и колеи живут до конца забега.
- Случайность игровой логики — ресурс `GameRng` из `src/rng.rs` (`below`, `range`): засевается сидом
  мира при каждом `WorldRebuilt`. `Dice` из `src/sound_list.rs` — только для звука, штаба
  и комикс-надписей.
- Всё, что ездит по рельефу, кроме лунохода, получает `GroundVehicle` из `src/vehicle.rs`: управление
  пишет скорость и курс, посадку и наклон делает общая система. Шагающей машине (боссу) добавь
  `LegStance`: высота и наклон — по ступням, иначе воронка под центром её зарывает. Враги — `src/enemy.rs`.
- Геймпад — `src/gamepad.rs`: кнопки нажимают виртуальные клавиши в `ButtonInput` (в забеге
  R2 — левая кнопка мыши, крест — пробел), поэтому новой команде с клавиатуры достаточно добавить
  строку в `virtual_for`; аналоговое — ресурс `PadInput`, устройство — `InputDevice`, подсказка
  экрана для обоих устройств — компонент `DeviceHint`. На macOS ввод геймпада идёт через
  GameController (`src/gamepad/macos.rs`): gilrs там кнопок DualShock 4 не получает; на Android —
  фильтр очереди ввода (`src/gamepad/android.rs`, патч android-activity при сборке:
  `android/patch_android_activity.py`); на Linux и Windows — gilrs самого Bevy.
- Касания — `src/touch.rs` (схема экрана: https://claude.ai/artifact/GctBfPbonNnJSF1BT2s9kg): устройство
  `InputDevice::Touch`, `device.stick()` — геймпад или касания. Левый большой палец — плавающий стик езды
  (центр едет за пальцем дальше 1,6 радиуса, не уходя с экрана; сенсор A059 то и дело сбрасывает касания, поэтому
  новый палец 0,4 с после обрыва берёт прежний центр, а наклон держится 0,2–0,4 с; запись касаний — `adb shell getevent -lt`),
  правый — стик прицела (оттяжка за мёртвую зону стреляет, у мортиры длина оттяжки — дальность), короткое
  касание справа — выстрел по ближайшему видимому врагу. Касание пишет в `PadInput` и нажимает виртуальные
  клавиши, как геймпад; узел интерфейса с компонентом `touch::TapAction` (`Key`, `Mouse`, `Step`) — кнопка
  для пальца. Вне забега короткое касание — ресурс `TouchTap`, свайп — `TouchSwipe`; строку меню под
  пальцем ищет `touch::nearest_row`. Размеры — в dp (`touch::layout`, `touch::dp_to_ui`), отступы выреза —
  `platform::safe_area`. На компьютере — `cargo run -- --touch`: левая кнопка мыши изображает палец.
  Android «назад» — Esc (фильтр очереди ввода).
- Вибрация и световая панель — `src/haptics.rs`: событие толкает микшер `ResMut<Rumble>`
  (`kick(сильный, слабый)`), отправку в геймпад делает бэкенд. На macOS это CoreHaptics через
  GameController (`src/haptics/macos.rs`), и только обычный `CHHapticPatternPlayer`: продвинутый
  у геймпадов PlayStation не работает. На Linux и Windows — `GamepadRumbleRequest` через gilrs
  (`src/haptics/bevy_rumble.rs`), на Linux световая панель — `/sys/class/leds`
  (`src/haptics/linux_light.rs`; без правила udev писать туда может только root).
- Тропинки посёлков — `src/paths.rs`: сеть соседей между домами (ребро, если нет третьего дома ближе к обоим),
  маршруты A* по сетке 1 м в обход домов, заборов (`props::front_fence`) и путей. Земля красится в цвета
  вершин при появлении участка, трава, деревья и камни на тропинке не появляются (`VillagePaths::at`).
  Спокойные жители гуляют по ним (`VillagePaths::stroll`). Снимки сверху — проверка `paths`.
- Онлайн-вариант игры (с 0.5.0 в `main`, прежде ветка `uplink`). Главное меню начинается с режимов «Одиночная игра» (прежний забег) и
  «Мультиплеер». Мультиплеер требует входа через Google (`src/google_auth.rs`, ресурс `SignIn`, действия —
  сообщение `AuthRequest`): вход по коду устройства (OAuth device flow), игра копирует код и открывает
  `google.com/device`, поток входа сам опрашивает Google. Идентификатор игрока — `sub` из `id_token`; вход, имя,
  почта и токен обновления — `account.json` рядом с настройками (в автокопию Android не входит). Клиент Google
  типа «TVs and Limited Input devices»: `SPACE_GUARD_GOOGLE_CLIENT_ID` и `SPACE_GUARD_GOOGLE_CLIENT_SECRET`.
  **Для отладки входа на любом компьютере** — файл `google-auth.txt` в корне основной копии (в `.gitignore`, в
  репозиторий не класть): две строки `export SPACE_GUARD_GOOGLE_CLIENT_ID='…'` и
  `export SPACE_GUARD_GOOGLE_CLIENT_SECRET='…'`. На новом компьютере файл создать заново: значения — у владельца
  проекта или в Google Cloud Console (Google Auth Platform → Clients). Игра на компьютере находит файл сама: ищет
  от `CARGO_MANIFEST_DIR` и текущего каталога вверх, поэтому worktree в `.worktrees/` видит файл основной копии;
  откуда взят клиент — строка «Вход Google: клиент из …» в логе. Переменные окружения при запуске важнее файла.
  Сборкам для телефона значения вшиваются при сборке: перед `scripts/build-android.sh` или `build-ios.sh` —
  `source google-auth.txt`. Без клиента экран мультиплеера пишет «не настроено». Ход входа — строки
  «Вход Google: …» в логе. Снимок экрана — `SPACE_GUARD_MENU=online`. Свежий `id_token` для сервера —
  `google_auth::fresh_id_token()` (блокирует: звать из сетевого потока); при открытии «Мультиплеера» вход
  проверяется в фоне. На Linux браузер открывается с токеном активации Wayland от окна игры
  (`XDG_ACTIVATION_TOKEN`), но на KDE `xdg-open` идёт через `kde-open`, который токен теряет: уже открытый
  Chromium получает вкладку на своём рабочем столе и лишь мигает на панели (проверено 28.11). Код можно
  ввести на google.com/device с любого устройства, хоть с телефона. Возможная правка — открывать через
  `gio open`: он передаёт окружение браузеру как есть (не проверено). Сервер — пакет `server/` (свой `Cargo.toml` и
  `target/`): проверка `id_token` по ключам Google — `server/src/google_id.rs`; вход этого компьютера
  проверяется так же, как его проверит служба комнат: `cd server && cargo run -- check-account`. Войти
  заново, не трогая свой вход, — запуск с `XDG_DATA_HOME=<пустая папка>`.
- Сервер (`server/`, изменение `room-server`): один процесс — служба комнат (узел iroh, ALPN
  `space-guard/rooms/1`, UDP 7447) и ретранслятор `iroh-relay` (TCP 443, UDP 7842). Протокол — `src/net/protocol.rs`
  (сервер подключает его через `#[path]`), логика комнат без сети — `server/src/rooms.rs` (тесты со временем
  снаружи), сеть — `service.rs`, ретранслятор — `relay.rs`, сертификаты — `certs.rs`. Игрок — `sub` Google,
  проверка `id_token` — `google_id.rs`; ретранслятор пускает только вошедших. Каталог данных — `/var/lib/space-guard`:
  `service.key` (ключ службы, её `EndpointId` будет зашит в игру), `relay.pem`/`relay.key`/`root.pem`,
  `google-clients.txt`. Свой корень (`cargo run -- make-root ПАПКА`) хранить вне сервера и вне репозитория,
  сертификат на IP — `issue-cert IP --root ПАПКА --data ПАПКА`. Локально: `cargo run -- run --data /tmp/sg --service
  127.0.0.1:17447 --https 127.0.0.1:18443 --quic 127.0.0.1:17842` (клиент Google берётся из `google-auth.txt`), затем
  `cargo run -- probe <EndpointId> 127.0.0.1:17447` — вход этого компьютера у службы и новая комната. Боевой сервер —
  VPS 194.154.24.5 в Docker (порты снаружи — 5051/tcp ретранслятор, 5052/udp служба, 5053/udp QUIC ретранслятора: их
  владелец открыл у хостинга, 443 там занят): образ и настройки — `server/docker/` (`Dockerfile`, `compose.yaml`, `.env.example` с
  портами), выкладка — `scripts/deploy-docker.sh
  release|data|rollback|up|env|status|backup` с компьютера владельца: собирает образ из чистой копии коммита, шлёт по SSH
  (пароль один раз на запуск), не поднявшийся образ откатывает. На VPS его команды выполняет `server/docker/release.sh`
  (кладётся в папку сервера при каждом `release`). Оба скрипта в `.gitignore` (адрес и порт SSH, устройство VPS) и живут
  только в основной копии; `release.sh` есть и на VPS в папке сервера. Потеряны — написать заново: `deploy-docker.sh` только
  собирает образ и зовёт `release.sh` по SSH (`docker save | gzip` в `release.sh load`, затем `release.sh deploy ОБРАЗ`). Ключи VPS —
  вне репозитория: `~/.config/space-guard/root` (корень) и `~/.config/space-guard/vps` (что лежит в `data/` сервера).
  Без Docker — `scripts/deploy-server.sh root@IP [--certs ПАПКА] [--google-client ID] [--firewall]`, юнит
  `server/space-guard-server.service`. Тесты — `cd server && cargo test` (сетевые на 127.0.0.1).
  Версия сервера своя, не версия игры: `version` в `server/Cargo.toml`, что в каждой и правило подъёма — `server/CHANGELOG.md`.
  Поднимается при мерже в `main`, если ветка меняла `server/` или `src/net/protocol.rs`, вместе с `server/Cargo.lock`
  (образ собирается с `--locked`); видна в `space_guard_server --version`, первой строке журнала и имени образа.
  Закрытые ключи — ни один не в репозитории: `root.key` корня — только в папке `make-root` у владельца (вне
  сервера; с ним выпускаются новые сертификаты, его потеря — новый корень и новая сборка игры); `service.key` и
  `relay.key` — в `/var/lib/space-guard` на сервере, копия — у владельца вне сервера: потерянный `service.key`
  меняет `EndpointId` службы, зашитый в игру (`src/net/server.rs`). Сервер не пишет в журнал адресов, `sub` и
  имён — только итоги раз в минуту; что он видит — в `PRIVACY.md`.
- Игра через сервер — `src/rooms.rs` (`Room`, `RoomRequest`, `rooms::client`): по первому действию в «Мультиплеере»
  поднимается `NetLink` со своим ретранслятором, с него же — соединение со службой (`NetLink::connect_service`);
  после `RoomJoined` хост ждёт, клиент соединяется с хостом, оба в лобби (`net::lobby`: код, быстрая игра). Адрес
  службы и ретранслятора — `src/net/server.rs`: зашит константами VPS (`EndpointId@194.154.24.5:5052`, `https://194.154.24.5:5051`, QUIC 5053,
  корень — `src/net/relay-root.pem`); сборка для другого сервера — переменные `SPACE_GUARD_BUILD_SERVER=EndpointId@IP:порт`,
  `SPACE_GUARD_BUILD_RELAY=https://IP:порт`, `SPACE_GUARD_BUILD_RELAY_ROOT="$(cat root.pem)"` (с первой константы VPS не берутся; отладка — `--server=EndpointId@IP:порт
  --relay=https://IP:порт --relay-root=root.pem [--relay-quic=порт]`). Выход в меню из лобби или забега — выход
  из сети и комнаты (`leave_on_menu`), вне меню — сообщение `rooms::LeaveNetwork`. Экран конца сетевого забега короткий
  («MISSION OVER», сравнение игроков, забег сам пишется в рекорды под ником); Enter («PLAY AGAIN») — снова в лобби той же
  комнаты (`RunWorld::open_lobby`): когда вернутся все, реванш начнётся сам через 5 с (`lobby::Rematch`; `ready` снимается при
  старте). Сетевой ник (позывной) — `Account::callsign` в `account.json`, меняется на экране «Мультиплеер» («CHANGE CALLSIGN»),
  своё имя в сети — ресурс `net::NetName`; имя рекордов одиночной игры от сетевой игры не меняется. Две копии одного аккаунта на
  одном компьютере: сервер `run … --debug-accounts`, игры с `SPACE_GUARD_DEBUG_ACCOUNT=host|client`; без рук —
  `SPACE_GUARD_ROOM=create|quick|<код>`, `SPACE_GUARD_NET_START=секунд`, `SPACE_GUARD_SCENE=gameover
  SPACE_GUARD_DIE_AT=секунд` (у хоста гибнут все), `SPACE_GUARD_KEYS_IN=lobby SPACE_GUARD_KEYS=c,p`, на экранах конца забега по очереди — `SPACE_GUARD_OVER_KEYS=enter@3,esc@2`,
  снимок второго забега — `SPACE_GUARD_SHOT_RUN=2`.
- Устойчивость сетевого забега: контрольная точка раз в 2 с — `src/net/checkpoint.rs`, журнал постоянных изменений —
  `events::Journal` (новый постоянный тип события — `events::journal::<T>()` в `net::wire::register`), обрыв, возврат
  (`Rejoin`, `Reconnect` через службу) и «<имя> LEFT» через 30 с — `src/net/rejoin.rs`, смена хоста — `src/net/migrate.rs`
  (по `HostSwitch` из `rooms.rs`). Луноход игрока без связи — `netplay::Absent` (враги не выбирают), свой луноход стоит —
  `netplay::NetHold`. Выход из игры шлёт службе `Leave`. Разрушения по ключу: `buildings::HouseRuined`, `rails::LinkBroken`,
  расстановка домов от хоста — `buildings::RegionHouses`. Проверки без рук: `SPACE_GUARD_NET_CUT=секунда,длина`,
  `SPACE_GUARD_NET_QUIT_AT`, `SPACE_GUARD_NET_YIELD_AT`, снимок от начала забега — `SPACE_GUARD_SHOT_RUN=1`.
- Сетевая игра (изменение `net-coop`, только нативная сборка) — `src/netplay.rs` (собирается и в браузере) и
  `src/net/`. Роль устройства — ресурс `NetRole` (`Offline`, `Host`, `Client`): исход боя решает хост, условие
  `netplay::authority` (одиночная игра и хост) стоит на `Simulation`, `ApplyDamage`, `Death`, `Cleanup` и на
  системах урона в `Damage`; клиент ведёт свой луноход сам и шлёт `RoverState` 30 Гц (`net/rover_sync.rs`), мир
  получает снимками 20 Гц (`net/snapshot.rs`: `NetId`, `Replicated { kind, aux }` ставит функция спавна, у
  клиента сущность ставит `replica_spawner`; чужое рисуется с задержкой 100–250 мс). Транспорт — iroh
  (`net/link.rs`, `NetLink`: «Управление», «События», датаграммы; поток с tokio), пакеты — `net/protocol.rs`
  (`PROTOCOL` поднимай при любом изменении пакетов и списка событий). Новое сообщение игрового мира, которое
  клиент должен увидеть или услышать, — `app.replicate_message::<T>()` рядом с `add_run_message` и форма `Wire` в
  `net/wire.rs`; правило — **пересылается причина, а не следствие** (`Explosion`, а не `TerrainChanged`;
  `HouseRuined`, а не `VoiceCue`): у клиента следствия выводят те же системы, решение по каждому сообщению —
  таблица в начале `net/wire.rs`. Постоянное изменение мира — ещё и в журнал (`events::journal::<T>()`): его
  досылают вернувшемуся и новому хосту. Объекты мира из сида адресуются ключами: дом — `HouseId`
  (`buildings::HouseRuined`), звено пути — `rails::LinkBroken`, дерево, куст, камень, забор — участок и номер
  (`props::PropBroken`); расстановку домов региона клиент берёт от хоста (`buildings::RegionHouses`), а не своей
  отбраковкой. У клиента разрушение по ключу ставит система с `run_if(netplay::client)` в `SimulationShared`, при
  поздней подгрузке — из хранилища (`Settlements`, `Props`). Лобби — `GameState::Lobby` (`net/lobby.rs`), пауза в
  сети время не останавливает. Плохая сеть без системных средств — `net_sim` (`SPACE_GUARD_NET_SIM=wifi|mobile|bad`
  или `rtt,джиттер,потери`, на Android `debug.spaceguard.net_sim`). Прямое подключение для отладки —
  `--host[=порт]` и `--join=IP:порт`. Сверка хоста и клиента без рук — сцена `SPACE_GUARD_CHECK=net`
  (`debug_checks::net_check`): обе копии с ней, итог «Проверка net: совпадает» в логе клиента. В логе раз в
  10 с — кадры и фокус окна, байты снимков, путь соединения и RTT.
- Мини-карта — `src/minimap.rs`: новой сущности с меткой добавь запрос в `update_markers`.
- Меню — `src/menu.rs` (главное меню и подэкраны: сложность, настройки, рекорды, авторы). Настройки
  (качество, громкости, субтитры, вибрация, выбранная сложность) — ресурс `Settings` из `src/settings.rs`,
  файл `settings.json`; громкость звука — `Settings::gain(группа)`. Сложность — `src/difficulty.rs`:
  ресурс `RunDifficulty` ставится при начале забега, по нему урон по луноходу, рост угрозы, восстановление
  и помощь прицела стиком. Рекорды — таблица на каждую сложность.
- Режим наведения авиаудара — компонент лунохода `airstrike::Targeting` (камера и интерфейс читают его у
  `LocalPlayer`): в одиночной игре, пока `active()`, он владеет скоростью времени (`impact` не трогает её),
  в команде время не трогается; камера и курсор стика идут по реальному времени, Esc не ставит паузу.
- После гибели фокус камеры облетает места разрушений (`src/showcase.rs`), а не стоит на луноходе.
- Куски моделей для обломков — `src/fragments.rs` (`ModelPieces`, `split_mesh`); модель режется, если она
  в `CUT`. Разбросать куски того, что стоит в мире, — `fragments::Breaker` (`burst`, `parts`), гибель
  машины — `fragments::wreck_vehicle`. Формы обломков без модели (глыба, осколок, доска, лист, ком,
  крошка) — `DebrisShape::Form(FormKind)` из `src/debris_forms.rs`, растягиваются `size`, как куб.
- Волны — `src/waves.rs`: угроза `Threat`, директор волн, все числа баланса в `waves::balance`.
  Врага ставит сообщение `SpawnEnemy { place }` из `src/enemy.rs`, десантную капсулу — `DropCapsule { angle }`
  из `src/capsule.rs`, начало волны — `WaveStarted { number }`.
- Лава — `src/lava.rs` (прорыв коры, источники в ямах, жжение, отрисовка) и `src/lava_flow.rs` (течение):
  у ячейки 1×1 м толщина горячей лавы и корки, раз в 0,2 с лава перетекает к соседям «трубами» с порогом
  текучести и за краем ямы остывает в корку (`COOL_RATE`); объём наружу ограничен `SPILL_BUDGET`. Где лава
  жжёт — `LavaPools::lava_at`/`near`/`cells`, только горячие ячейки; корка не жжёт. Проверка потока на
  склоне — сцена `SPACE_GUARD_CHECK=lava_slope` (сид 3). Деревья не вспыхивают от урона (`combat::NoHitFlash`):
  горящее дерево моргало бы каждый тик огня.
- Тревога — ресурс `Alarm` из `src/alarm.rs` (ступени 0–5, `alarm.level()`): растёт от `BuildingDestroyed`,
  `ResidentDied`, гибели машин Службы и пассажирских вагонов, управляет только Службой защиты жителей,
  волны от неё не зависят. Очки добавляет `Alarm::add`.
- Служба защиты жителей — `src/service.rs`, команда `Team::Service`: с врагами взаимного урона нет.
  Кто кого ранит и в кого попадает пуля — `Team::damage_share` и `Team::hostile_to` в `src/combat.rs`.
- Враги ведут машину через `Steering` из `src/steering.rs` (желаемый курс и скорость): объезд домов и
  выход из застревания делает общая система; видимость для стрельбы — `steering::has_los`.
- Выбранное оружие — компонент лунохода `CurrentWeapon` из `src/weapons.rs`; боезапас (`arsenal::Inventory`),
  уровни (`upgrades::WeaponLevels`) и прицел (`aim::AimPoint`) — тоже компоненты. Каждое оружие стреляет
  по `PlayerInput` своего лунохода и проверяет, что у него выбрано именно оно.
  Карточка оружия (внизу по центру: ряд плиток всех видов, текущее в рамке, уровень — золотой номер) и
  колесо выбора — `src/weapon_wheel.rs`: удержание Q или L1 (короткое L1 — предыдущее оружие), на касаниях —
  касание плитки; в одиночной игре колесо замедляет время. Мини-карта — в правом верхнем углу. Значки — белые силуэты
  `assets/ui/weapons/*.png` (делает `scripts/weapon_icons.sh`), цвет даёт игра. Снимок — `SPACE_GUARD_SCENE=wheel`.
- Несколько луноходов (изменение `multi-rover`) — `src/player.rs`: у лунохода `Player(0–3)` и `PlayerInput`,
  свой луноход устройства — `LocalPlayer` (камера, `Focus`, интерфейс, звук, вибрация, прицел). Ввод
  лунохода пишут только системы набора `player::InputWrite` (клавиатура и мышь — `write_local_input`, бот,
  позже сеть), читают — `.after(InputWrite)`; одиночный выстрел — растущий `shot_seq` (`PlayerInput::shot`),
  зажатый спуск — `firing`. Цель врагов — `coop::nearest_target` (живые неподбитые), новый запрос к
  луноходу в игровой логике — перебор или `nearest_target`, не `Single`. Командная игра — `src/coop.rs`:
  подбитый луноход (`Downed`) вместо гибели при живых напарниках, ремонт напарника (`repair.rs`), поводок
  150 м, бот; `--players=N` ставит N луноходов, остальными управляет бот (сцена `downed` в `debug_shot`).
  Интерфейс напарников — `src/team_hud.rs`, облик игрока — `rover_look::player_paint` (скины корпуса и гусениц — `assets/models/skins`, делает `scripts/rover_skins.py`), угроза по числу
  игроков — `waves::balance::PLAYER_SCALE`/`PLAYER_HEALTH`, подгрузка вокруг всех луноходов — `terrain::StreamFoci`.
- Снаряд мортиры — сообщением `FireShell { origin, target, team, power }` из `src/mortar.rs`, и у игрока, и у врагов.
- Лечение — только сообщением `Heal { target, amount }` из `src/combat.rs`.
- Пули — сообщением `FireBullet { origin, direction, team, damage }` из `src/bullet.rs`; прямая
  видимость над рельефом — `bullet::has_line_of_sight`.
- Озвучка игровых событий собрана в `src/audio_events.rs`: новое событие озвучивается там.
- Звук из кода — только сообщениями и ресурсами, файлы напрямую не грузить:
  - повод для реплики: `VoiceCue::new("house_destroyed")` (`src/hq.rs`), тон штаба — ресурс `HqTone`;
  - звуковой эффект: `PlaySound::at("explosion", position)` или `PlaySound::new("ui_click")` (`src/sound.rs`);
  - громкость звука с позицией убывает с расстоянием до лунохода;
  - музыка: `ResMut<MusicState>`, поле `track` (`src/music.rs`).
  - в браузере реплики и музыку играет аудиоэлемент страницы (`src/web_audio.rs`): общий микшер там
    смешивает в главном потоке, и в тяжёлом бою речь заикалась. Новый длинный звук (голос, музыка)
    спавни через `web_audio::player`, громкость звучащего — `web_audio::set_volume`. Общий предел звуков
    мира — `audio.world_sounds` профиля (в браузере 10), громкий звук вытесняет самый тихий.

## Работа через OpenSpec

Требования превращаются в код через изменения OpenSpec, а не напрямую.

- Перед тем как писать код, посмотри `openspec list`. Если задача относится к активному
  изменению, прочитай его `proposal.md`, `design.md` и `tasks.md` и иди по задачам.
- Выполненную задачу отмечай в `tasks.md` как `- [x]`.
- Новая механика — новое изменение: `/opsx:propose`. Реализация — `/opsx:apply`.
  Принятое изменение переносится в спецификации через `/opsx:archive`.
- После правок в `openspec/` запускай `openspec validate --all`.

## Сборка и проверка

```sh
cargo run                                   # запуск
cargo run --features bevy/dynamic_linking   # быстрая пересборка при разработке
cargo run --profile fast                    # как release, но без LTO: собирается в разы быстрее
cargo run -- --immortal                     # проверка волн: луноход не теряет здоровья
cargo run -- --bench=180                    # замер: забег сам, без vsync, сводка в лог (src/perf.rs)
cargo check                                 # проверка компиляции
cargo test                                  # тесты
```

- Отладочный снимок без рук: `SPACE_GUARD_AUTOSTART=1 SPACE_GUARD_SCENE=fire SPACE_GUARD_SEED=3
  SPACE_GUARD_SHOT=/путь/кадр.png CARGO_MANIFEST_DIR=$PWD ./target/debug/space_guard` — забег
  начинается сам, перед луноходом встают огни, через 8 с кадр сохраняется и игра закрывается
  (`src/debug_shot.rs`).
- Проверка сценой без рук: `SPACE_GUARD_AUTOSTART=1 SPACE_GUARD_CHECK=ruins|ruins_all|trees|alarm|paths|boss_dig
  SPACE_GUARD_SHOT_DIR=/папка CARGO_MANIFEST_DIR=$PWD ./target/release/space_guard --immortal` — итог
  в лог строками «Проверка», снимки в папку, игра закрывается сама (`src/debug_checks.rs`).
- Прогрев шейдеров — `src/prewarm.rs`: при запуске и смене качества каждый класс меша рисуется с каждым
  классом материала, плюс сцены всех моделей и эффекты частиц, под землёй под камерой. Иначе Bevy
  компилирует конвейер при первом появлении объекта, а на macOS и в браузере кадр при этом стоит.
  Конвейер, собранный после прогрева, пишется в лог («Поздний конвейер»), их число есть в сводке
  `--bench`. Материал создавай при старте (в ресурсе `*Assets`), а не посреди боя: материал нового
  класса после прогрева тоже пишется в лог. `SPACE_GUARD_NO_PREWARM=1` выключает прогрев для сравнения.
- F3 в игре — оверлей FPS и времени кадра по участкам основного и рендер-потока (`src/perf.rs`).
- Сборка нативная: сейчас macOS на Apple Silicon, позже Linux. Есть и браузерная (WASM, WebGPU):
  `scripts/build-web.sh --serve` собирает в `target/web` и открывает на http://localhost:8080,
  страница — `web/index.html`, игра на всё окно; на ней же экран загрузки: считает запросы к
  `assets/` по манифесту `asset-sizes.json` из скрипта сборки, нажатие «старт» будит звук браузера.
  Скрипт уменьшает текстуры внутри моделей до 1024 пикселей (`scripts/web_textures.py`, нужен Pillow:
  `python3-pil` на Ubuntu, на macOS берётся через `uv`): телефону меньше видеопамяти и загрузки.
  Исходники в `assets/` не меняются. Страница заменяет в шейдерах выборку тени точечного источника
  (`textureSampleCompareLevel` по массиву кубических карт) на 1.0: на Adreno (Android) компилятор
  шейдеров на ней падает и Chrome теряет устройство GPU. Поэтому точечным источникам тени не включать.
  Телефон по USB: `adb reverse tcp:8080 tcp:8080`, консоль Chrome — `adb forward tcp:9222
  localabstract:chrome_devtools_remote` и CDP.
  Для Safari и iOS (WebKit) страница переписывает шейдеры перед компиляцией: PBR Bevy 0.20 кладёт
  текстуру в `let`, WebKit такое отклоняет. Ещё WebKit иногда отдаёт пустую память из `getMappedRange` буфера,
  созданного отображённым («Length out of range of buffer» при запуске): страница подставляет свою и пишет её
  в буфер при `unmap`. Паника или ошибка рендера видна прямо на экране загрузки. Нужны `rustup target add wasm32-unknown-unknown`
  и `wasm-bindgen-cli` той же версии, что `wasm-bindgen` в `Cargo.lock`. В браузере нет файлов
  и `std::time`: списки ассетов, часы и проверка файлов — через `src/platform.rs`, рекорды и
  настройки живут только до перезагрузки страницы. `std::time::Instant` не использовать:
  в WASM он падает, бери `bevy::platform::time::Instant`.
  Полный экран — кнопка в углу страницы; на телефоне — сам по касанию «начать». На iPhone полного
  экрана для страниц нет: игра ставится на экран «Домой» по `web/manifest.webmanifest`.
  На телефоне страница рисует не плотнее 1,5 пикселя на точку и просит низкое качество
  (`platform::quality_hint`); ступень можно задать и в адресе: `?quality=low|medium|high`.
- Сборка под Android: `scripts/build-android.sh` (`--abi=x86_64|all`, `--install`, `--run`) собирает
  `target/android/space-guard.apk` без Gradle. Пакет `android/` компилирует `src/main.rs` библиотекой для
  `NativeActivity`, поэтому новую зависимость добавляй и в `android/Cargo.toml`. Нужны Android SDK, NDK и
  таргеты Rust (список — в начале скрипта). Особенности платформы — `src/android.rs` (выборка тени для
  Adreno) и `src/platform.rs`: ассеты лежат в APK, поэтому новый JSON-список надо вшить в
  `platform::read_list`. Потеря видеокарты (DeviceLost) или паника открывают игру заново (`android::restart_once`,
  перезапуск в первую минуту после перезапуска не повторяется); проверка — `setprop debug.spaceguard.lose <секунд>`. Потеря в первую минуту
  или при сборке шейдеров перезапускает безопасно (`profile::make_safe`: один поток сборки, без прогрева частиц; проверка без
  потери — `adb shell am start --ez space_guard.safe true …`). Конвейеры на Android собираются параллельно в пуле асинхронных
  задач, и пока прогрев их собирает, кадры не рисуются (`prewarm.hold_draw`: набор `RenderGraphSystems::Render` пропускается,
  ввод и цикл игры идут; предел — `prewarm.hold_limit`): отрисовка вперемешку со сборкой вешала GPU Adreno 810 и 619.
  Собранное рисуется частями (`prewarm::show`). Выключить: `setprop debug.spaceguard.prewarm.hold_draw false`. В бою кадр
  ждёт поздний конвейер не дольше `prewarm.wait_limit` (2 с): пока кадр стоит, ввод не обрабатывается, и после 5 с Android
  показал бы «не отвечает» (ANR); смена качества там идёт под полупрозрачным занавесом с надписью (ступень, уже прогретая за запуск, — без него). Управление — касания (`src/touch.rs`), геймпад
  или клавиатура; вибрации нет (`input.rumble` профиля прячет пункт меню). Окно — immersive: системные панели
  прячутся при старте и каждом возврате фокуса (`android::hide_system_bars`, в потоке интерфейса через
  `run_on_java_main_thread`); в забеге жест «назад» у краёв в зонах стиков выключен (`android::watch_edge_gestures`,
  полосы — `touch::edge_zones`), безопасная область — вырез и видимые панели (`android::safe_insets`); экран не гаснет
  (`KEEP_SCREEN_ON`). «Выхода» в меню нет: «назад» в главном меню сворачивает игру (`moveTaskToBack`). Игра просит
  аудиофокус, только пока её музыка слышна (MUSIC 0 — фокус отдан, своя музыка игрока не прерывается), и молчит во время звонка (`sound::SystemSilence`; проверка — `adb emu gsm call 5551234`, конец —
  `adb emu gsm cancel 5551234`). Автокопия Google берёт только таблицы рекордов (`android/res/xml/backup_rules.xml`,
  `data_extraction_rules.xml`): настройки и след запуска остаются на телефоне; новый файл рекордов добавляй в оба. Звонок, начавшийся во время забега, ставит паузу (`run::SystemPause`); забег,
  начатый посреди звонка, идёт. Звонилки (WhatsApp) держат `PROXIMITY_SCREEN_OFF_WAKE_LOCK`, он гасит экран
  поверх игры, когда рука закрывает датчик, — фокус и жизненный цикл при этом не меняются, поэтому
  `android::watch_display` раз в 0,25 с читает `Display.getState()` и ставит паузу (проверка — `adb emu sensor
  set proximity 0` при взятом таком wake lock). Что меняется посреди игры (оператор, SIM, тема…), перечислено в `configChanges`
  манифеста: новая активность в живом процессе завершает его (`main.rs`). Уничтожение активности (`onDestroy`: «Не сохранять
  действия», закрытие задачи) завершает процесс через 2 с: winit 0.30 по нему из цикла не выходит, а поток интерфейса
  ждал бы вечно (патч android-activity в `android/patch_android_activity.py`).
  Пока идут тесты, на стартовом экране (в меню) слева сверху видна версия пакета (`src/version_label.rs`,
  флаг профиля `menu.version`; выключить — `adb shell setprop debug.spaceguard.menu.version false`).
  По тому же флагу игра ведёт след запуска (`src/trail.rs`, файл `launch_trail.txt` рядом с настройками): этап
  загрузки, модель, конвейеры в сборке, реплику и свободную память. Если прошлый запуск оборвался, на экране
  загрузки и в меню слева сверху видна строка «LAST LAUNCH STOPPED AT: …» — тестировщику без adb хватит снимка.
  Новый опасный этап отмечай `trail::mark`, причину выхода — `trail::fail`: она пишется с этапом (и после чистой
  отметки: меню, забег, пауза), вторая дописывается к первой. Ошибка рендера, кроме `DeviceLost`,
  роняет процесс (`abort`), чтобы попасть в Play Vitals. Паники wgpu после потери видеокарты («SwapchainAcquireSemaphore
  … still in use» при удалении поверхности, «Validation Error … is invalid» из пула) идут путём `DeviceLost`; паника закрытия потока AAudio (`ndk` 0.9, `unwrap()` в
  `Drop`) игру не роняет: копия `bevy_audio` закрывает поток в `catch_unwind`.
  Иконка — ресурсы `android/res`; слои пересобирает `scripts/android-icon.py` из `android/icon/source.png` (нужен Pillow).
  Пакет для Google Play — `scripts/build-aab.sh` (`--install` ставит его на телефон через bundletool; bundletool —
  `brew install bundletool`, без него скрипт сам скачает jar в `target/android/tools`):
  `target/android/space-guard.aab`, скачивание ~120 МБ. Ключ загрузки скрипт берёт сам из
  `~/.android/spaceguard-upload.keystore` (пароль — `spaceguard-upload.pass` рядом), другой — переменными
  `SPACE_GUARD_UPLOAD_KEYSTORE`, `SPACE_GUARD_UPLOAD_ALIAS`, `SPACE_GUARD_UPLOAD_PASSWORD` и, если отличается,
  `SPACE_GUARD_UPLOAD_KEY_PASSWORD` (ключ и пароли в репозиторий не класть), без ключа — отладочный; подпись
  проверяется сразу, отпечаток сертификата — в выводе. Карточка магазина и ответы анкет Play Console — `docs/store/`,
  политика конфиденциальности — `PRIVACY.md`: игра без интернета и сбора данных, новое разрешение или SDK — правь их.
  Таблица символов библиотеки лежит в метаданных пакета (`BUNDLE-METADATA/com.android.tools.build.debugsymbols`): по
  ней Play Vitals показывает имена функций в падениях и ANR; сама библиотека в пакете без символов. Версия —
  `SPACE_GUARD_VERSION_NAME` (по умолчанию — `version` из `Cargo.toml`) и `SPACE_GUARD_VERSION_CODE` (по умолчанию — число коммитов; в клоне с неполной
  историей скрипты требуют переменную). Текстуры моделей в APK и AAB уменьшаются до 1024 при сборке (`scripts/web_textures.py`).
  Play требует страниц 16 КБ: библиотека линкуется с `max-page-size=16384`, APK выравнивается `zipalign -P 16`,
  а `BundleConfig.json` пакета объявляет `PAGE_ALIGNMENT_16K` — скрипт сверяет это `bundletool dump config`.
  Эмулятор (Android Studio, AVD `Medium_Phone_API_36.0`, arm64): `~/Library/Android/sdk/emulator/emulator -avd
  Medium_Phone_API_36.0 -gpu host -feature Vulkan -no-snapshot-save` — без `-gpu host` рисует программно и
  медленно. Сборка `--abi=arm64-v8a`, затем `adb install -r`; касания — `adb shell input tap|swipe|motionevent`,
  снимок — `adb exec-out screencap -p`. С target SDK 36 окно идёт под вырез камеры, а «назад» система закрывала
  бы сама: в манифесте `enableOnBackInvokedCallback="false"`.
  Скорость на телефоне (A059, Adreno 810): кадр рисуется не плотнее 1,25/1,5/2 пикселя на точку по ступени
  качества (`src/render_scale.rs`: в рендер-мире уменьшаются цепочка кадров окна и цели камер, растягивает
  система); на medium один каскад теней. На Android wgpu выделяет видеопамять экономно (`render.gpu_memory memory`),
  у `android-low` фильтр теней Hardware2x2 (`render.shadow_filter`) и сборка шейдеров в 1–3 потоках: вылеты на POCO
  X4 Pro и Huawei P30. Все эти числа — в профиле платформы (см. «Профили платформ» ниже).
  Главная нагрузка — модели: на телефоне (`models.simplify` профиля, на компьютере `SPACE_GUARD_MOBILE=1`)
  сетки моделей с полем `mobile_detail` в `models.json` упрощает
  meshoptimizer (`src/lod.rs`, крейт `meshopt` на C++, не в WASM; для Android C++ собирается без исключений),
  текстуры моделей уменьшаются до 1024 и получают mip-уровни; новой модели сразу ставь `mobile_detail`. Дереву и кусту — ещё
  `soft_crown` (0,7): нормали кроны поворачиваются к эллипсоиду, и крона освещается объёмом, а не россыпью пластин. К концу
  долгого забега кадр упирается в видеокарту (20+ врагов, тысячи обломков): на телефоне вдвое меньше точечных
  источников (огонь, вспышки взрывов), лежит до 600 обломков, тень бросают обломки от 1,2 м. Модели с полем `mobile_shadow` (деревья) отбрасывают
  тень грубым силуэтом (`models::ShadowProxy`) на слое `lod::SHADOW_LAYER`, который видит только солнце; обломки и
  снятие теней силуэты обходят. Сцену модели запрашивай только после загрузки
  её glTF (`models.rs`): запрос `x.glb` и `x.glb#Scene0` в одном кадре грузит файл дважды. Размеры кадра в
  рендер-мире меняй после набора `RenderSystems::ExtractCommands`: в нём применяются команды передачи кадра.
  Замеры без пересборки — свойства `adb shell setprop debug.spaceguard.<имя>`, читаются при запуске: любой
  путь профиля (`render.density 1`) и прежние имена — `perf 1` (сводка `--bench` в logcat: FPS, потоки, проходы
  на видеокарте, треугольники теней по моделям, пакеты отрисовки), `quality low|medium|high`,
  `density <пикселей на точку>` (0 — экран как есть), `novsync 1`, `shadows <каскадов>,<метров>`,
  `detail <множитель mobile_detail>`, `compute <потоков пула>`, `sync 1`,
  `off shadows,bloom,hdr,grass,particles,model:<id>` (`model:tree*` — по началу имени). Загрузку видеокарты в процентах показывает `/sys/class/kgsl/kgsl-3d0/gpubusy`.
  APK профилируется simpleperf (`profileable` в манифесте); имена функций в отчёте — сборка
  `SPACE_GUARD_SYMBOLS=1 scripts/build-android.sh` и `simpleperf report --symfs` с этим APK по пути с телефона.
- Сборка под iOS: `scripts/build-ios.sh` (`--sim`, `--release`, `--install`, `--run`, `--env КЛЮЧ=значение`,
  `--small-textures`) собирает `target/ios/<sim|device>/SpaceGuard.app` без проекта Xcode. Нужны Xcode и
  `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`; для телефона — сертификат Apple Development и
  профиль подготовки с этим устройством (создаётся в Xcode, скрипт находит его сам). Особенности — `src/ios.rs`:
  размер окна и безопасная область из UIKit, класс устройства (iPhone/iPad), слой нагрева, лог ещё и в файл
  песочницы `Library/Application Support/space_guard.log` (с телефона: `xcrun devicectl device copy from
  --domain-type appDataContainer --domain-identifier io.github.zotausiarhei.spaceguard --source …`).
  Версия SDK в исполняемом файле — 18 (`vtool`): iOS 27 закрывает приложения без сцен UIKit, а winit 0.30
  их не умеет. В симуляторе нет частиц (`bevy_hanabi` нужна непрямая отрисовка). Сбой видеокарты при первой сборке шейдеров
  (отчёт `gpuEvent-space_guard` в `--domain-type systemCrashLogs`) wgpu не сообщает: экран застывает, а игра звучит.
  Поэтому на iOS кадр ждёт сборки конвейеров, как на Android (`prewarm.wait_pipelines`), а `ios::watch_gpu` раз в 2 с
  шлёт видеокарте пробную работу и при ошибке показывает окно UIKit «перезапустите игру» (проверка —
  `--env SPACE_GUARD_GPU_LOST_TEST=<секунд>`). Лог-файл забирай после закрытия игры: пока она пишет, копия обрывается. meshoptimizer требует
  libc++ (`ios.rs`) и `IPHONEOS_DEPLOYMENT_TARGET=16.0` (скрипт). Бесплатная команда Apple: если с устройства
  удалить последнее её приложение, доверие разработчику пропадает и его надо дать заново в настройках.
- Сборка под macOS для раздачи: `scripts/build-macos.sh` (`--arch=arm64|x86_64`, по умолчанию универсальная —
  Apple Silicon и Intel в одном файле через `lipo`; `--fast`, `--run`) собирает `target/macos/SpaceGuard.app` (ассеты
  в `Contents/MacOS/assets`, иконка из `android/icon/source.png`, macOS 11+) и zip рядом. Клиент Google вшивается из
  окружения или `google-auth.txt`, сервер — константы VPS (`SPACE_GUARD_BUILD_*` скрипт сбрасывает). Подпись ad-hoc
  без нотаризации: на чужом Mac первый запуск — «Конфиденциальность и безопасность → Всё равно открыть» или
  `xattr -dr com.apple.quarantine SpaceGuard.app`. Нужны `rustup target add aarch64-apple-darwin x86_64-apple-darwin`.
  Для разработки по-прежнему `cargo run`.
- Профили платформ — `src/profile.rs`, значения в `assets/platform/profiles.json` (вшит в сборку): плотность
  кадра, тени, MSAA, FXAA (там, где нет MSAA), bloom, предел кадров, обломки, огни и вспышки, упрощение моделей, размер текстур,
  прогрев, пулы потоков, ступень и ввод по умолчанию, «Выход» в меню, звук в фоне. Профиль наследует
  `parent` и перечисляет только отличия; значение по ступеням — `[low, medium, high]`. Дерево: `base` →
  `desktop` (`macos`, `linux`, `windows`), `web` (`web-desktop`, `web-mobile`), `mobile` (`android` с
  `android-low|high`, `ios-phone`, `ios-tablet` и их `-low|-high`). Код берёт числа только из `profile::get()`, а не из `cfg!(target_os)` или
  «телефон ли»; условием платформы остаются лишь обходы драйверов и систем (Adreno, WebKit,
  NativeActivity, симулятор iOS). Переопределение любого значения без пересборки — одно имя, свой транспорт:
  `SPACE_GUARD_RENDER_DENSITY=1` (компьютер; iOS — `build-ios.sh --env`), `adb shell setprop
  debug.spaceguard.render.density 1` (Android), `?render.density=1` (браузер); профиль целиком —
  `profile` (`SPACE_GUARD_PROFILE=ios-phone` показывает облик iPhone на Mac). Профиль и переопределения
  видны в логе при запуске, в F3 и в сводке `--bench`. Тест `profile::tests` сверяет профили компьютера,
  браузера и Android с прежними числами: меняешь число — меняй и тест.
  iOS выбирает профиль ещё и по уровню устройства (`ios::device`, `profile::device_tier`): по семейству GPU
  Metal (`supportsFamily`), объёму памяти и запасу до предела процесса (`os_proc_available_memory`), а не по
  модели — `ios-phone-low|ios-phone|ios-phone-high`, `ios-tablet-low|ios-tablet|ios-tablet-high` (слабые —
  A12/A13 или меньше 1,8 ГБ до предела, сильные — A17 Pro+ с 8 ГБ, iPad на M). Симулятор сообщает GPU
  Apple2 и получает слабый уровень. Уровень и данные — строка «iOS: GPU…» в логе. Значение, которое
  видеокарта не умеет (MSAA больше поддерживаемого), уменьшается с предупреждением, а не роняет игру.
  На iOS при остатке памяти меньше 300 МБ обломков вдвое меньше, при нагреве «critical» — не больше
  30 кадров. Info.plist (`ios/Info.plist`) требует A12+ (`iphone-ipad-minimum-performance-a12`: ослабить
  можно, ужесточить в обновлении нельзя), заявляет категорию игры и Game Mode; полоска «Домой» скрыта,
  свайп снизу сворачивает игру только со второго раза (поля `Window` в `main.rs`).
  Android выбирает уровень так же (`android::device`, `profile::android_tier`): имя GPU у временного
  экземпляра Vulkan до запуска Bevy, `MemTotal`, `ro.config.low_ram` → `android-low|android|android-high`
  (слабые — меньше 5 ГБ, Adreno 6xx, Mali-G31…G78, PowerVR; сильные — от 8 ГБ и Adreno 730/740/750/830/840,
  Immortalis, Xclipse 9xx; неизвестный GPU — средний: номер Adreno не растёт с мощностью). Эмулятор
  (1,9 ГБ) получает слабый уровень. Строка «Android: GPU…» в logcat. У `android` предел 60 кадров, и экран
  просится на эту частоту (`ANativeWindow_setFrameRate`). Раз в 10 с — запас до нагрева ADPF
  (`AThermal_getThermalHeadroom`; от 0,95 кадр реже, от 1,0 не больше 30 кадров, назад на 0,1 ниже) и
  статус нагрева, а также `ActivityManager.getMemoryInfo` (`onLowMemory` с Android 14 не приходит) —
  обломков вдвое меньше. Game Mode (`android/res/xml/game_mode_config.xml`) читается при запуске и
  возврате: «экономия батареи» — 30 кадров. Функции NDK новее minSdk 29 — через `dlsym`. Проверка на
  эмуляторе: `adb shell cmd thermalservice override-status 4` (сброс — `reset`; статус читается, только когда система не
  даёт запаса, а эмулятор Android 36 запас даёт — там статус ничего не меняет), `adb shell cmd game mode
  battery io.github.zotausiarhei.spaceguard`. При возврате Bevy 0.20 шлёт `AppLifecycle::Running`, при
  уходе — `Suspended`: `WillResume` и `WillSuspend` сообщением не приходят.
- Браузерная версия выкладывается на GitHub Pages: https://zotau-siarhei.github.io/Game-JAM-Karlsruhe26/
  Workflow `.github/workflows/web.yml` раз в 4 часа собирает main (`--release`), если после последней
  выкладки были коммиты. Сборка не чаще раза в 4 часа при любом запуске, ручной (Actions → web → Run
  workflow) внутри этого окна ничего не собирает: серверы GitHub не нагружаем, вручную не запускать.
  Исключение — прямая просьба Sergei Zotov: `gh workflow run web.yml -f force=true` собирает сразу.
- Целевое железо — MacBook Air M2, игра должна идти на нём плавно.
- На Linux линкует mold (`.cargo/config.toml`), его надо поставить: `pacman -S mold`.
- Кэш компиляции — sccache через `scripts/rustc-wrapper.sh` (`.cargo/config.toml`): ставится
  `brew install sccache` / `pacman -S sccache`, без него сборка идёт обычным rustc. Кэшируются
  зависимости, общие для всех worktree; крейт игры собирается инкрементально мимо кэша.
  Статистика — `sccache --show-stats`, выключить на одну сборку — `RUSTC_WRAPPER= cargo build`.
- Каждое изменение оставляет игру собираемой и запускаемой.
- Новый worktree перед первой сборкой засевай готовой сборкой соседа: `scripts/seed-target.sh`.
  Скрипт клонирует `target` с самой свежей полной сборкой из соседнего worktree или основной копии
  (APFS `cp -c`: мгновенно и без лишнего места на диске). Зависимости одинаковые, поэтому cargo
  пересобирает только крейт игры: около минуты вместо 10–20 минут с нуля.
- Не указывай `CARGO_TARGET_DIR` на чужой `target` и не делай `cargo clean` в общей копии и чужих
  worktree: это ломает сборку другим сессиям. У каждого worktree свой `target`.

## Правила кода

- Новые механики оформляются как Bevy-плагины в отдельных модулях.
- Играбельность важнее архитектуры: времени несколько часов, без лишних абстракций.
- Комментарии, документы, артефакты OpenSpec и сообщения коммитов — на русском. Структурные
  заголовки OpenSpec и ключевые слова SHALL/MUST — на английском.
- API Bevy 0.20 сверяй с https://docs.rs/bevy/0.20.1, а не по памяти: между версиями оно заметно меняется.
- 3D-модели: новую или изменённую модель сначала показывай в HTML-каталоге моделей
  (https://claude.ai/artifact/YUSgKihaVcM9EwQaE5S3Sv, у изменённой — переключатель «Стало / Было»).
  В `assets/models` и в игру она попадает только после того, как Sergei Zotov её одобрил.

## Зависимости

- `bevy_hanabi` — GPU-частицы: взрывы, дым, искры.
- `bevy_audio` — своя копия 0.20.1 в `vendor/bevy_audio` (`[patch.crates-io]`, и в `android/Cargo.toml`): вывод звука переоткрывается
  при пропаже или смене устройства (наушники отключились и вернулись), см. `vendor/bevy_audio/PATCH.md`.
- `wgpu-hal` — своя копия 30.0.2 в `vendor/wgpu-hal` (`[patch.crates-io]`, и в `android/Cargo.toml`) с тремя
  исправлениями Vulkan из trunk wgpu, которых нет в 30.x: удаление поверхности после потери видеокарты без паники
  (#10230 — вылет на POCO X4 Pro 5G), пул дескрипторов без размеров на старых драйверах (#10124, Adreno 6xx),
  `ERROR_FRAGMENTED_POOL` без `unreachable!()` (#10264, Mali). См. `vendor/wgpu-hal/PATCH.md`.
- **При обновлении Bevy или wgpu пересмотри обе копии.** Заплатка действует только при той же версии; иначе cargo
  лишь предупреждает, и исправления молча пропадают. Тест `tests/vendor_patches.rs` падает, если в `Cargo.lock`
  оказалась не своя копия, и говорит, что делать.
- `bevy_trauma_shake` — тряска камеры.
- `noise` — шум для ландшафта.
- `serde`, `serde_json` — чтение списка реплик штаба.
- `ureq` 3 (rustls + ring, корни webpki-roots, без gzip) — HTTPS входа через Google; не в браузерной сборке.
- `iroh` 1.x (без `metrics`), `tokio`, `postcard` — сетевая игра и сервер комнат; не в браузерной сборке.

Сеть — только по действию игрока в «Мультиплеере» (вход Google, служба комнат, игра с другими) или по флагам
`--host`/`--join`; одиночная игра в сеть не ходит и не должна: новый сетевой вызов ставь за действием в
«Мультиплеере», а что уходит с устройства — описывай в `PRIVACY.md` и анкете `docs/store/play-console.md`.

Звуки, музыку и реплики через ElevenLabs генерируют скрипты `scripts/gen_audio.py` и `scripts/gen_voice.py` (Python 3; эффекты на реплики накладывает `ffmpeg`).
Ключ API — в переменной окружения `ELEVENLABS_API_KEY`, в репозиторий не класть.
