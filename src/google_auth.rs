//! Необязательный вход через Google для мультиплеера: OAuth 2.0 по коду устройства (Device
//! Authorization Grant).
//!
//! Игра просит у Google код, показывает его, копирует в буфер обмена и открывает страницу
//! `google.com/device`; игрок вводит код и выбирает аккаунт, а поток входа тем временем спрашивает
//! Google, подтверждён ли вход. Обратная ссылка в приложение не нужна, поэтому так входят все
//! нативные сборки, и Android без Java-кода тоже: свёрнутую игру система может заморозить, поток
//! просто продолжит, когда игрок вернётся.
//!
//! Идентификатор игрока — `sub` из `id_token`. Он, имя, почта и токен обновления лежат в
//! `account.json` рядом с настройками. Сеть трогается только по [`AuthRequest`] из меню мультиплеера:
//! при запуске файл читается без запросов. В браузерной сборке сети нет: [`SignIn::Unsupported`].
//!
//! Клиент Google — типа «TVs and Limited Input devices»: ID и секрет задаются при сборке
//! переменными `SPACE_GUARD_GOOGLE_CLIENT_ID` и `SPACE_GUARD_GOOGLE_CLIENT_SECRET`. На компьютере их
//! можно задать и при запуске, а без переменных игра берёт их из `google-auth.txt` в корне репозитория
//! (вне git: строки `export ИМЯ='значение'`). Без них вход не настроен: [`SignIn::NotConfigured`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bevy::prelude::*;
use serde::{Deserialize, Serialize};

use crate::frame::GameSet;

/// Имя файла входа рядом с настройками.
const FILE_NAME: &str = "account.json";

/// Строки ошибок на экране мультиплеера.
pub(crate) const NO_CONNECTION: &str = "NO CONNECTION TO GOOGLE";
const EXPIRED: &str = "THE CODE HAS EXPIRED";
const DECLINED: &str = "SIGN-IN WAS DECLINED";
const BAD_REPLY: &str = "UNEXPECTED REPLY FROM GOOGLE";
const SIGN_IN_EXPIRED: &str = "GOOGLE SIGN-IN EXPIRED - SIGN IN AGAIN";
const NOT_SAVED: &str = "COULD NOT SAVE THE SIGN-IN ON THIS DEVICE";
const NOT_DELETED: &str = "COULD NOT DELETE THE SIGN-IN FROM THIS DEVICE";

/// Плагин входа через Google.
pub struct GoogleAuthPlugin;

impl Plugin for GoogleAuthPlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(initial_state())
            .init_resource::<Worker>()
            .init_resource::<PageToOpen>()
            .add_message::<AuthRequest>()
            .add_message::<SetCallsign>()
            .add_systems(Update, (handle_requests, set_callsign, pump, open_page).chain().in_set(GameSet::Presentation));
    }
}

/// Аккаунт Google, которым вошёл игрок.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    /// `sub` из `id_token`: постоянный идентификатор игрока у Google.
    pub id: String,
    pub name: String,
    pub email: String,
    /// Сетевой ник (позывной): под ним игрока видят напарники и под ним сетевой забег идёт в рекорды.
    /// Отдельно от имени рекордов одиночной игры; по умолчанию — из имени аккаунта ([`default_callsign`]).
    pub callsign: String,
}

/// Самый длинный сетевой ник, знаков.
pub const CALLSIGN_MAX: usize = 8;

/// Ник из набранного: латинские буквы в верхнем регистре и цифры, не длиннее [`CALLSIGN_MAX`].
pub fn clean_callsign(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .take(CALLSIGN_MAX)
        .collect()
}

/// Ник по умолчанию: первое слово имени аккаунта, иначе «PILOT». Почта не берётся: ник видят
/// напарники, а начало адреса почты часто и есть сам адрес.
pub fn default_callsign(name: &str) -> String {
    let first = clean_callsign(name.split(char::is_whitespace).next().unwrap_or(""));
    if first.is_empty() { "PILOT".into() } else { first }
}

/// Ник для сетевой игры: вошедшего — его позывной, иначе (отладочные `--host`/`--join`) — `None`.
pub fn callsign(sign_in: &SignIn) -> Option<String> {
    match sign_in {
        SignIn::SignedIn(account) => Some(account.callsign.clone()),
        _ => None,
    }
}

/// Игрок сменил сетевой ник на экране мультиплеера: пустой ник не принимается.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct SetCallsign(pub String);

/// Состояние входа: по нему рисуется экран мультиплеера.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub enum SignIn {
    /// Браузерная сборка: сети нет.
    Unsupported,
    /// В сборке нет клиента Google.
    NotConfigured,
    SignedOut,
    /// Игра просит у Google код.
    Requesting,
    /// Код показан, ждём подтверждения на странице Google. `copied` — код уже в буфере обмена.
    Waiting { code: String, url: String, copied: bool },
    SignedIn(Account),
    /// Вход не удался: строка для экрана.
    Failed(String),
}

impl SignIn {
    /// Идёт вход: код запрашивается или показан.
    pub fn in_progress(&self) -> bool {
        matches!(self, SignIn::Requesting | SignIn::Waiting { .. })
    }
}

/// Действие с входом из меню мультиплеера.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRequest {
    /// Начать вход (и повторить после ошибки).
    SignIn,
    /// Скопировать код и открыть страницу Google: строка-ссылка на экране кода.
    OpenPage,
    /// Прервать вход.
    Cancel,
    /// Выйти на этом устройстве: стереть файл. Доступ у Google не отзывается: отзыв снял бы вход игры
    /// с аккаунта на всех устройствах сразу.
    SignOut,
    /// Проверить в фоне, что вход ещё действителен: получить свежий `id_token`.
    Check,
    /// Служба комнат не приняла вход (`SignInRequired`): экран просит войти снова. Файл входа
    /// остаётся до нового входа: стирается он, только когда сам Google отказал в токене (`Check`).
    Rejected,
}

/// Почему свежий `id_token` не получен.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    /// Не вошёл, вход отозван или истёк: нужно войти снова.
    SignInRequired,
    /// Нет связи, нет клиента или Google ответил ошибкой: вход остаётся.
    Unavailable(String),
}

/// Свежий `id_token` для сервера по токену обновления из `account.json`. Блокирует поток на запрос к
/// Google: звать из сетевого потока, не из системы Bevy.
#[cfg(not(target_arch = "wasm32"))]
pub fn fresh_id_token() -> Result<String, TokenError> {
    let stored = load()
        .filter(|stored| !stored.refresh_token.is_empty())
        .ok_or(TokenError::SignInRequired)?;
    let client = client().ok_or_else(|| TokenError::Unavailable("нет клиента Google".into()))?;
    net::refresh(&client, &stored.refresh_token)
}

/// Содержимое `account.json`.
#[derive(Serialize, Deserialize)]
struct Stored {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    email: String,
    /// Токен обновления: по нему потом берётся свежий `id_token` для сервера.
    #[serde(default)]
    refresh_token: String,
    /// Сетевой ник; пустой — по умолчанию из имени.
    #[serde(default)]
    callsign: String,
}

impl Stored {
    fn account(&self) -> Account {
        let callsign = clean_callsign(&self.callsign);
        Account {
            id: self.id.clone(),
            name: self.name.clone(),
            email: self.email.clone(),
            callsign: if callsign.is_empty() { default_callsign(&self.name) } else { callsign },
        }
    }
}

/// Поток входа: слот, куда он пишет новое состояние, и флаг отмены.
#[derive(Resource, Default)]
struct Worker {
    slot: Arc<Mutex<Option<SignIn>>>,
    cancel: Arc<AtomicBool>,
}

impl Worker {
    /// Отменяет поток и выбрасывает его ещё не показанный итог. Флаг ставится под замком слота, а поток
    /// под тем же замком проверяет флаг, пишет файл и кладёт итог: значит, после этого вызова поток файл
    /// уже не запишет. `true` — успел записать: в слоте лежал готовый вход.
    fn stop(&self) -> bool {
        let mut slot = self.slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.cancel.store(true, Ordering::Relaxed);
        matches!(slot.take(), Some(SignIn::SignedIn(_)))
    }

    /// Отменяет прежний поток и заводит новые слот и флаг: прежний пишет уже в свой, никому не нужный.
    #[cfg(not(target_arch = "wasm32"))]
    fn renew(&mut self) -> (Arc<AtomicBool>, Arc<Mutex<Option<SignIn>>>) {
        self.stop();
        self.cancel = Arc::new(AtomicBool::new(false));
        self.slot = Arc::new(Mutex::new(None));
        (self.cancel.clone(), self.slot.clone())
    }
}

/// Страница Google, которую надо открыть в браузере: открывает главный поток ([`open_page`]), потому что
/// на Linux ему нужен токен активации от окна игры.
#[derive(Resource, Default)]
struct PageToOpen(Option<String>);

/// Клиент OAuth Google.
struct Client {
    id: String,
    secret: String,
}

/// Клиент Google. На компьютере по порядку: переменные окружения при запуске, файл
/// `google-auth.txt` ([`desktop::client_file`]), переменные сборки; на телефоне — только сборки.
fn client() -> Option<Client> {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    let file = desktop::client_file();
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    let file: Vec<(String, String)> = Vec::new();
    let pick = |name: &str, built: Option<&'static str>| -> Option<String> {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if let Ok(value) = std::env::var(name)
            && !value.is_empty()
        {
            return Some(value);
        }
        file.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| built.map(str::to_string))
            .filter(|value| !value.is_empty())
    };
    Some(Client {
        id: pick("SPACE_GUARD_GOOGLE_CLIENT_ID", option_env!("SPACE_GUARD_GOOGLE_CLIENT_ID"))?,
        secret: pick("SPACE_GUARD_GOOGLE_CLIENT_SECRET", option_env!("SPACE_GUARD_GOOGLE_CLIENT_SECRET"))?,
    })
}

/// Состояние без входа: войти можно, только если есть клиент.
fn signed_out() -> SignIn {
    if cfg!(target_arch = "wasm32") {
        SignIn::Unsupported
    } else if client().is_none() {
        SignIn::NotConfigured
    } else {
        SignIn::SignedOut
    }
}

/// Состояние при запуске: сохранённый вход читается из файла, без сети.
fn initial_state() -> SignIn {
    if cfg!(target_arch = "wasm32") {
        return SignIn::Unsupported;
    }
    match load() {
        Some(stored) => SignIn::SignedIn(stored.account()),
        None => signed_out(),
    }
}

/// Путь к `account.json`: рядом с настройками и рекордами.
fn account_path() -> Option<PathBuf> {
    Some(crate::records::records_path()?.parent()?.join(FILE_NAME))
}

fn load() -> Option<Stored> {
    let json = std::fs::read_to_string(account_path()?).ok()?;
    serde_json::from_str::<Stored>(&json).ok().filter(|stored| !stored.id.is_empty())
}

/// Записывает файл атомарно: во временный рядом, затем заменой. Временный создаётся заново (`create_new`:
/// оставшийся файл или ссылка с тем же именем не подхватываются вместе со своими правами), на Unix сразу
/// с правами 0600 — токен обновления читает только владелец. На iOS файл исключается из резервной копии.
fn save(stored: &Stored) -> std::io::Result<()> {
    use std::io::Write;
    let path = account_path().ok_or_else(|| std::io::Error::other("нет каталога данных"))?;
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let temporary = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(stored)?;
    // Остаток прерванной записи: писать в него нельзя, только убрать.
    if let Err(error) = std::fs::remove_file(&temporary)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(json.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written?;
    #[cfg(target_os = "ios")]
    if !ios_backup::exclude(&path) {
        warn!("Вход Google: {FILE_NAME} не исключён из резервной копии");
    }
    Ok(())
}

/// Выход на этом устройстве: файл стирается. Токен у Google не отзывается — отзыв снимает доступ игры к
/// аккаунту целиком, и игрок вышел бы и на других своих устройствах. Отозвать совсем — в настройках
/// аккаунта Google («Сторонние приложения»).
fn sign_out() -> std::io::Result<()> {
    let Some(path) = account_path() else { return Ok(()) };
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Стирает вход с диска. Не вышло — экран говорит об этом: иначе после перезапуска игрок снова вошёл бы.
fn forget(state: &mut SignIn) {
    *state = match sign_out() {
        Ok(()) => signed_out(),
        Err(error) => {
            warn!("Вход Google: {FILE_NAME} не стёрт: {error}");
            SignIn::Failed(NOT_DELETED.into())
        }
    };
}

/// iOS: `account.json` лежит в `Library/Application Support` песочницы, а её берёт резервная копия
/// iCloud и компьютера. Токен обновления в копию не идёт (`NSURLIsExcludedFromBackupKey`): после
/// восстановления на другом устройстве игрок входит заново. Метка стоит на самом файле, а запись идёт
/// заменой файла, поэтому ставится после каждой записи.
#[cfg(target_os = "ios")]
mod ios_backup {
    use objc2::msg_send;
    use objc2::rc::{Retained, autoreleasepool};
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSNumber, NSString};

    /// `true` — метка поставлена.
    pub fn exclude(path: &std::path::Path) -> bool {
        let Some(text) = path.to_str() else { return false };
        autoreleasepool(|_| {
            let path = NSString::from_str(text);
            // Значение ключа ресурса NSURL совпадает с его именем.
            let key = NSString::from_str("NSURLIsExcludedFromBackupKey");
            let yes = NSNumber::new_bool(true);
            // SAFETY: `+[NSURL fileURLWithPath:]` со строкой и `-[NSURL setResourceValue:forKey:error:]` с числом
            // и строкой-ключом; вместо указателя на ошибку — NULL, это допускается.
            unsafe {
                let url: Option<Retained<AnyObject>> = msg_send![objc2::class!(NSURL), fileURLWithPath: &*path];
                let Some(url) = url else { return false };
                msg_send![&*url, setResourceValue: &*yes, forKey: &*key, error: std::ptr::null_mut::<*mut AnyObject>()]
            }
        })
    }
}

/// Выполняет действия меню.
fn handle_requests(
    mut requests: MessageReader<AuthRequest>,
    mut state: ResMut<SignIn>,
    mut worker: ResMut<Worker>,
    mut page: ResMut<PageToOpen>,
) {
    for request in requests.read() {
        match request {
            AuthRequest::SignIn => start(&mut state, &mut worker),
            AuthRequest::OpenPage => {
                if let SignIn::Waiting { code, url, .. } = &*state {
                    copy_in_background(code.clone());
                    page.0 = Some(url.clone());
                }
            }
            AuthRequest::Cancel => {
                // Поток успел записать вход, пока игрок отменял: отмена важнее — запись стирается.
                if worker.stop() {
                    forget(&mut state);
                } else if state.in_progress() {
                    *state = signed_out();
                }
            }
            AuthRequest::SignOut => {
                worker.stop();
                forget(&mut state);
            }
            AuthRequest::Check => check(&state, &mut worker),
            AuthRequest::Rejected => {
                if matches!(*state, SignIn::SignedIn(_)) {
                    warn!("Вход Google: служба комнат не приняла вход");
                    *state = SignIn::Failed(SIGN_IN_EXPIRED.into());
                }
            }
        }
    }
}

/// Новый сетевой ник: в состояние входа и в `account.json`. Пустой ник не принимается.
fn set_callsign(mut requests: MessageReader<SetCallsign>, mut state: ResMut<SignIn>) {
    for SetCallsign(text) in requests.read() {
        let callsign = clean_callsign(text);
        let SignIn::SignedIn(account) = &mut *state else { continue };
        if callsign.is_empty() || account.callsign == callsign {
            continue;
        }
        info!("Вход Google: сетевой ник {callsign}");
        account.callsign = callsign.clone();
        if let Some(mut stored) = load().filter(|stored| stored.id == account.id) {
            stored.callsign = callsign;
            if let Err(error) = save(&stored) {
                warn!("Вход Google: ник не записан: {error}");
            }
        }
    }
}

/// Запускает поток входа; прежний, если был, отменяется и пишет уже в свой, никому не нужный слот.
fn start(state: &mut SignIn, worker: &mut Worker) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = worker;
        *state = SignIn::Unsupported;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(client) = client() else {
            *state = SignIn::NotConfigured;
            return;
        };
        let (cancel, slot) = worker.renew();
        *state = SignIn::Requesting;
        let spawned = std::thread::Builder::new()
            .name("google-sign-in".into())
            .spawn(move || net::sign_in(&client, &cancel, &slot));
        if spawned.is_err() {
            *state = SignIn::Failed(NO_CONNECTION.into());
        }
    }
}

/// Проверяет в фоне, что вход действителен. Отозванный или истёкший вход стирается, и экран просит
/// войти снова; без связи вход остаётся.
fn check(state: &SignIn, worker: &mut Worker) {
    if !matches!(state, SignIn::SignedIn(_)) {
        return;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = worker;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (cancel, slot) = worker.renew();
        let spawned = std::thread::Builder::new().name("google-check".into()).spawn(move || match fresh_id_token() {
            Ok(_) => info!("Вход Google: id_token обновлён"),
            Err(TokenError::SignInRequired) => {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                warn!("Вход Google: вход отозван или истёк");
                if let Some(path) = account_path() {
                    let _ = std::fs::remove_file(path);
                }
                if let Ok(mut slot) = slot.lock() {
                    *slot = Some(SignIn::Failed(SIGN_IN_EXPIRED.into()));
                }
            }
            Err(TokenError::Unavailable(error)) => warn!("Вход Google: id_token не обновлён: {error}"),
        });
        if let Err(error) = spawned {
            warn!("Вход Google: проверка не запущена: {error}");
        }
    }
}

/// Переносит новое состояние из потока входа в ресурс; код только что показан — открыть страницу.
/// На iOS страница сама не открывается: игрок нажимает ссылку на экране ([`open_page`]).
fn pump(worker: Res<Worker>, mut state: ResMut<SignIn>, mut page: ResMut<PageToOpen>) {
    // Без ожидания: поток держит замок, пока пишет файл, — тогда итог заберём в следующем кадре.
    let next = worker.slot.try_lock().ok().and_then(|mut slot| slot.take());
    if let Some(next) = next {
        if cfg!(not(target_os = "ios"))
            && let SignIn::Waiting { url, .. } = &next
            && !matches!(*state, SignIn::Waiting { .. })
        {
            page.0 = Some(url.clone());
        }
        state.set_if_neq(next);
    }
}

/// Открывает страницу Google в браузере.
#[cfg(not(any(target_os = "linux", target_os = "ios")))]
fn open_page(mut page: ResMut<PageToOpen>) {
    if let Some(url) = page.0.take() {
        open_url(&url);
    }
}

/// iOS: страница открывается только по нажатию на ссылку экрана (`AuthRequest::OpenPage`), и тогда же код
/// ложится в буфер обмена — UIKit доступен только из главного потока, а не из потока входа.
#[cfg(target_os = "ios")]
fn open_page(
    mut page: ResMut<PageToOpen>,
    mut state: ResMut<SignIn>,
    _main_thread: bevy::ecs::system::NonSendMarker,
) {
    if let Some(url) = page.0.take() {
        if let SignIn::Waiting { code, copied, .. } = &mut *state {
            *copied = crate::ios::copy_text(code);
        }
        crate::ios::open_url(&url);
    }
}

#[cfg(target_os = "linux")]
use activation::open_page;

/// Linux: браузер с токеном активации от окна игры. Без него KDE и другие оболочки Wayland не
/// переключаются к уже запущенному браузеру (тот лишь просит внимания на панели, часто на другом
/// рабочем столе). Токен просит winit (`xdg_activation_v1`), ответ приходит событием окна.
#[cfg(target_os = "linux")]
mod activation {
    use std::time::Duration;

    use bevy::ecs::system::NonSendMarker;
    use bevy::platform::time::Instant;
    use bevy::prelude::*;
    use bevy::window::PrimaryWindow;
    use bevy::winit::{RawWinitWindowEvent, WINIT_WINDOWS};
    use winit::event::WindowEvent;
    use winit::event_loop::AsyncRequestSerial;
    use winit::platform::startup_notify::WindowExtStartupNotify;

    /// Ждём токен не дольше этого, потом открываем без него.
    const TOKEN_WAIT: Duration = Duration::from_millis(500);

    /// Страница, ждущая токена: адрес, номер запроса, когда попросили.
    type Pending = Option<(String, AsyncRequestSerial, Instant)>;

    /// Просит токен у окна игры и открывает страницу, когда он пришёл. Главный поток: окна winit
    /// живут только там.
    pub fn open_page(
        mut page: ResMut<super::PageToOpen>,
        mut pending: Local<Pending>,
        mut events: MessageReader<RawWinitWindowEvent>,
        primary: Query<Entity, With<PrimaryWindow>>,
        _main_thread: NonSendMarker,
    ) {
        if let Some(url) = page.0.take() {
            if let Some((earlier, ..)) = pending.take() {
                super::desktop::open_url(&earlier, None);
            }
            let serial = primary.single().ok().and_then(|entity| {
                WINIT_WINDOWS.with_borrow(|windows| {
                    windows
                        .get_window(entity)
                        .and_then(|window| window.request_activation_token().ok())
                })
            });
            match serial {
                Some(serial) => *pending = Some((url, serial, Instant::now())),
                None => super::desktop::open_url(&url, None),
            }
        }
        for event in events.read() {
            if let WindowEvent::ActivationTokenDone { serial, token } = &event.event
                && pending.as_ref().is_some_and(|(_, wanted, _)| wanted == serial)
                && let Some((url, ..)) = pending.take()
            {
                super::desktop::open_url(&url, Some(token.clone().into_raw()));
            }
        }
        if pending.as_ref().is_some_and(|(_, _, since)| since.elapsed() > TOKEN_WAIT)
            && let Some((url, ..)) = pending.take()
        {
            warn!("Вход Google: токен активации не пришёл, браузер открывается без него");
            super::desktop::open_url(&url, None);
        }
    }
}

/// Аккаунт из `id_token`: полезная часть JWT (base64url → JSON). Подпись не проверяется: токен пришёл
/// прямо от Google по TLS, проверять её будет сервер.
fn account_from_id_token(token: &str) -> Option<Account> {
    let payload = token.split('.').nth(1)?;
    let claims: serde_json::Value = serde_json::from_slice(&base64url_decode(payload)?).ok()?;
    let text = |name: &str| claims[name].as_str().unwrap_or_default().to_string();
    let id = text("sub");
    let (name, email) = (text("name"), text("email"));
    (!id.is_empty()).then(|| Account {
        id,
        callsign: default_callsign(&name),
        name,
        email,
    })
}

/// Декодирует base64url (и обычный base64), с выравниванием `=` или без него.
fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Копирует текст в буфер обмена. `false` — не вышло или платформа не умеет (iOS, браузер).
pub(crate) fn copy_text(text: &str) -> bool {
    #[cfg(target_os = "android")]
    {
        crate::android::copy_text(text);
        true
    }
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    {
        desktop::copy_text(text)
    }
    #[cfg(not(any(target_os = "android", target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = text;
        false
    }
}

/// Копирует текст в буфер обмена в своём потоке: системная утилита может и зависнуть, а кадр ждать не должен.
fn copy_in_background(text: String) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Err(error) = std::thread::Builder::new().name("clipboard".into()).spawn(move || copy_text(&text)) {
        warn!("Вход Google: буфер обмена: {error}");
    }
    #[cfg(target_arch = "wasm32")]
    let _ = text;
}

/// Открывает адрес в браузере. В браузерной сборке — ничего: адрес виден на экране. iOS открывает сам
/// [`open_page`] из главного потока.
#[cfg_attr(any(target_os = "linux", target_os = "ios"), allow(dead_code))]
fn open_url(url: &str) {
    #[cfg(target_os = "android")]
    crate::android::open_url(url);
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    desktop::open_url(url, None);
    #[cfg(not(any(target_os = "android", target_os = "macos", target_os = "windows", target_os = "linux")))]
    let _ = url;
}

/// Буфер обмена и браузер на компьютере — системными командами.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
mod desktop {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use bevy::platform::time::Instant;

    /// Файл клиента Google для разработки и отладки: в `.gitignore`, у каждого компьютера свой.
    const CLIENT_FILE: &str = "google-auth.txt";

    /// Пары «имя — значение» из `google-auth.txt`. Файл ищется от `CARGO_MANIFEST_DIR` и текущего
    /// каталога вверх: worktree в `.worktrees/` находит его в корне основной копии.
    pub fn client_file() -> Vec<(String, String)> {
        let starts = [std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from), std::env::current_dir().ok()];
        for start in starts.into_iter().flatten() {
            for directory in start.ancestors() {
                let path = directory.join(CLIENT_FILE);
                if let Ok(text) = std::fs::read_to_string(&path) {
                    log_found(&path);
                    return parse_client_file(&text);
                }
            }
        }
        Vec::new()
    }

    /// Пишет в лог, откуда взят клиент, один раз за запуск.
    fn log_found(path: &Path) {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| bevy::log::info!("Вход Google: клиент из {}", path.display()));
    }

    /// Строки `export ИМЯ='значение'`, `ИМЯ="значение"` или `ИМЯ=значение`; `#` — комментарий.
    pub fn parse_client_file(text: &str) -> Vec<(String, String)> {
        text.lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    return None;
                }
                let line = line.strip_prefix("export ").unwrap_or(line);
                let (name, value) = line.split_once('=')?;
                let value = value.trim();
                let unquoted = [('\'', '\''), ('"', '"')]
                    .iter()
                    .find_map(|(open, close)| value.strip_prefix(*open)?.strip_suffix(*close))
                    .unwrap_or(value);
                Some((name.trim().to_string(), unquoted.to_string()))
            })
            .collect()
    }

    /// Передаёт текст команде на вход; `true` — команда нашлась и завершилась успешно. Утилиты буфера
    /// отвечают сразу (`wl-copy`, `xclip` сами уходят в фон); зависшую — сервер Wayland не отвечает —
    /// не ждём дольше 2 с.
    fn pipe_to(program: &str, args: &[&str], text: &str) -> bool {
        const PIPE_WAIT: Duration = Duration::from_secs(2);
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        // Короткий код целиком помещается в канал: запись не ждёт команду, а закрытие канала — конец ввода.
        let written = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success() && written,
                Ok(None) if started.elapsed() < PIPE_WAIT => std::thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    bevy::log::warn!("Вход Google: {program} не ответил, код не скопирован");
                    return false;
                }
            }
        }
    }

    pub fn copy_text(text: &str) -> bool {
        if cfg!(target_os = "macos") {
            return pipe_to("pbcopy", &[], text);
        }
        if cfg!(target_os = "windows") {
            return pipe_to("clip", &[], text);
        }
        // Linux: wl-copy и xclip сами уходят в фон и держат буфер, пока его не займут.
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        (wayland && pipe_to("wl-copy", &[], text))
            || pipe_to("xclip", &["-selection", "clipboard"], text)
            || pipe_to("xsel", &["--clipboard", "--input"], text)
    }

    /// Открывает адрес браузером по умолчанию. `activation` — токен активации Wayland (Linux): с ним
    /// оболочка переключается к окну браузера.
    pub fn open_url(url: &str, activation: Option<String>) {
        let mut command = if cfg!(target_os = "macos") {
            Command::new("open")
        } else if cfg!(target_os = "windows") {
            let mut command = Command::new("rundll32");
            command.arg("url.dll,FileProtocolHandler");
            command
        } else {
            Command::new("xdg-open")
        };
        if let Some(token) = &activation {
            // Wayland читает XDG_ACTIVATION_TOKEN, X11 — DESKTOP_STARTUP_ID.
            command.env("XDG_ACTIVATION_TOKEN", token).env("DESKTOP_STARTUP_ID", token);
        }
        bevy::log::info!("Вход Google: браузер открывается (токен активации: {})", activation.is_some());
        match command.arg(url).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            // Ждём в стороне, чтобы не оставлять зомби-процесс.
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(error) => bevy::log::warn!("Вход Google: браузер не открылся: {error}"),
        }
    }
}

/// Запросы к Google: код устройства, ожидание подтверждения, свежий `id_token`.
#[cfg(not(target_arch = "wasm32"))]
mod net {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bevy::log::{info, warn};
    use bevy::platform::time::Instant;
    use serde_json::Value;

    use super::{BAD_REPLY, Client, DECLINED, EXPIRED, NO_CONNECTION, NOT_SAVED, SignIn, Stored, TokenError};

    const DEVICE_URL: &str = "https://oauth2.googleapis.com/device/code";
    const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
    const SCOPE: &str = "openid email profile";
    const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
    /// Пределы чисел из ответа Google, с: срок кода (Google даёт 1800) и шаг опроса (Google даёт 5).
    const EXPIRES_MAX: u64 = 1800;
    const INTERVAL_MAX: u64 = 60;

    /// Клиент HTTP: ответы 4xx — не ошибка, в их JSON причина. Только HTTPS и без перенаправлений:
    /// ответ берётся лишь от самого адреса Google.
    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .https_only(true)
            .max_redirects(0)
            .build()
            .into()
    }

    /// POST формой; код ответа и JSON. В тексте ошибки нет тела ответа: в нём могут быть коды и токены.
    fn post(agent: &ureq::Agent, url: &str, form: &[(&str, &str)]) -> Result<(u16, Value), String> {
        let mut response = agent
            .post(url)
            .send_form(form.iter().copied())
            .map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_string().map_err(|error| format!("HTTP {status}: {error}"))?;
        let json = serde_json::from_str(&body).map_err(|_| format!("HTTP {status}: ответ не JSON"))?;
        Ok((status, json))
    }

    /// Код ошибки Google (`invalid_grant`, `slow_down`…) для журнала и экрана: только `a-z` и `_`, не
    /// длиннее 40 знаков, иначе «?»; нет поля — пусто. Остальное тело ответа в журнал не идёт.
    pub(super) fn error_name(reply: &Value) -> &str {
        match reply["error"].as_str() {
            Some(name) if name.len() <= 40 && name.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_') => name,
            Some(_) => "?",
            None => "",
        }
    }

    /// Строка для экрана по ошибке Google.
    fn google_error(reply: &Value) -> String {
        let description = reply["error_description"].as_str().unwrap_or_default();
        match error_name(reply) {
            // Код устройства Google выдаёт только клиенту «TVs and Limited Input devices».
            "invalid_client" if description.contains("client type") => "WRONG GOOGLE CLIENT TYPE: NEED \"TVS AND LIMITED INPUT\"".into(),
            "invalid_client" | "unauthorized_client" => "GOOGLE REJECTED THIS BUILD'S CLIENT".into(),
            "" | "?" => BAD_REPLY.into(),
            other => format!("GOOGLE ERROR: {}", other.to_uppercase()),
        }
    }

    /// Страница подтверждения из ответа открывается в браузере сама, поэтому — только Google по HTTPS.
    pub(super) fn google_page(url: &str) -> bool {
        let Some(rest) = url.strip_prefix("https://") else { return false };
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let plain = !host.is_empty() && host.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-');
        plain && (host == "google.com" || host.ends_with(".google.com"))
    }

    /// Код для игрока: короткий, буквы, цифры и дефис — его показывает экран.
    fn plain_code(code: &str) -> bool {
        (1..=20).contains(&code.len()) && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    }

    /// Весь вход; пишет состояния в `slot`, пока вход не отменён. Флаг отмены проверяется под замком
    /// слота: [`super::Worker::stop`] ставит его под тем же замком.
    pub fn sign_in(client: &Client, cancel: &AtomicBool, slot: &Arc<Mutex<Option<SignIn>>>) {
        let send = |state: SignIn| {
            if let Ok(mut slot) = slot.lock()
                && !cancel.load(Ordering::Relaxed)
            {
                *slot = Some(state);
            }
        };
        match run(client, cancel, &send) {
            Ok(Some(stored)) => {
                // Файл пишется под замком: отмена или выход, нажатые сейчас, дождутся записи и сотрут её.
                let Ok(mut slot) = slot.lock() else { return };
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                *slot = Some(match super::save(&stored) {
                    Ok(()) => {
                        info!("Вход Google: вход подтверждён и записан");
                        SignIn::SignedIn(stored.account())
                    }
                    Err(error) => {
                        // Без записанного токена служба комнат входа не примет: «вошёл» на экране был бы неправдой.
                        warn!("Вход Google: {} не записан: {error}", super::FILE_NAME);
                        SignIn::Failed(NOT_SAVED.into())
                    }
                });
            }
            Ok(None) => {}
            Err(message) => send(SignIn::Failed(message)),
        }
    }

    /// Код устройства, показ и опрос. `Ok(None)` — вход отменён, `Ok(Some)` — что записать в файл.
    fn run(client: &Client, cancel: &AtomicBool, send: &dyn Fn(SignIn)) -> Result<Option<Stored>, String> {
        let agent = agent();
        let (status, code) = post(&agent, DEVICE_URL, &[("client_id", &client.id), ("scope", SCOPE)]).map_err(|error| {
            warn!("Вход Google: код не получен: {error}");
            NO_CONNECTION.to_string()
        })?;
        if status != 200 {
            warn!("Вход Google: код не выдан (HTTP {status}, {})", error_name(&code));
            return Err(google_error(&code));
        }
        let text = |name: &str| code[name].as_str().map(str::to_string);
        let (Some(device_code), Some(user_code), Some(url)) =
            (text("device_code"), text("user_code"), text("verification_url").or_else(|| text("verification_uri")))
        else {
            warn!("Вход Google: в ответе нет кода или страницы");
            return Err(BAD_REPLY.into());
        };
        if !google_page(&url) || !plain_code(&user_code) {
            warn!("Вход Google: в ответе чужая страница или странный код");
            return Err(BAD_REPLY.into());
        }
        let deadline = Instant::now() + Duration::from_secs(code["expires_in"].as_u64().unwrap_or(EXPIRES_MAX).clamp(60, EXPIRES_MAX));
        let mut interval = code["interval"].as_u64().unwrap_or(5).clamp(1, INTERVAL_MAX);
        // Код на экран сразу, копия в буфер — следом: зависшая утилита буфера его не задержит.
        send(SignIn::Waiting { code: user_code.clone(), url: url.clone(), copied: false });
        let copied = super::copy_text(&user_code);
        info!("Вход Google: код показан, ждём подтверждения (в буфере обмена: {copied})");
        if copied {
            send(SignIn::Waiting { code: user_code, url, copied });
        }

        let form = [
            ("client_id", client.id.as_str()),
            ("client_secret", client.secret.as_str()),
            ("device_code", device_code.as_str()),
            ("grant_type", DEVICE_GRANT),
        ];
        loop {
            let wake = (Instant::now() + Duration::from_secs(interval)).min(deadline);
            while Instant::now() < wake {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            if Instant::now() >= deadline {
                return Err(EXPIRED.into());
            }
            // Сеть пропала (телефон сменил сеть): спросим снова через интервал.
            let (status, reply) = match post(&agent, TOKEN_URL, &form) {
                Ok(answer) => answer,
                Err(error) => {
                    warn!("Вход Google: опрос не удался: {error}");
                    continue;
                }
            };
            if status == 200 {
                return finish(&reply).map(Some);
            }
            match error_name(&reply) {
                "authorization_pending" => {}
                "slow_down" => interval = (interval + 5).min(INTERVAL_MAX),
                "access_denied" => return Err(DECLINED.into()),
                "expired_token" => return Err(EXPIRED.into()),
                other => {
                    warn!("Вход Google: отказ (HTTP {status}, {other})");
                    return Err(google_error(&reply));
                }
            }
        }
    }

    /// Что записать в файл по ответу с токенами. Без токена обновления вход бесполезен: служба комнат
    /// получает `id_token` только по нему.
    fn finish(reply: &Value) -> Result<Stored, String> {
        let account = reply["id_token"]
            .as_str()
            .and_then(super::account_from_id_token)
            .ok_or_else(|| BAD_REPLY.to_string())?;
        // Тот же аккаунт входит снова — его ник сохраняется, а токен обновления — если Google не дал нового.
        let old = super::load().filter(|old| old.id == account.id);
        let refresh_token = reply["refresh_token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .or_else(|| old.as_ref().map(|old| old.refresh_token.clone()))
            .filter(|token| !token.is_empty());
        let Some(refresh_token) = refresh_token else {
            warn!("Вход Google: в ответе нет токена обновления");
            return Err(BAD_REPLY.into());
        };
        Ok(Stored {
            id: account.id,
            name: account.name,
            email: account.email,
            refresh_token,
            callsign: old.map(|old| old.callsign).unwrap_or_default(),
        })
    }

    /// Свежий `id_token` по токену обновления. `invalid_grant` — вход отозван или истёк.
    pub fn refresh(client: &Client, refresh_token: &str) -> Result<String, TokenError> {
        let form = [
            ("client_id", client.id.as_str()),
            ("client_secret", client.secret.as_str()),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ];
        let (status, reply) = post(&agent(), TOKEN_URL, &form).map_err(TokenError::Unavailable)?;
        if status == 200 {
            return reply["id_token"]
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| TokenError::Unavailable(BAD_REPLY.into()));
        }
        match error_name(&reply) {
            "invalid_grant" => Err(TokenError::SignInRequired),
            other => Err(TokenError::Unavailable(format!("HTTP {status}, {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn сетевой_ник_по_умолчанию_из_имени_без_почты_и_только_латиница_с_цифрами() {
        assert_eq!(super::default_callsign("Ivan Tsarev"), "IVAN");
        // Ни кириллицы, ни почты в нике: напарники видят его, а почту игрок им не давал.
        assert_eq!(super::default_callsign("Иван"), "PILOT");
        assert_eq!(super::default_callsign(""), "PILOT");
        assert_eq!(super::clean_callsign("sky-pilot 2000"), "SKYPILOT");
        assert_eq!(super::clean_callsign("ab"), "AB");
    }

    use super::*;

    #[test]
    fn base64url_с_выравниванием_и_без() {
        assert_eq!(base64url_decode("eyJzdWIiOiIxMjMifQ").unwrap(), br#"{"sub":"123"}"#);
        assert_eq!(base64url_decode("eyJzdWIiOiIxMjMifQ==").unwrap(), br#"{"sub":"123"}"#);
        assert_eq!(base64url_decode("_-8").unwrap(), [0xff, 0xef]);
        assert!(base64url_decode("a b").is_none());
    }

    #[test]
    fn аккаунт_из_id_token() {
        // {"sub":"1077","email":"rover@example.com","name":"Луноход"}
        let payload = "eyJzdWIiOiIxMDc3IiwiZW1haWwiOiJyb3ZlckBleGFtcGxlLmNvbSIsIm5hbWUiOiLQm9GD0L3QvtGF0L7QtCJ9";
        let account = account_from_id_token(&format!("eyJhbGciOiJSUzI1NiJ9.{payload}.c2ln")).unwrap();
        assert_eq!(account.id, "1077");
        assert_eq!(account.email, "rover@example.com");
        assert_eq!(account.name, "Луноход");
        assert!(account_from_id_token("без точек").is_none());
        // Без sub идентификатора нет.
        assert!(account_from_id_token("a.eyJuYW1lIjoieCJ9.b").is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn страница_входа_только_google_по_https() {
        assert!(net::google_page("https://www.google.com/device"));
        assert!(net::google_page("https://google.com/device?x=1"));
        assert!(!net::google_page("http://www.google.com/device"));
        assert!(!net::google_page("https://google.com.example.org/device"));
        assert!(!net::google_page("https://user@google.com/device"));
        assert!(!net::google_page("https://www.google.com:8443/device"));
        assert!(!net::google_page("https://notgoogle.com/device"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn в_журнал_только_код_ошибки_google() {
        let reply = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(net::error_name(&reply(r#"{"error":"invalid_grant","error_description":"Bad"}"#)), "invalid_grant");
        assert_eq!(net::error_name(&reply(r#"{"error":"1//0gTOKEN-like"}"#)), "?");
        assert_eq!(net::error_name(&reply(r#"{"access_token":"x"}"#)), "");
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn файл_клиента_google() {
        let pairs = desktop::parse_client_file(
            "# клиент\nexport SPACE_GUARD_GOOGLE_CLIENT_ID='1-a.apps.googleusercontent.com'\n\nSPACE_GUARD_GOOGLE_CLIENT_SECRET=\"GOCSPX-x=y\"\nOTHER=plain\n",
        );
        assert_eq!(
            pairs,
            [
                ("SPACE_GUARD_GOOGLE_CLIENT_ID".to_string(), "1-a.apps.googleusercontent.com".to_string()),
                ("SPACE_GUARD_GOOGLE_CLIENT_SECRET".to_string(), "GOCSPX-x=y".to_string()),
                ("OTHER".to_string(), "plain".to_string()),
            ]
        );
    }
}
