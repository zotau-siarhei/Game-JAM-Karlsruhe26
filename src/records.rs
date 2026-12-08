//! Таблица рекордов: лучшие времена выживания, которые сохраняются между запусками.
//!
//! У каждого уровня сложности своя таблица: `records-easy.json`, `records.json` (нормальная —
//! прежний файл) и `records-hard.json` в каталоге данных пользователя. Файл, который не читается или
//! не разбирается, даёт пустую таблицу и не мешает запуску; испорченный сохраняется рядом копией
//! `*.json.bad`. Строка с ошибкой отбрасывается одна, остальные читаются. Попадание в таблицу
//! объявляет сообщение [`RecordPlaced`].

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::difficulty::Difficulty;

/// Сколько мест в таблице.
pub const MAX_RECORDS: usize = 10;

/// Наибольшая длина имени игрока.
pub const NAME_LENGTH: usize = 5;

/// Имя по умолчанию при первом запуске.
pub const DEFAULT_NAME: &str = "ROVER";

/// Имя файла рекордов.
const FILE_NAME: &str = "records.json";

/// Результат забега попал в таблицу рекордов. Приходит один раз, когда открывается экран конца
/// забега (`run`), ещё до ввода имени. Повод для реплики штаба о рекорде.
#[derive(bevy::prelude::Message, Debug, Clone, Copy, PartialEq)]
pub struct RecordPlaced {
    /// Место в таблице, считая с нуля: 0 — лучшее время за всё время.
    pub place: usize,
    /// Время выживания, с.
    pub seconds: f32,
}

/// Один результат забега.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Имя до пяти букв или цифр.
    pub name: String,
    /// Время выживания в секундах.
    pub seconds: f64,
    /// Сколько игроков было в сетевом забеге: в таблице «×N» при двух и больше. В старых файлах поля
    /// нет — одиночный забег.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub players: u8,
}

fn one() -> u8 {
    1
}

fn is_one(players: &u8) -> bool {
    *players == 1
}

/// Насколько могут разойтись времена одной записи, с. `serde_json` читает число из файла не бит в бит
/// (26.866647720336914 → 26.86664772033691), поэтому запись из файла и та же запись в памяти
/// сравниваются с допуском; разных забегов с временем ближе миллисекунды не бывает.
const SAME_TIME: f64 = 1e-3;

impl Record {
    /// Та же запись: имя, число игроков и время с точностью [`SAME_TIME`].
    fn same(&self, name: &str, seconds: f64, players: u8) -> bool {
        self.name == name && self.players == players && (self.seconds - seconds).abs() < SAME_TIME
    }
}

/// Таблица рекордов, отсортированная от лучшего времени к худшему.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Records {
    /// Имя, которое игрок ввёл в последний раз: подставляется по умолчанию.
    #[serde(default = "default_name")]
    pub last_name: String,
    #[serde(default)]
    pub records: Vec<Record>,
}

fn default_name() -> String {
    DEFAULT_NAME.to_string()
}

impl Default for Records {
    fn default() -> Self {
        Self {
            last_name: default_name(),
            records: Vec::new(),
        }
    }
}

/// Самое длинное имя в таблице: сетевой ник длиннее имени, набираемого в конце одиночного забега.
pub const STORED_NAME_MAX: usize = crate::google_auth::CALLSIGN_MAX;

/// Годится ли имя: от одной до [`STORED_NAME_MAX`] латинских букв или цифр. Набирается в конце
/// одиночного забега до [`NAME_LENGTH`], сетевой забег записывается под ником.
pub fn is_valid_name(name: &str) -> bool {
    (1..=STORED_NAME_MAX).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

impl Records {
    /// Разбирает текст файла. Каждая запись разбирается отдельно: некорректная (без поля, с чужим
    /// типом, с негодным именем или временем) отбрасывается одна. Таблица сортируется и обрезается.
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        let Some(fields) = value.as_object() else {
            return Err(serde::de::Error::custom("таблица рекордов — не объект JSON"));
        };
        let last_name = fields
            .get("last_name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| is_valid_name(name))
            .map_or_else(default_name, str::to_string);
        let records = fields
            .get("records")
            .and_then(serde_json::Value::as_array)
            .map(|list| list.iter().filter_map(|item| Record::deserialize(item).ok()).collect())
            .unwrap_or_default();
        let mut table = Records { last_name, records };
        table.tidy();
        Ok(table)
    }

    /// Убирает некорректные записи, сортирует от лучшего времени и обрезает до [`MAX_RECORDS`].
    fn tidy(&mut self) {
        self.records
            .retain(|record| is_valid_name(&record.name) && record.seconds.is_finite() && record.seconds >= 0.0);
        self.records
            .sort_by(|left, right| right.seconds.total_cmp(&left.seconds));
        // Копии одной записи (в файлах 0.6.0 и раньше она могла записаться дважды) — одна строка.
        let mut kept: Vec<Record> = Vec::with_capacity(self.records.len());
        for record in self.records.drain(..) {
            if !kept.iter().any(|other| other.same(&record.name, record.seconds, record.players)) {
                kept.push(record);
            }
        }
        self.records = kept;
        self.records.truncate(MAX_RECORDS);
    }

    /// Добавляет записи другой таблицы, которых в этой нет: так не теряются рекорды, записанные
    /// другой копией игры, и записанные в память, когда файл не сохранился.
    pub fn merge(&mut self, other: &Records) {
        for record in &other.records {
            if !self.records.iter().any(|own| own.same(&record.name, record.seconds, record.players)) {
                self.records.push(record.clone());
            }
        }
        self.tidy();
    }

    /// Текст файла для этой таблицы.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("таблица рекордов всегда записывается в JSON")
    }

    /// Место, которое заняло бы время `seconds`, считая с нуля. `None` — в таблицу не попадает.
    pub fn place_for(&self, seconds: f64) -> Option<usize> {
        let place = self
            .records
            .iter()
            .position(|record| seconds > record.seconds)
            .unwrap_or(self.records.len());
        (place < MAX_RECORDS).then_some(place)
    }

    /// Лучшее время в таблице.
    pub fn best(&self) -> Option<&Record> {
        self.records.first()
    }

    /// Вставляет результат и запоминает имя. Возвращает занятое место, считая с нуля,
    /// или `None`, если результат не попал в таблицу.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn insert(&mut self, name: &str, seconds: f64) -> Option<usize> {
        self.insert_team(name, seconds, 1)
    }

    /// Как [`Self::insert`], но для забега `players` игроков по сети.
    pub fn insert_team(&mut self, name: &str, seconds: f64, players: u8) -> Option<usize> {
        let name = name.to_ascii_uppercase();
        if !is_valid_name(&name) || !seconds.is_finite() || seconds < 0.0 {
            return None;
        }
        // Имя по умолчанию для ввода в конце одиночного забега — только из одиночных: сетевой забег
        // пишется под ником и его не трогает.
        if players <= 1 {
            self.last_name.clone_from(&name);
        }
        let place = self.place_for(seconds)?;
        self.records.insert(place, Record { name, seconds, players: players.max(1) });
        self.records.truncate(MAX_RECORDS);
        Some(place)
    }

    /// Переименовывает запись `from` с этим временем и числом игроков в `to` и запоминает имя:
    /// результат записан сразу под прежним именем, набранное в конце забега имя заменяет его.
    /// Возвращает место записи. Записи нет (её вытеснила другая копия игры) — вставляет заново.
    pub fn rename(&mut self, from: &str, to: &str, seconds: f64, players: u8) -> Option<usize> {
        let to = to.to_ascii_uppercase();
        let players = players.max(1);
        let found = self
            .records
            .iter()
            .position(|record| record.same(from, seconds, players));
        match found {
            Some(place) if is_valid_name(&to) => {
                self.records[place].name.clone_from(&to);
                if players <= 1 {
                    self.last_name = to;
                }
                Some(place)
            }
            Some(place) => Some(place),
            None => self.insert_team(&to, seconds, players),
        }
    }

    /// Читает таблицу из файла. Если файла нет или он испорчен, возвращает пустую таблицу.
    pub fn load(path: &Path) -> Self {
        Self::read(path).unwrap_or_default()
    }

    /// Таблица из файла; `None` — файла нет, он не читается или испорчен. Испорченный файл
    /// сохраняется копией рядом: следующая запись таблицы заменит его.
    pub fn read(path: &Path) -> Option<Self> {
        let json = read_text(path).ok()?;
        Self::parse(&json)
            .inspect_err(|error| {
                bevy::log::warn!("Рекорды: файл {} не разобран: {error}", path.display());
                keep_broken(path);
            })
            .ok()
    }

    /// Записывает таблицу через временный файл, чтобы прерванная запись не испортила её.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        write_atomic(path, self.to_json().as_bytes())
    }
}

/// Самый большой файл настроек или рекордов, который читается, байт: настоящие — несколько КБ.
const MAX_FILE_BYTES: u64 = 256 * 1024;

/// Текст файла настроек или рекордов; файл больше [`MAX_FILE_BYTES`] — ошибка.
pub(crate) fn read_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "файл слишком большой"));
    }
    Ok(text)
}

/// Копия испорченного файла рядом (`*.json.bad`): следующая запись заменит сам файл, а данные
/// из копии ещё можно достать руками.
pub(crate) fn keep_broken(path: &Path) {
    let copy = path.with_extension("json.bad");
    if let Err(error) = std::fs::copy(path, &copy) {
        bevy::log::warn!("Не сохранена копия испорченного файла {}: {error}", path.display());
    }
}

/// Записывает файл целиком через временный рядом, так что прерванная запись, обрыв питания или
/// вторая копия игры не оставляют файл испорченным. У каждой записи свой временный файл; данные
/// доходят до диска до замены (`sync_all`), а после неё на диск уходит и запись каталога.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)?;
    }
    let name = path.file_name().map(|name| name.to_string_lossy()).unwrap_or_default();
    let unique = crate::platform::clock_nanos() ^ NEXT.fetch_add(1, Ordering::Relaxed).rotate_right(16);
    let temporary = path.with_file_name(format!(".{name}.{unique:016x}.tmp"));
    let written = std::fs::File::create(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    #[cfg(unix)]
    if let Some(directory) = path.parent()
        && let Ok(directory) = std::fs::File::open(directory)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

/// Путь к файлу рекордов по значениям переменных окружения. `None`, если каталог не определить.
/// `local_app_data` — `LOCALAPPDATA` Windows: там нет `HOME`, если игру запустили не из Git Bash.
fn records_path_from(
    home: Option<&str>,
    xdg_data_home: Option<&str>,
    local_app_data: Option<&str>,
    macos: bool,
) -> Option<PathBuf> {
    let home = home.filter(|value| !value.is_empty());
    if macos {
        return Some(
            Path::new(home?)
                .join("Library/Application Support/Space Guard")
                .join(FILE_NAME),
        );
    }
    let data = match (xdg_data_home.filter(|value| !value.is_empty()), home) {
        (Some(data), _) => PathBuf::from(data),
        (None, Some(home)) => Path::new(home).join(".local/share"),
        (None, None) => {
            let local = local_app_data.filter(|value| !value.is_empty())?;
            return Some(Path::new(local).join("Space Guard").join(FILE_NAME));
        }
    };
    Some(data.join("space-guard").join(FILE_NAME))
}

/// Имя файла рекордов уровня сложности. Нормальная — прежний `records.json`: рекорды, набранные
/// до появления сложности, становятся рекордами нормальной.
pub fn file_name_for(difficulty: Difficulty) -> &'static str {
    match difficulty {
        Difficulty::Easy => "records-easy.json",
        Difficulty::Normal => FILE_NAME,
        Difficulty::Hard => "records-hard.json",
    }
}

/// Путь к файлу рекордов уровня сложности. `None` — рекорды живут только в памяти.
pub fn records_path_for(difficulty: Difficulty) -> Option<PathBuf> {
    Some(records_path()?.with_file_name(file_name_for(difficulty)))
}

/// Путь к файлу рекордов нормальной сложности на этой системе. `None` — рекорды живут только
/// в памяти. Рядом лежат таблицы других уровней и файл настроек.
pub fn records_path() -> Option<PathBuf> {
    if let Some(directory) = crate::platform::app_data_dir() {
        return Some(directory.join(FILE_NAME));
    }
    let local_app_data = if cfg!(windows) { std::env::var("LOCALAPPDATA").ok() } else { None };
    records_path_from(
        std::env::var("HOME").ok().as_deref(),
        std::env::var("XDG_DATA_HOME").ok().as_deref(),
        local_app_data.as_deref(),
        cfg!(target_os = "macos"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn запись_из_файла_не_дублируется_при_слиянии_и_переименовании() {
        // Время, которое serde_json читает из файла не бит в бит.
        let seconds = f64::from(26.866648_f32);
        let mut table = Records::default();
        table.insert("ROVER", seconds).unwrap();
        let stored = Records::parse(&table.to_json()).unwrap();
        table.merge(&stored);
        assert_eq!(table.records.len(), 1);
        assert_eq!(table.rename("ROVER", "IVAN", seconds, 1), Some(0));
        assert_eq!(table.records.len(), 1);
        assert_eq!(table.records[0].name, "IVAN");
        // Двойная запись в старом файле читается одной строкой.
        let doubled = r#"{"records":[{"name":"ROVER","seconds":26.866647720336914},{"name":"ROVER","seconds":26.86664772033691}]}"#;
        assert_eq!(Records::parse(doubled).unwrap().records.len(), 1);
    }

    fn table_with(count: usize) -> Records {
        let mut table = Records::default();
        for index in 0..count {
            // Времена 100, 90, 80, ...
            table.insert("AAA", 100.0 - 10.0 * index as f64).unwrap();
        }
        table
    }

    #[test]
    fn старый_файл_читается_как_одиночные_забеги() {
        let table = Records::parse(r#"{"last_name":"IVA","records":[{"name":"IVA","seconds":90.5}]}"#).unwrap();
        assert_eq!(table.records[0].players, 1);
        let mut team = table.clone();
        assert_eq!(team.insert_team("SER", 120.0, 2), Some(0));
        let json = team.to_json();
        assert!(json.contains("\"players\": 2"), "{json}");
        let back = Records::parse(&json).unwrap();
        assert_eq!(back.records[0].players, 2);
        assert_eq!(back.records[1].players, 1);
        assert!(!table.to_json().contains("players"), "одиночный рекорд пишется по-старому");
    }

    #[test]
    fn records_are_sorted_from_best() {
        let mut table = Records::default();
        assert_eq!(table.insert("AAA", 30.0), Some(0));
        assert_eq!(table.insert("BBB", 50.0), Some(0));
        assert_eq!(table.insert("CCC", 40.0), Some(1));
        let names: Vec<_> = table.records.iter().map(|record| record.name.as_str()).collect();
        assert_eq!(names, ["BBB", "CCC", "AAA"]);
        assert_eq!(table.best().unwrap().seconds, 50.0);
    }

    #[test]
    fn eleventh_result_pushes_out_the_last() {
        let mut table = table_with(MAX_RECORDS);
        let worst = table.records.last().unwrap().seconds;
        assert_eq!(table.insert("NEW", 55.0), Some(5));
        assert_eq!(table.records.len(), MAX_RECORDS);
        assert!(table.records.iter().all(|record| record.seconds > worst));
        assert_eq!(table.records[5].name, "NEW");
    }

    #[test]
    fn result_worse_than_the_table_is_not_inserted() {
        let mut table = table_with(MAX_RECORDS);
        let before = table.records.clone();
        assert_eq!(table.place_for(1.0), None);
        assert_eq!(table.insert("LOW", 1.0), None);
        assert_eq!(table.records, before);
        // Имя запоминается, даже если результат не попал в таблицу.
        assert_eq!(table.last_name, "LOW");
    }

    #[test]
    fn equal_time_goes_below_the_earlier_one() {
        let mut table = Records::default();
        table.insert("OLD", 60.0);
        assert_eq!(table.insert("NEW", 60.0), Some(1));
    }

    #[test]
    fn unparsable_file_gives_an_error_and_load_gives_empty_table() {
        assert!(Records::parse("не json").is_err());
        let path = std::env::temp_dir().join(format!("space-guard-broken-{}.json", std::process::id()));
        std::fs::write(&path, "{ испорчено").unwrap();
        assert_eq!(Records::load(&path), Records::default());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(Records::load(Path::new("/нет/такого/файла.json")), Records::default());
    }

    #[test]
    fn invalid_entries_are_dropped() {
        let json = r#"{ "last_name": "слишком длинное", "records": [
            { "name": "IVA", "seconds": 187.25 },
            { "name": "TOOLONGNAME", "seconds": 300.0 },
            { "name": "", "seconds": 200.0 },
            { "name": "NEG", "seconds": -5.0 },
            { "name": "SER", "seconds": 250.5 }
        ] }"#;
        let table = Records::parse(json).unwrap();
        let names: Vec<_> = table.records.iter().map(|record| record.name.as_str()).collect();
        assert_eq!(names, ["SER", "IVA"]);
        assert_eq!(table.last_name, DEFAULT_NAME);
    }

    #[test]
    fn name_is_three_letters_or_digits() {
        assert!(is_valid_name("LUN"));
        assert!(is_valid_name("A1b"));
        assert!(is_valid_name("ROVER"));
        assert!(!is_valid_name(""));
        // Сетевой ник — до восьми знаков.
        assert!(is_valid_name("ROVERS"));
        assert!(is_valid_name("SKYPILOT"));
        assert!(!is_valid_name("SKYPILOT1"));
        assert!(!is_valid_name("L N"));
        assert!(!is_valid_name("ЛУН"));
        let mut table = Records::default();
        assert_eq!(table.insert("iva", 10.0), Some(0));
        assert_eq!(table.records[0].name, "IVA");
        assert_eq!(table.insert("??", 10.0), None);
    }

    #[test]
    fn save_and_load_give_the_same_table() {
        let directory = std::env::temp_dir().join(format!("space-guard-records-{}", std::process::id()));
        let path = directory.join("nested").join(FILE_NAME);
        let mut table = table_with(4);
        table.insert("IVA", 187.25);
        table.save(&path).unwrap();
        assert_eq!(Records::load(&path), table);
        // Повторная запись заменяет файл, временного файла не остаётся.
        table.insert("SER", 12.5);
        table.save(&path).unwrap();
        assert_eq!(Records::load(&path), table);
        // Временных файлов не остаётся: в каталоге только таблица.
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn одна_испорченная_строка_не_сбрасывает_таблицу() {
        let json = r#"{ "last_name": 7, "records": [
            { "name": "IVA", "seconds": 187.25 },
            { "name": "SER" },
            { "name": "NID", "seconds": "много" },
            "строка",
            { "name": "LUN", "seconds": 90.0, "players": 2 }
        ] }"#;
        let table = Records::parse(json).unwrap();
        let names: Vec<_> = table.records.iter().map(|record| record.name.as_str()).collect();
        assert_eq!(names, ["IVA", "LUN"]);
        assert_eq!(table.last_name, DEFAULT_NAME);
        assert!(Records::parse("[1, 2]").is_err());
    }

    #[test]
    fn испорченный_файл_остаётся_копией() {
        let directory = std::env::temp_dir().join(format!("space-guard-records-bad-{}", std::process::id()));
        let path = directory.join(FILE_NAME);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&path, "{ испорчено").unwrap();
        assert_eq!(Records::read(&path), None);
        assert_eq!(std::fs::read_to_string(path.with_extension("json.bad")).unwrap(), "{ испорчено");
        std::fs::write(&path, " ".repeat(MAX_FILE_BYTES as usize + 1)).unwrap();
        assert!(read_text(&path).is_err());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn слияние_сохраняет_записи_обеих_таблиц() {
        let mut mine = Records::default();
        mine.insert("AAA", 50.0);
        mine.insert("BBB", 30.0);
        let mut other = Records::default();
        other.insert("AAA", 50.0);
        other.insert("CCC", 40.0);
        mine.merge(&other);
        let names: Vec<_> = mine.records.iter().map(|record| record.name.as_str()).collect();
        assert_eq!(names, ["AAA", "CCC", "BBB"]);
    }

    #[test]
    fn набранное_имя_заменяет_прежнее_в_той_же_строке() {
        let mut table = table_with(3);
        table.last_name = "ROVER".into();
        let place = table.insert("ROVER", 85.0).unwrap();
        assert_eq!(table.rename("ROVER", "iva", 85.0, 1), Some(place));
        assert_eq!(table.records[place].name, "IVA");
        assert_eq!(table.last_name, "IVA");
        assert_eq!(table.records.len(), 4);
        // Записи нет — вставляется заново.
        assert_eq!(table.rename("NOONE", "SER", 200.0, 1), Some(0));
        assert_eq!(table.records[0].name, "SER");
    }

    #[test]
    fn path_depends_on_the_system() {
        assert_eq!(
            records_path_from(Some("/Users/a"), None, None, true),
            Some(PathBuf::from("/Users/a/Library/Application Support/Space Guard/records.json"))
        );
        assert_eq!(
            records_path_from(Some("/home/a"), Some("/data"), None, false),
            Some(PathBuf::from("/data/space-guard/records.json"))
        );
        assert_eq!(
            records_path_from(Some("/home/a"), None, None, false),
            Some(PathBuf::from("/home/a/.local/share/space-guard/records.json"))
        );
        assert_eq!(records_path_from(None, None, None, true), None);
        assert_eq!(records_path_from(None, None, None, false), None);
        // Windows без `HOME`: каталог приложений пользователя. С `HOME` (Git Bash) — прежний путь.
        assert_eq!(
            records_path_from(None, None, Some("/local"), false),
            Some(Path::new("/local").join("Space Guard").join(FILE_NAME))
        );
        assert_eq!(
            records_path_from(Some("/home/a"), None, Some("/local"), false),
            Some(PathBuf::from("/home/a/.local/share/space-guard/records.json"))
        );
    }
}
