# Privacy Policy

*Effective date: December 8, 2026. Applies to Space Guard (`io.github.zotausiarhei.spaceguard`) on all platforms.*

[Русская версия ниже](#политика-конфиденциальности)

Space Guard does not collect, share or sell personal data, and has no ads, analytics, in-app purchases or
crash reporting of its own. The single-player game works without the Internet; the network is used only for
multiplayer, and only after you choose it in the "Multiplayer" menu.

**Single player**

- **No network traffic.** A single-player run sends nothing anywhere.
- **No third-party SDKs that track players.** No ads, no analytics, no accounts.
- **Google Play statistics.** If you allow your device to share usage and diagnostics data with Google,
  Google Play may show the developers anonymous, aggregated crash and performance statistics (Android vitals).
  Google collects them under the [Google Privacy Policy](https://policies.google.com/privacy), not the game.
- **No permissions to personal data.** The game does not use the camera, microphone, location, contacts or files.
- **Local data only.** Game settings (graphics quality, volumes, subtitles, difficulty) and the high-score tables
  (a name of up to eight letters or digits typed by the player, or the multiplayer callsign, and the survival time) are stored in the game's
  private storage on the device. They are deleted when the game is uninstalled. If you have turned on Android
  backup for your Google account, Android may include the high-score tables in that backup; the developers have
  no access to it.

**Multiplayer (only if you use it)**

- **Sign-in with Google.** Multiplayer needs a Google account. You sign in on Google's own page
  (google.com/device), on this or any other device; the game never sees your password. The game receives from
  Google your account identifier, name and e-mail address and a sign-in token, and keeps them, together with your
  callsign, only on the device (a file next to the settings, excluded from Android and iOS backups). Signing out or
  uninstalling the game deletes it.
- **Room server.** To create or join a room, the game sends a short-lived Google ID token to the game's room
  server. The server checks it with Google's public keys and identifies players only by the Google account
  identifier (`sub`); the name and e-mail address inside the token are not stored or logged. While you play, the
  server knows your account identifier, your room code, the type of your device (phone, tablet or computer) and
  the network address of your connection, and forgets them when the room closes. It keeps no player history; its
  log contains only totals (rooms, players, host changes, relayed bytes) without addresses or identifiers.
- **Relay.** If players cannot connect to each other directly, their traffic goes through the relay on the same
  server. The game traffic is end-to-end encrypted between the players; the relay forwards it and cannot read it.
  The relay only lets in signed-in players.
- **Other players.** Players in your room see your callsign (up to eight Latin letters or digits), your rover and
  what happens in the run. By default the callsign is the first word of your Google account name (or "PILOT"); you
  can change it in the "Multiplayer" menu (CHANGE CALLSIGN). To try a direct connection, the devices in a room
  receive each other's network (IP) addresses through the rooms server, as in any online game — even if the game
  then goes through the relay. Apart from the default callsign, your Google name and your e-mail address are not
  sent to other players. The callsign goes only to the players in your room, not to the room server.
- **No data is sold or used for advertising.** Nothing is shared with third parties except Google for sign-in.

## Deleting your data

Space Guard has no accounts of its own: multiplayer uses your Google account, and the room server keeps nothing
about you after your room closes, so the developers hold no data to delete. To delete your Space Guard data:

1. **On the device.** Open "Multiplayer" and choose SIGN OUT, or uninstall the game. This deletes your Google
   account identifier, name, e-mail address, sign-in token and callsign from the device. Uninstalling also deletes
   settings and high scores.
2. **In your Google account.** Signing out does not revoke the game's access on other devices. To revoke it
   everywhere, remove Space Guard at <https://myaccount.google.com/permissions>.

Nothing is retained after that. Questions: <https://github.com/zotau-siarhei/Game-JAM-Karlsruhe26/issues>

**Children.** The game is not directed at children under 13.

**Changes.** Any change to this policy will be published in this file in the project repository:
<https://github.com/zotau-siarhei/Game-JAM-Karlsruhe26/blob/main/PRIVACY.md>

**Contact.** Questions about this policy: <https://github.com/zotau-siarhei/Game-JAM-Karlsruhe26/issues>

---

# Политика конфиденциальности

*Действует с 8 декабря 2026 года. Относится к игре Space Guard (`io.github.zotausiarhei.spaceguard`) на всех платформах.*

Space Guard не собирает, не передаёт и не продаёт персональные данные; своей рекламы, аналитики, покупок и
отчётов о сбоях в игре нет. Одиночная игра работает без интернета; сеть нужна только для мультиплеера и только
после того, как вы выбрали его в меню «Мультиплеер».

**Одиночная игра**

- **Без сетевого трафика.** Одиночный забег ничего никуда не отправляет.
- **Нет сторонних SDK, которые отслеживают игроков.** Нет рекламы, аналитики и аккаунтов.
- **Статистика Google Play.** Если на устройстве разрешена отправка в Google данных об использовании и диагностике,
  Google Play может показывать разработчикам обезличенную сводную статистику сбоев и скорости (Android vitals).
  Её собирает Google по своей [политике конфиденциальности](https://policies.google.com/privacy?hl=ru), а не игра.
- **Нет доступа к личным данным.** Игра не использует камеру, микрофон, местоположение, контакты и файлы.
- **Только локальные данные.** Настройки игры (качество картинки, громкость, субтитры, сложность) и таблицы рекордов
  (имя до восьми букв или цифр, которое вводит игрок, или позывной сетевой игры, и время выживания) хранятся в закрытом хранилище игры на
  устройстве и удаляются вместе с игрой. Если в аккаунте Google включено резервное копирование Android, система
  может включить таблицы рекордов в копию; у разработчиков доступа к ней нет.

**Мультиплеер (только если вы им пользуетесь)**

- **Вход через Google.** Для мультиплеера нужен аккаунт Google. Вход идёт на странице самого Google
  (google.com/device), на этом или любом другом устройстве; пароль игра не видит. От Google игра получает
  идентификатор аккаунта, имя, адрес почты и токен входа и хранит их вместе с позывным только на устройстве (файл
  рядом с настройками, в резервные копии Android и iOS он не входит). Выход из аккаунта или удаление игры стирают его.
- **Сервер комнат.** Чтобы создать комнату или войти в неё, игра отправляет серверу комнат короткоживущий токен
  Google (ID token). Сервер проверяет его открытыми ключами Google и различает игроков только по идентификатору
  аккаунта Google (`sub`); имя и почту из токена он не хранит и не пишет в журнал. Пока идёт игра, сервер знает
  идентификатор аккаунта, код комнаты, тип устройства (телефон, планшет, компьютер) и сетевой адрес соединения и
  забывает их, когда комната закрывается. Истории игроков нет; в журнале сервера — только итоги (комнаты, игроки,
  смены хоста, байты ретранслятора) без адресов и идентификаторов.
- **Ретранслятор.** Если игроки не могут соединиться напрямую, их трафик идёт через ретранслятор на том же
  сервере. Трафик игры зашифрован между самими игроками: ретранслятор пересылает его и прочитать не может. Пускает
  он только вошедших игроков.
- **Другие игроки.** Игроки в комнате видят ваш позывной (до восьми латинских букв или цифр), луноход и ход
  забега. По умолчанию позывной — первое слово имени вашего аккаунта Google (или «PILOT»); сменить его можно в меню
  «Мультиплеер» (CHANGE CALLSIGN). Чтобы попробовать прямое соединение, устройства в комнате получают через сервер
  комнат сетевые (IP) адреса друг друга, как в любой сетевой игре, — даже если потом игра идёт через ретранслятор.
  Кроме позывного по умолчанию, имя и почта вашего аккаунта Google другим игрокам не отправляются. Позывной
  получают только игроки вашей комнаты, сервер комнат его не получает.
- **Данные не продаются и не используются для рекламы.** Третьим лицам ничего не передаётся, кроме Google для входа.

## Удаление данных

Своих аккаунтов у Space Guard нет: мультиплеер использует аккаунт Google, а сервер комнат ничего о вас не хранит
после закрытия комнаты, поэтому у разработчиков удалять нечего. Чтобы удалить данные Space Guard:

1. **На устройстве.** Откройте «Мультиплеер» и выберите SIGN OUT или удалите игру. Это стирает с устройства
   идентификатор аккаунта Google, имя, адрес почты, токен входа и позывной. Удаление игры стирает ещё настройки
   и рекорды.
2. **В аккаунте Google.** Выход не отзывает доступ игры на других устройствах. Чтобы отозвать его везде, удалите
   Space Guard на странице <https://myaccount.google.com/permissions>.

После этого ничего не остаётся. Вопросы: <https://github.com/zotau-siarhei/Game-JAM-Karlsruhe26/issues>

**Дети.** Игра не предназначена для детей младше 13 лет.

**Изменения.** Любое изменение политики публикуется в этом файле репозитория проекта:
<https://github.com/zotau-siarhei/Game-JAM-Karlsruhe26/blob/main/PRIVACY.md>

**Связь.** Вопросы о политике: <https://github.com/zotau-siarhei/Game-JAM-Karlsruhe26/issues>
