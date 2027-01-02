// SPDX-License-Identifier: GPL-3.0-or-later

//! Плагин YaJarvis: внешние Bluetooth-колонки голосом, через ассистента и из карточки в панели.
//! Звук выводит само ядро: в режиме «Передача» оно подхватывает подключённую колонку за несколько секунд.

mod alice;
mod alsa;
mod bt;
mod hub;
mod names;
mod soloist;
mod tee;
mod volume;

use bt::{Bt, Device, Mode};
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json, process};
use names::{Phrase, Pick, Source, pick};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{sync::oneshot, time::timeout};

const STATE: &str = "state.json";
const VOLUMES: &str = "volumes.json";
/// Legacy PR4 name-based volume rows (device name -> volume), pending MAC resolution.
const LEGACY_NAME_VOLUMES: &str = "volumes_legacy_names.json";
const SCAN: Duration = Duration::from_secs(11);
/// Панель ждёт ответа 21 секунду.
const PANEL: Duration = Duration::from_secs(18);
const BUSY: &str = "Я ещё занимаюсь прошлой колонкой. Повторите через полминуты.";
const NEED_SOURCE: &str = "Сначала включите передачу звука. В панели Джарвиса откройте настройки, раздел «Сеть», \
    и выберите для Bluetooth режим «Передача». Это нужно сделать один раз.";

const ALICE_STAYS: &str = "Музыка, которую включила Алиса, остаётся на Станции. Чтобы и она шла сюда, \
    включите «Музыку Алисы» на этой странице.";
const ALICE_OFF: &str = "Музыка Алисы отключена голосом. Чтобы вернуть её на колонку, скажите «Джарвис, режим Яндекс».";
const ALICE_FAILED: &str = "Музыку Алисы на этой Станции перенести не получилось, она остаётся на динамике Станции.";

/// На чём играть. Ядро выводит звук на одну колонку, на все остальные — `tee`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Play {
    group: bool,
    station: bool,
}

impl Play {
    /// Названия совпадают с вариантами настройки `mode` в plugin.json.
    const ALL: [(&str, Self); 4] = [
        ("Только Bluetooth-колонка", Self { group: false, station: false }),
        ("Станция и Bluetooth-колонка", Self { group: false, station: true }),
        ("Группа Bluetooth-колонок", Self { group: true, station: false }),
        ("Группа и Станция", Self { group: true, station: true }),
    ];
    /// Те же режимы для ассистента.
    const TOOL: [&str; 4] = ["speaker", "speaker_and_station", "group", "group_and_station"];

    fn title(self) -> &'static str {
        Self::ALL.iter().find(|(_, p)| *p == self).map_or("", |(t, _)| t)
    }

    fn several(self) -> bool {
        self.group || self.station
    }

    fn place(self, list: &[Device]) -> String {
        let noun = if list.len() > 1 { "колонки" } else { "колонку" };
        format!("{noun} {}{}", titles(list), if self.station { " и Станцию" } else { "" })
    }
}

/// Строка таблицы «Свои названия» в настройках.
#[derive(Clone)]
struct Named {
    phrase: String,
    /// Имя в Bluetooth или MAC.
    device: String,
    delay: u64,
}

#[derive(Clone, Default)]
struct Settings {
    auto_connect: bool,
    follow_volume: bool,
    alice_music: bool,
    station_delay: u64,
    names: Vec<Named>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// Колонки, которые надо возвращать. Пусто после «отключи колонку».
    targets: Vec<String>,
    /// Последняя подключённая: её ждут на «подключи колонку» и после «отключи колонку».
    last: String,
    group: bool,
    station: bool,
    /// Режим, который в последний раз пришёл из настроек. Голосовой действует, пока там не выберут другой.
    chosen: String,
    /// То же для «Музыки Алисы»: что сказали голосом и что было тогда в настройках.
    alice: Option<bool>,
    alice_chosen: Option<bool>,
    /// Громкость, с которой колонки играли, когда повтор за Станцией выключили. С неё начинает
    /// колонка, для которой в volumes.json ещё нет своего уровня.
    held: Option<u8>,
}

impl State {
    fn load() -> Self {
        let raw = std::fs::read(STATE).unwrap_or_default();
        let mut state: Self = serde_json::from_slice(&raw).unwrap_or_default();
        state.targets = state.targets.iter().filter_map(|m| bt::clean_mac(m)).collect();
        state
    }
}

impl Settings {
    fn read(raw: &Map<String, Value>) -> Self {
        let names = raw.get("names").and_then(Value::as_array).into_iter().flatten();
        Self {
            auto_connect: raw.get("auto_connect").and_then(Value::as_bool).unwrap_or(true),
            follow_volume: raw.get("follow_volume").and_then(Value::as_bool).unwrap_or(true),
            alice_music: raw.get("alice_music").and_then(Value::as_bool).unwrap_or(false),
            station_delay: raw.get("station_delay").and_then(Value::as_f64).map_or(tee::LAG, |v| v as u64),
            names: names
                .map(|row| Named {
                    phrase: names::norm(row["phrase"].as_str().unwrap_or("")),
                    device: row["device"].as_str().unwrap_or("").trim().to_owned(),
                    delay: row["delay"].as_f64().unwrap_or(0.0) as u64,
                })
                .filter(|row| !row.device.is_empty())
                .collect(),
        }
    }
}

struct App {
    host: process::HostLink,
    settings: RwLock<Settings>,
    state: Mutex<State>,
    /// Когда проснутся колонки, которые подключил сам плагин, мс Unix-времени.
    waking: Mutex<HashMap<String, u64>>,
    /// Музыку Алисы просили перенести на колонку, но на этой Станции не вышло.
    alice_failed: Mutex<bool>,
    /// Растёт при каждой перемене настроек или режима: пора пересчитать, куда раздавать звук.
    version: AtomicU64,
    /// Последняя применённая громкость колонок (MAC -> percent). Источник истины для панели.
    volumes: Mutex<HashMap<String, u8>>,
    /// Legacy PR4 name-based volume rows, ожидающие сопоставления с MAC по имени устройства.
    legacy_name_volumes: Mutex<Vec<LegacyNameVolume>>,
    /// MAC -> (целевой уровень, тиков рассинхрона после panel.set).
    pending: Mutex<HashMap<String, (u8, u8)>>,
    /// Что-то поменялось, ждать очередной проверки не нужно.
    hurry: tokio::sync::Notify,
    busy: Arc<tokio::sync::Mutex<()>>,
    /// Занято фоновым переподключением: просьбе человека оно уступает сразу.
    background: AtomicBool,
    give_way: tokio::sync::Notify,
}

/// Когда проснётся колонка, подключённая прямо сейчас.
fn wakes_at() -> u64 {
    tee::unix_ms() + tee::SETTLE.as_millis() as u64
}

/// Записать целиком и только владельцу: читатель не увидит половину файла.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
    }
    std::fs::rename(tmp, path)
}

/// Каталог данных плагина виден только владельцу.
fn secure_dir(path: &Path) -> std::io::Result<()> {
    std::fs::set_permissions(path, Permissions::from_mode(0o700))
}

/// Записать целиком: читатель не увидит половину файла.
fn save(path: &str, value: &Value) -> std::io::Result<()> {
    write_private(Path::new(path), value.to_string().as_bytes())
}

fn load_volumes() -> HashMap<String, u8> {
    let raw = std::fs::read(VOLUMES).unwrap_or_default();
    let parsed: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => return HashMap::new(),
    };
    let Some(map) = parsed.as_object() else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (k, v) in map {
        let Some(mac) = bt::clean_mac(k) else { continue };
        let Some(n) = v.as_f64() else { continue };
        if !n.is_finite() {
            continue;
        }
        out.insert(mac, n.round().clamp(0.0, 100.0) as u8);
    }
    out
}

fn save_volumes(volumes: &HashMap<String, u8>) -> std::io::Result<()> {
    let mut keys: Vec<_> = volumes.keys().cloned().collect();
    keys.sort();
    let mut map = serde_json::Map::new();
    for k in keys {
        if let Some(v) = volumes.get(&k) {
            map.insert(k, Value::from(*v as u64));
        }
    }
    save(VOLUMES, &Value::Object(map))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LegacyNameVolume {
    device: String,
    volume: u8,
}

fn norm_name(s: &str) -> String {
    s.trim().to_lowercase()
}

fn load_legacy_name_volumes() -> Vec<LegacyNameVolume> {
    let raw = std::fs::read(LEGACY_NAME_VOLUMES).unwrap_or_default();
    let parsed: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(arr) = parsed.as_array() else { return Vec::new() };
    arr.iter()
        .filter_map(|row| {
            let device = row["device"].as_str().unwrap_or("").trim().to_owned();
            if device.is_empty() || bt::clean_mac(&device).is_some() {
                return None;
            }
            let volume = row["volume"].as_f64().unwrap_or(100.0).clamp(0.0, 100.0) as u8;
            Some(LegacyNameVolume { device, volume })
        })
        .collect()
}

fn save_legacy_name_volumes(rows: &[LegacyNameVolume]) -> std::io::Result<()> {
    let arr: Vec<Value> = rows
        .iter()
        .map(|r| json!({"device": r.device, "volume": r.volume}))
        .collect();
    save(LEGACY_NAME_VOLUMES, &Value::Array(arr))
}

fn mask_mac(mac: &str) -> String {
    let parts: Vec<&str> = mac.rsplit(':').take(2).collect();
    if parts.len() == 2 {
        format!("…:{}:{}", parts[1], parts[0])
    } else {
        "…".into()
    }
}

fn checked_level(v: f64) -> Option<u8> {
    if !v.is_finite() {
        return None;
    }
    Some(v.round().clamp(0.0, 100.0) as u8)
}

/// Колонки для выбора в карточке плагина.
fn options(list: &[Device]) -> Vec<Value> {
    let label = |d: &Device| {
        let note = if d.connected { " · играет" } else if d.known() { " · знакомая" } else { "" };
        json!({"value": d.mac, "label": format!("{}{note}", d.title())})
    };
    list.iter().take(100).map(label).collect()
}

fn titles(list: &[Device]) -> String {
    list.iter().take(5).map(Device::title).collect::<Vec<_>>().join(", ")
}

impl App {
    fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn play(&self) -> Play {
        let state = self.state.lock().unwrap();
        Play { group: state.group, station: state.station }
    }

    fn remember(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.state.lock().unwrap();
        change(&mut state);
        let saved = save(STATE, &json!(*state));
        drop(state);
        self.version.fetch_add(1, Ordering::Relaxed);
        self.hurry.notify_one();
        if let Err(e) = saved {
            eprintln!("bt-speakers: {STATE}: {e}");
        }
    }

    /// Запомнить или забыть громкость, с которой колонки остались после выключения повтора.
    fn hold(&self, level: Option<u8>) {
        if self.state().held != level {
            self.remember(|s| s.held = level);
        }
    }

    /// Переносить ли музыку Алисы: сказанное голосом важнее настройки, пока её не поменяют.
    fn alice_wanted(&self) -> bool {
        self.state().alice.unwrap_or(self.settings.read().unwrap().alice_music)
    }

    /// Музыкой Алисы на колонке пользуются, даже если сейчас переключились на Spotify. Тогда колонку
    /// по-прежнему держим мы: иначе при возврате её пришлось бы занимать заново.
    fn alice_used(&self) -> bool {
        self.settings.read().unwrap().alice_music || self.state().alice == Some(true)
    }

    /// В настройках сменили «Музыку Алисы».
    fn choose_alice(&self) {
        let setting = Some(self.settings.read().unwrap().alice_music);
        if self.state().alice_chosen != setting {
            self.remember(|s| (s.alice, s.alice_chosen) = (None, setting));
        }
    }

    /// Чья музыка идёт на колонку. Отвечаем сразу, а Spotify переключается в фоне: ему нужны секунды.
    async fn choose_music(self: &Arc<Self>, source: Source) -> Result<String, String> {
        let spotify = soloist::installed();
        self.remember(|s| s.alice = Some(source == Source::Alice));
        if source != Source::Alice
            && let Err(e) = alice::pause().await
        {
            eprintln!("bt-speakers: пауза у Алисы: {e}");
        }
        if spotify && source != Source::Jarvis {
            tokio::spawn(async move {
                let done = if source == Source::Spotify { soloist::take_over().await } else { soloist::step_back().await };
                if let Err(e) = done {
                    eprintln!("bt-speakers: {e}");
                }
            });
        }
        Ok(match (source, spotify) {
            (Source::Spotify, true) => "Переключаю на Spotify. Музыка Яндекса на колонку больше не идёт.",
            (Source::Spotify, false) => return Err("Музыку Яндекса на колонку больше не вывожу, но Spotify на этой Станции не нашёл.".into()),
            (Source::Jarvis, _) => "Музыку Яндекса на колонку больше не вывожу.",
            (Source::Alice, _) if self.connected().await => "Готово, на колонку снова идёт музыка Яндекса. Можно включать.",
            (Source::Alice, _) => "Готово. Музыка Яндекса пойдёт на колонку, когда вы её подключите.",
        }
        .into())
    }

    async fn connected(&self) -> bool {
        async { Bt::open().await?.outputs().await }.await.is_ok_and(|list| !list.is_empty())
    }

    async fn say(&self, text: &str) {
        if let Err(e) = self.host.call("say", json!({"text": text}), Duration::from_secs(5)).await {
            eprintln!("bt-speakers: say: {e}");
        }
    }

    /// Найти колонку по сказанному: сначала свои названия, потом похожее имя.
    fn choose(&self, spoken: &str, list: &[Device]) -> Pick<Device> {
        let settings = self.settings.read().unwrap();
        let said = names::norm(spoken);
        let real = settings.names.iter().find(|n| !said.is_empty() && n.phrase == said).map_or(spoken, |n| &n.device);
        if let Some(mac) = bt::clean_mac(real) {
            return list.iter().find(|d| d.mac == mac).map_or(Pick::None, |d| Pick::One(d.clone()));
        }
        if let Some(device) = list.iter().find(|d| d.name == real) {
            return Pick::One(device.clone());
        }
        pick(real, list, |d| d.title())
    }

    /// Занять Bluetooth для просьбы человека. Две просьбы сразу не выполняем.
    async fn take(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        if let Ok(guard) = self.busy.clone().try_lock_owned() {
            return Ok(guard);
        }
        if self.background.load(Ordering::Relaxed) {
            self.give_way.notify_one();
            if let Ok(guard) = timeout(Duration::from_millis(500), self.busy.clone().lock_owned()).await {
                return Ok(guard);
            }
        }
        Err(BUSY.into())
    }

    /// Выполнить долгую работу в фоне. Если она не уложилась в `wait`, вернуть `later`,
    /// а результат потом произнести: у ядра жёсткие таймауты на команды и инструменты.
    async fn run<F>(self: &Arc<Self>, wait: Duration, later: String, work: F) -> Result<String, String>
    where
        F: Future<Output = Result<String, String>> + Send + 'static,
    {
        let guard = self.take().await?;
        let (tx, rx) = oneshot::channel();
        let app = self.clone();
        tokio::spawn(async move {
            let result = work.await;
            drop(guard);
            if let Err(Ok(text) | Err(text)) = tx.send(result) {
                app.say(&text).await;
            }
        });
        match timeout(wait, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Не получилось выполнить команду.".into()),
            Err(_) => Ok(later),
        }
    }

    async fn attach(&self, bt: &Bt, device: &Device) -> Result<String, String> {
        let play = self.play();
        // До подключения: увидев колонку, ядро сразу начнёт на неё играть.
        let _ = alsa::enable().await;
        let connected = bt.outputs().await.is_ok_and(|list| list.contains(&device.mac));
        bt.connect(device, play.group).await?;
        if !connected {
            self.waking.lock().unwrap().insert(device.mac.clone(), wakes_at());
        }
        self.remember(|s| {
            s.targets.retain(|m| play.group && *m != device.mac);
            s.targets.push(device.mac.clone());
            s.last = device.mac.clone();
        });
        let list = if play.group { bt.active().await? } else { vec![device.clone()] };
        Ok(format!("Звук идёт на {}.", play.place(&list)))
    }

    /// Сменить режим. В группу собираем все знакомые колонки, которые ответили.
    async fn switch(self: &Arc<Self>, play: Play, wait: Duration) -> Result<String, String> {
        if bt::mode() != Mode::Source {
            return Err(NEED_SOURCE.into());
        }
        if play.several() {
            alsa::enable().await?;
        }
        let app = self.clone();
        let work = async move {
            app.remember(|s| (s.group, s.station) = (play.group, play.station));
            let bt = Bt::open().await?;
            let mut active = bt.active().await?;
            let mut silent = vec![];
            if play.group {
                for device in bt.known().await? {
                    if active.iter().any(|d| d.mac == device.mac) {
                        continue;
                    }
                    if bt.connect(&device, true).await.is_ok() { active.push(device) } else { silent.push(device) }
                }
            } else if active.len() > 1 {
                let main = app.state().targets.iter().find_map(|m| active.iter().position(|d| d.mac == *m)).unwrap_or(0);
                let main = active.swap_remove(main);
                for device in &active {
                    bt.disconnect(device).await?;
                }
                active = vec![main];
            }
            let mut text = format!("Режим «{}». ", play.title());
            if active.is_empty() {
                text += "Теперь подключите колонку.";
            } else {
                app.remember(|s| s.targets = active.iter().map(|d| d.mac.clone()).collect());
                text += &format!("Звук идёт на {}.", play.place(&active));
            }
            if !silent.is_empty() {
                text += &format!(" Не ответили: {}.", titles(&silent));
            }
            Ok(text)
        };
        self.run(wait, format!("Включаю режим «{}».", play.title()), work).await
    }

    /// Подключить по имени. Пустое имя: последняя или единственная знакомая колонка.
    /// `add`: играть вместе с уже подключёнными.
    async fn connect(self: &Arc<Self>, name: &str, add: bool, wait: Duration) -> Result<String, String> {
        match bt::mode() {
            Mode::Source => {}
            Mode::Sink => return Err(NEED_SOURCE.into()),
            Mode::Off => return Err("На Станции не запущена передача звука по Bluetooth.".into()),
        }
        if add && !self.play().group {
            alsa::enable().await?;
            self.remember(|s| s.group = true);
        }
        let known = Bt::open().await?.known().await?;
        let choice = if name.is_empty() {
            let state = self.state();
            let last = state.targets.first().unwrap_or(&state.last);
            match (known.iter().find(|d| d.mac == *last), known.as_slice()) {
                (Some(d), _) | (None, [d]) => Pick::One(d.clone()),
                (None, []) => return Err("Знакомых колонок пока нет. Включите на колонке режим сопряжения и скажите: найди колонки рядом.".into()),
                _ => Pick::Many(known),
            }
        } else {
            self.choose(name, &known)
        };
        let app = self.clone();
        match choice {
            Pick::One(device) => {
                let later = format!("Подключаю {}.", device.title());
                self.run(wait, later, async move { app.attach(&Bt::open().await?, &device).await }).await
            }
            Pick::Many(list) => Err(format!("Уточните, какую колонку подключить: {}.", titles(&list))),
            Pick::None => {
                let (later, name) = (format!("Ищу рядом колонку {name}. Включите на ней режим сопряжения."), name.to_owned());
                self.run(wait, later, async move {
                    let bt = Bt::open().await?;
                    let found = bt.discover(SCAN, |list| matches!(app.choose(&name, list), Pick::One(_))).await?;
                    match app.choose(&name, &found) {
                        Pick::One(device) => app.attach(&bt, &device).await,
                        Pick::Many(list) => Err(format!("Рядом несколько похожих колонок: {}. Уточните название.", titles(&list))),
                        Pick::None if found.is_empty() => Err(format!("Не нашёл колонку {name}. Проверьте, что на ней включён режим сопряжения.")),
                        Pick::None => Err(format!("Не нашёл колонку {name}. Рядом есть: {}.", titles(&found))),
                    }
                })
                .await
            }
        }
    }

    async fn search(self: &Arc<Self>, wait: Duration) -> Result<String, String> {
        self.run(wait, "Ищу колонки рядом, это займёт секунд десять.".into(), async {
            let found = Bt::open().await?.discover(SCAN, |_| false).await?;
            Ok(if found.is_empty() {
                "Колонок рядом не нашёл. Включите на колонке режим сопряжения и повторите.".into()
            } else {
                format!("Нашёл: {}. Скажите «подключи колонку» и название.", titles(&found))
            })
        })
        .await
    }

    /// Отключить названную колонку или все. None: ни одна колонка не подключена.
    async fn disconnect(self: &Arc<Self>, name: &str, wait: Duration) -> Result<Option<String>, String> {
        let mut active = Bt::open().await?.active().await?;
        if active.is_empty() {
            return Ok(None);
        }
        let mut rest = vec![];
        if active.len() > 1 && !name.is_empty() {
            let device = match self.choose(name, &active) {
                Pick::One(device) => device,
                Pick::Many(list) => return Err(format!("Уточните, какую колонку отключить: {}.", titles(&list))),
                Pick::None => return Err(format!("Колонка {name} не подключена. Сейчас играют: {}.", titles(&active))),
            };
            (active, rest) = active.into_iter().partition(|d| d.mac == device.mac);
        } else if !name.is_empty() {
            // Имя могли и расслышать неверно. Отказываем, только если названа другая знакомая колонка.
            let known = Bt::open().await?.known().await?;
            if matches!(self.choose(name, &known), Pick::One(other) if other.mac != active[0].mac) {
                return Err(format!("Колонка {name} не подключена. Сейчас играет {}.", active[0].title()));
            }
        }
        let (app, later) = (self.clone(), format!("Отключаю {}.", titles(&active)));
        let work = async move {
            // Забываем до отключения, чтобы фоновая проверка не вернула колонку обратно.
            app.remember(|s| s.targets.retain(|m| rest.iter().any(|d| d.mac == *m)));
            let bt = Bt::open().await?;
            for device in &active {
                bt.disconnect(device).await?;
            }
            let place = if rest.is_empty() { "снова на Станции".into() } else { format!("идёт на {}", app.play().place(&rest)) };
            Ok(format!("Отключил {}. Звук {place}.", titles(&active)))
        };
        self.run(wait, later, work).await.map(Some)
    }

    async fn status(&self) -> Result<String, String> {
        let bt = Bt::open().await?;
        let active = bt.active().await?;
        let play = self.play();
        if !active.is_empty() {
            return Ok(match play.several() {
                true => format!("Режим «{}». Звук идёт на {}.", play.title(), play.place(&active)),
                false => format!("Подключена колонка {}.", titles(&active)),
            });
        }
        let known = bt.known().await?;
        Ok(match (bt::mode(), known.is_empty()) {
            (Mode::Source, true) => "Внешняя колонка не подключена. Знакомых колонок пока нет.".into(),
            (Mode::Source, false) => format!("Внешняя колонка не подключена. Знакомые: {}.", titles(&known)),
            _ => format!("Внешняя колонка не подключена. {NEED_SOURCE}"),
        })
    }

    /// Ядро ждёт ответа 2 секунды, а промолчавшую команду разбирает само: «отключи блютуз колонку»
    /// для него значит «выключи Bluetooth». Поэтому на свои фразы отвечаем всегда и вовремя.
    async fn command(self: &Arc<Self>, text: &str) -> Value {
        let ours = match names::parse(text) {
            None => return Value::Null,
            Some(Phrase::Connect { noun, .. }) => noun,
            Some(Phrase::Disconnect { sure, .. }) => sure,
            Some(_) => true,
        };
        match timeout(Duration::from_millis(1700), self.answer(text)).await {
            Ok(value) => value,
            Err(_) if ours => json!("Bluetooth Станции не отвечает. Повторите чуть позже."),
            Err(_) => Value::Null,
        }
    }

    async fn answer(self: &Arc<Self>, text: &str) -> Value {
        // Ошибку произносим сами: если отдать её ядру, фразу «подключи блютуз колонку» оно поймёт
        // как «включи сопряжение с телефоном».
        let answer = |r: Result<String, String>| json!(r.unwrap_or_else(|e| e));
        match names::parse(text) {
            None => Value::Null,
            Some(Phrase::Model) => json!({"passthrough": true}),
            Some(Phrase::Search) => answer(self.search(Duration::ZERO).await),
            Some(Phrase::Status) => answer(self.status().await),
            // Ни колонки, ни Spotify: к нам это не относится, пусть решает ассистент.
            Some(Phrase::Music(_)) if !soloist::installed() && !self.alice_used() && !self.connected().await => Value::Null,
            Some(Phrase::Music(source)) => answer(self.choose_music(source).await),
            Some(Phrase::Play { group, station }) => {
                let play = Play { group, station: station.unwrap_or(self.play().station) };
                answer(self.switch(play, Duration::ZERO).await)
            }
            Some(Phrase::Connect { name, noun: true, add }) => answer(self.connect(&name, add, Duration::ZERO).await),
            // «Подключись к джей би эл»: отвечаем, только если такая колонка действительно есть.
            Some(Phrase::Connect { name, .. }) => {
                let known = async { Bt::open().await?.known().await }.await.unwrap_or_default();
                match self.choose(&name, &known) {
                    Pick::None => Value::Null,
                    _ => answer(self.connect(&name, false, Duration::ZERO).await),
                }
            }
            Some(Phrase::Disconnect { name, sure }) => match self.disconnect(&name, Duration::ZERO).await {
                Ok(Some(text)) => json!(text),
                Ok(None) if !sure => Value::Null,
                Ok(None) => json!("Внешняя колонка и так не подключена."),
                Err(e) => json!(e),
            },
        }
    }

    async fn tool(self: &Arc<Self>, args: &Value) -> Result<Value, String> {
        let name = args["name"].as_str().unwrap_or("").trim();
        // Ядро ждёт инструмент 15 секунд.
        let wait = Duration::from_secs(13);
        match args["action"].as_str().unwrap_or("") {
            "status" => self.status().await,
            "search" => self.search(wait).await,
            "connect" => self.connect(name, false, wait).await,
            "add" => self.connect(name, true, wait).await,
            "music" => match args["source"].as_str().unwrap_or("") {
                "alice" => self.choose_music(Source::Alice).await,
                "spotify" => self.choose_music(Source::Spotify).await,
                "jarvis" => self.choose_music(Source::Jarvis).await,
                _ => Err("Нужен источник".into()),
            },
            "mode" => {
                let index = Play::TOOL.iter().position(|m| args["mode"] == *m).ok_or("Нужен режим")?;
                self.switch(Play::ALL[index].1, wait).await
            }
            "disconnect" => Ok(self.disconnect(name, wait).await?.unwrap_or("Внешняя колонка и так не подключена.".into())),
            other => Err(format!("Неизвестное действие: {other}")),
        }
        .map(Value::from)
    }

    async fn panel(self: &Arc<Self>, request: &Value) -> Result<Value, String> {
        let text = |r: Result<String, String>| json!({"message": r.unwrap_or_else(|e| e)});
        let value = request["value"].as_str().unwrap_or("");
        match (request["action"].as_str().unwrap_or(""), request["step"].as_str().unwrap_or("")) {
            ("status", _) => {
                let status = self.status().await;
                let playing = self.connected().await;
                let wanted = self.alice_wanted();
                let by_voice = self.state().alice == Some(false);
                let more = match playing && matches!(alice::mark(), Ok(Some(_)) | Err(_)) {
                    true if *self.alice_failed.lock().unwrap() => format!(" {ALICE_FAILED}"),
                    true if !wanted && by_voice => format!(" {ALICE_OFF}"),
                    true if !wanted => format!(" {ALICE_STAYS}"),
                    _ => String::new(),
                };
                Ok(text(status.map(|t| t + &more)))
            }
            ("disconnect", _) => {
                let done = self.disconnect("", PANEL).await;
                Ok(text(done.map(|t| t.unwrap_or("Внешняя колонка не подключена.".into()))))
            }
            ("speakers", "") => {
                let known = async { Bt::open().await?.known().await }.await;
                Ok(match known {
                    Err(e) => json!({"message": e}),
                    Ok(list) if list.is_empty() => json!({"message": "Знакомых колонок пока нет. Нажмите «Подключить колонку»."}),
                    Ok(list) => json!({"prompt": {"step": "manage", "type": "select", "label": "Знакомые колонки", "options": options(&list)}}),
                })
            }
            ("speakers", "manage") => {
                let bt = Bt::open().await?;
                let device = bt.known().await?.into_iter().find(|d| d.mac == value).ok_or("Колонка уже не в списке. Откройте его заново.")?;
                let playing = bt.outputs().await.is_ok_and(|list| list.contains(&device.mac));
                let (action, label) = match (playing, self.play().group) {
                    (true, _) => ("off", "Отключить"),
                    (false, true) => ("on", "Добавить в группу"),
                    (false, false) => ("on", "Подключить"),
                };
                let choices = [(action, label), ("forget", "Забыть колонку")];
                let choices = choices.map(|(a, l)| json!({"value": format!("{a} {}", device.mac), "label": l}));
                Ok(json!({"prompt": {"step": "do", "type": "select", "label": device.title(), "options": choices}}))
            }
            ("speakers", "do") => {
                let (action, mac) = value.split_once(' ').ok_or("Действие не выбрано")?;
                let done = match action {
                    "on" => self.connect(mac, false, PANEL).await,
                    "off" => self.disconnect(mac, PANEL).await.map(|t| t.unwrap_or("Колонка и так не подключена.".into())),
                    "forget" => self.forget(mac.to_owned()).await,
                    _ => Err("Неизвестное действие".into()),
                };
                Ok(text(done))
            }
            ("connect", "") => {
                if bt::mode() != Mode::Source {
                    return Ok(json!({"message": NEED_SOURCE}));
                }
                let _guard = match self.take().await {
                    Ok(guard) => guard,
                    Err(e) => return Ok(json!({"message": e})),
                };
                let found = async { Bt::open().await?.discover(SCAN, |_| false).await }.await;
                match found {
                    Err(e) => Ok(json!({"message": e})),
                    Ok(list) if list.is_empty() => {
                        Ok(json!({"message": "Колонок рядом не нашлось. Включите на колонке режим сопряжения и повторите."}))
                    }
                    Ok(list) => {
                        Ok(json!({"prompt": {"step": "pick", "type": "select", "label": "Какую колонку подключить?", "options": options(&list)}}))
                    }
                }
            }
            ("connect", "pick") => {
                let mac = bt::clean_mac(value).ok_or("Колонка не выбрана")?;
                let app = self.clone();
                let work = async move {
                    let bt = Bt::open().await?;
                    let device = bt.devices().await?.into_iter().find(|d| d.mac == mac).ok_or("Колонка уже недоступна. Повторите поиск.")?;
                    app.attach(&bt, &device).await
                };
                Ok(text(self.run(PANEL, "Подключение продолжается, результат скажу голосом.".into(), work).await))
            }
            _ => Err("Неизвестное действие".into()),
        }
    }

    async fn forget(self: &Arc<Self>, mac: String) -> Result<String, String> {
        let app = self.clone();
        self.run(PANEL, "Забываю колонку.".into(), async move {
            let bt = Bt::open().await?;
            let device = bt.known().await?.into_iter().find(|d| d.mac == mac).ok_or("Этой колонки уже нет в списке.")?;
            app.remember(|s| s.targets.retain(|m| *m != mac));
            bt.forget(&device).await?;
            Ok(format!("Забыл {}. Чтобы вернуть её, включите на ней режим сопряжения.", device.title()))
        })
        .await
    }

    /// Возвращает колонки после перезагрузки Станции или обрыва. Не ищет и не сопрягает:
    /// в фоне трогаем только те колонки, которые уже подключал человек.
    async fn keep(self: Arc<Self>) {
        const START: u64 = 20;
        let mut pause = START;
        loop {
            tokio::time::sleep(Duration::from_secs(pause)).await;
            let state = self.state();
            if state.targets.is_empty() || !self.settings.read().unwrap().auto_connect || bt::mode() != Mode::Source {
                pause = START;
                continue;
            }
            let Ok(_guard) = self.busy.try_lock() else { continue };
            self.background.store(true, Ordering::Relaxed);
            let attempt = async {
                let bt = Bt::open().await?;
                let playing = bt.outputs().await?;
                if !state.group && !playing.is_empty() {
                    return Ok(());
                }
                // Колонку могли забыть в панели ядра. Остальных из группы это не касается.
                let mut known = bt.known().await?;
                known.retain(|d| state.targets.contains(&d.mac) && !playing.contains(&d.mac));
                if known.is_empty() && state.targets.iter().any(|m| !playing.contains(m)) {
                    return Err("колонка больше не сопряжена".into());
                }
                let mut result = Ok(());
                for device in &known {
                    result = result.and(bt.link(device).await);
                }
                result
            };
            // Выключенную колонку зовём всё реже: каждый вызов на секунды занимает общую с Wi-Fi антенну.
            pause = tokio::select! {
                done = attempt => if Result::<(), String>::is_ok(&done) { START } else { (pause * 2).min(300) },
                _ = self.give_way.notified() => START,
            };
            self.background.store(false, Ordering::Relaxed);
        }
    }
}

impl App {
    /// В настройках выбрали другой режим.
    fn choose_mode(self: &Arc<Self>, settings: &Map<String, Value>) {
        let chosen = settings.get("mode").and_then(Value::as_str).unwrap_or("");
        let Some((title, play)) = Play::ALL.into_iter().find(|(t, _)| *t == chosen) else { return };
        if self.state().chosen == title {
            return;
        }
        self.remember(|s| s.chosen = title.into());
        if self.play() == play {
            return;
        }
        let app = self.clone();
        tokio::spawn(async move {
            // Прошлое подключение могло ещё не закончиться.
            for _ in 0..30 {
                match app.switch(play, Duration::from_secs(120)).await {
                    Err(e) if e == BUSY => tokio::time::sleep(Duration::from_secs(2)).await,
                    Err(e) => return app.say(&e).await,
                    Ok(_) => return,
                }
            }
            app.say(BUSY).await;
        });
    }

    /// «Алиса, переключи музыку на Яндекс Музыку»: сама она не знает, куда идёт её музыка, поэтому слушаем и мы.
    /// Отвечает на это она, а мы молчим.
    async fn listen(self: Arc<Self>) {
        let mut phrases = alice::Phrases::new();
        loop {
            tokio::time::sleep(Duration::from_millis(150)).await;
            // Кто музыкой Алисы на колонке не пользуется, тому её журнал читать незачем.
            if !self.settings.read().unwrap().alice_music && self.state().alice.is_none() {
                phrases.skip();
                continue;
            }
            for phrase in phrases.next() {
                if let Some(Phrase::Music(source)) = names::parse(&phrase)
                    && let Err(e) = self.choose_music(source).await
                {
                    eprintln!("bt-speakers: {e}");
                }
            }
        }
    }

    /// Повторяет громкость Станции на внешней колонке. Пишем только при переменах, поэтому
    /// громкость, выставленную кнопками самой колонки, не сбиваем.
    async fn follow(self: Arc<Self>) {
        let mut link: Option<Bt> = None;
        let mut done: Option<(Vec<(String, u32)>, u8, bool)> = None;
        let mut known: Vec<(String, u32)> = Vec::new();
        let mut was_follow: Option<bool> = None;
        let mut shared = None;
        let mut hub: Option<std::process::Child> = None;
        let mut soloist = soloist::leaves_to_alice();
        let (mut tick, mut source, mut alice) = (0u32, false, None);
        // Когда проснётся каждая подключённая колонка. Те, что были до запуска плагина, давно не спят.
        let mut awake: HashMap<(String, u32), u64> = HashMap::new();
        loop {
            let _ = timeout(Duration::from_millis(if done.is_some() { 500 } else { 1000 }), self.hurry.notified()).await;
            let bt = match link.take() {
                Some(bt) => bt,
                None => match Bt::open().await {
                    Ok(bt) => bt,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        continue;
                    }
                },
            };
            // При ошибке соединение не возвращаем: в следующий раз откроется новое.
            let Ok(links) = bt.links().await else {
                done = None;
                continue;
            };
            let bt = link.insert(bt);
            if tick % 5 == 0 {
                source = bt::mode() == Mode::Source;
                // «Алиса, режим Спотифай» и «Алиса, режим Яндекс»: Soloist переключили без нас.
                let now = soloist::leaves_to_alice();
                if now != soloist
                    && let (Some(alice), Some(_)) = (now, soloist)
                    && alice != self.alice_wanted()
                    && (!alice || self.state().alice.is_some())
                {
                    self.remember(|s| s.alice = Some(alice));
                }
                soloist = now;
            }
            // Без внешней колонки звук Алисы не трогаем совсем.
            if links.is_empty() || !source || !self.alice_used() {
                alice = None;
            } else if tick % 5 == 0 || alice.is_none() {
                alice = Some(alice::mark());
            }
            tick = tick.wrapping_add(1);
            let first = shared.is_none();
            awake.retain(|link, _| links.contains(link));
            for link in &links {
                awake.entry(link.clone()).or_insert_with(|| {
                    let ours = self.waking.lock().unwrap().remove(&link.0);
                    ours.unwrap_or_else(|| if first { 0 } else { wakes_at() })
                });
            }
            let now = Some((links.clone(), source, self.version.load(Ordering::Relaxed), alice.clone()));
            if hub.as_mut().is_some_and(|h| !matches!(h.try_wait(), Ok(None))) {
                eprintln!("bt-speakers: держатель колонки остановился, запускаю заново");
                hub = alice::hub().ok();
            }
            if now != shared {
                self.share(bt, &awake, source).await;
                let moved = match &alice {
                    Some(Ok(Some(mark))) if self.alice_wanted() => alsa::enable_alice(mark).await,
                    Some(Err(e)) => {
                        alsa::disable_alice().await;
                        Err(e.clone())
                    }
                    _ => {
                        alsa::disable_alice().await;
                        Ok(())
                    }
                };
                match (&moved, &alice) {
                    (Ok(()), Some(Ok(Some(_)))) => hub = hub.or_else(|| alice::hub().ok()),
                    _ => {
                        if let Some(mut hub) = hub.take() {
                            let _ = hub.kill();
                            let _ = hub.wait();
                        }
                    }
                }
                if let Err(e) = &moved {
                    eprintln!("bt-speakers: музыка Алисы остаётся на Станции: {e}");
                }
                *self.alice_failed.lock().unwrap() = moved.is_err();
                shared = now;
            }

            let settings = self.settings.read().unwrap().clone();
            let play = self.play();
            let follow = settings.follow_volume && play.station;
            let first_tick = was_follow.is_none();
            let went_false = was_follow == Some(true) && !follow;

            if follow {
                self.hold(None);
                if links.is_empty() {
                    done = None;
                    known.clear();
                } else {
                    let Some(level) = volume::station().await else { continue };
                    let now = Some((links.clone(), level, true));
                    if now != done {
                        match bt.set_volume(level).await {
                            Ok(()) => done = now,
                            Err(e) => {
                                eprintln!("bt-speakers: громкость: {e}");
                                tokio::time::sleep(Duration::from_secs(5)).await;
                            }
                        }
                    }
                    known = links.clone();
                }
                was_follow = Some(true);
                continue;
            }

            // follow=false: меняем только Volume (BlueALSA PCM).
            if went_false {
                // Громкость не меняем; существующие links засеем фактическим значением ниже.
                let before = done.take().map(|(_, level, _)| level);
                let level = if before.is_some() { before } else { volume::station().await };
                self.hold(level);
            }
            was_follow = Some(false);

            let Ok(snap) = bt.snapshot().await else { continue };
            let mut changed = false;
            let mut retry: HashSet<String> = HashSet::new();

            // Одноразовое сопоставление legacy PR4 name-based строк (без MAC) с именами устройств.
            let mut name_matched: HashMap<String, u8> = HashMap::new();
            if !self.legacy_name_volumes.lock().unwrap().is_empty() {
                if let Ok(devices) = bt.devices().await {
                    let pairs: Vec<(String, String)> =
                        devices.into_iter().map(|d| (d.mac.clone(), d.name.clone())).collect();
                    let mut pending_names = self.legacy_name_volumes.lock().unwrap();
                    let mut volumes_guard = self.volumes.lock().unwrap();
                    let (pending_changed, matched) =
                        resolve_legacy_name_rows(&mut pending_names, &volumes_guard, &pairs);
                    let mut inserted: Vec<String> = Vec::new();
                    for (_, mac, level) in &matched {
                        if !volumes_guard.contains_key(mac) {
                            volumes_guard.insert(mac.clone(), *level);
                            inserted.push(mac.clone());
                        }
                    }
                    let vol_snap = if !inserted.is_empty() { Some(volumes_guard.clone()) } else { None };
                    let mut save_ok = true;
                    if let Some(snap) = vol_snap {
                        if let Err(e) = save_volumes(&snap) {
                            eprintln!("bt-speakers: {VOLUMES}: {e}");
                            // откат in-memory вставок, чтобы не удалить pending как "уже есть"
                            for mac in &inserted {
                                volumes_guard.remove(mac);
                            }
                            save_ok = false;
                        }
                    }
                    drop(volumes_guard);

                    // Удаляем pending только после durable-save per-MAC (иначе потеряется миграция).
                    let mut pending_removed = pending_changed;
                    if save_ok && !matched.is_empty() {
                        let keys: std::collections::HashSet<String> =
                            matched.iter().map(|(k, _, _)| k.clone()).collect();
                        pending_names.retain(|r| !keys.contains(&norm_name(&r.device)));
                        pending_removed = true;
                    }
                    let pending_snap = if pending_removed { Some(pending_names.clone()) } else { None };
                    drop(pending_names);
                    if let Some(snap) = pending_snap {
                        if let Err(e) = save_legacy_name_volumes(&snap) {
                            eprintln!("bt-speakers: {LEGACY_NAME_VOLUMES}: {e}");
                        }
                    }
                    // Применяем в текущем тике только то, что durable-записано.
                    if save_ok {
                        for (_, mac, level) in matched {
                            name_matched.insert(mac, level);
                        }
                    }
                }
            }

            for link in &links {
                let Some(info) = snap.iter().find(|p| p.mac == link.0) else { continue };
                let is_new = first_tick || !known.contains(link);

                if is_new {
                    let mut saved = self.volumes.lock().unwrap().get(&link.0).copied();
                    if saved.is_none() {
                        if let Some(level) = name_matched.get(&link.0).copied() {
                            // Legacy PR4 name-based row (одноразово сопоставлено по имени).
                            self.volumes.lock().unwrap().insert(link.0.clone(), level);
                            changed = true;
                            saved = Some(level);
                        } else if let Some(held) = self.state().held {
                            // Своего уровня ещё нет: начинаем с громкости, которая была при выключении повтора.
                            self.volumes.lock().unwrap().insert(link.0.clone(), held);
                            changed = true;
                            saved = Some(held);
                        } else if settings.follow_volume && !play.station {
                            // D3: свежий старт в BT-only при follow_volume=true (sync желаема, но
                            // неактивна) — один раз сидируем held громкостью Станции, чтобы BT
                            // стартовал на привычном уровне; дальше громкость независима.
                            // (held здесь None: ветка Some(held) выше уже бы сработала.)
                            if let Some(level) = volume::station().await {
                                self.hold(Some(level));
                                self.volumes.lock().unwrap().insert(link.0.clone(), level);
                                changed = true;
                                saved = Some(level);
                            }
                        }
                    }
                    if let Some(saved) = saved {
                        if info.percent != saved {
                            {
                                let mut pending = self.pending.lock().unwrap();
                                pending.insert(link.0.clone(), (saved, 0));
                            }
                            let mut one = HashMap::new();
                            one.insert(link.0.clone(), saved);
                            let res = bt.set_volume_each(&one).await;
                            if let Err(e) = res {
                                eprintln!("bt-speakers: громкость: {e}");
                                let mut pending = self.pending.lock().unwrap();
                                if pending.get(&link.0).map(|(t, _)| *t) == Some(saved) {
                                    pending.remove(&link.0);
                                }
                                retry.insert(link.0.clone());
                            }
                            // при успехе pending снимет follow-loop, когда увидит target
                        }
                    } else {
                        self.volumes.lock().unwrap().insert(link.0.clone(), info.percent);
                        changed = true;
                    }
                } else {
                    // Существующая колонка: внешние кнопки меняют фактическую громкость.
                    enum P { Done, Wait, Mismatch, None }
                    let pstate = {
                        let mut pending = self.pending.lock().unwrap();
                        match pending.get(&link.0).copied() {
                            Some((target, _)) if info.percent == target => {
                                pending.remove(&link.0);
                                P::Done
                            }
                            Some((target, seen)) if seen < 3 => {
                                pending.insert(link.0.clone(), (target, seen + 1));
                                P::Wait
                            }
                            Some(_) => {
                                pending.remove(&link.0);
                                P::Mismatch
                            }
                            Option::None => P::None,
                        }
                    };
                    match pstate {
                        P::Done | P::Wait => {
                            // Done: volumes уже содержит target. Wait: игнорируем stale snapshot.
                        }
                        P::Mismatch => {
                            // Повторный рассинхрон — считаем внешним изменением.
                            let prev = self.volumes.lock().unwrap().get(&link.0).copied();
                            if prev != Some(info.percent) {
                                self.volumes.lock().unwrap().insert(link.0.clone(), info.percent);
                                changed = true;
                            }
                        }
                        P::None => {
                            let prev = self.volumes.lock().unwrap().get(&link.0).copied();
                            if prev.is_none() {
                                let seed = name_matched
                                    .get(&link.0)
                                    .copied()
                                    .or_else(|| self.state().held);
                                if let Some(level) = seed {
                                    // Миграция/дефолт без per-MAC: применяем к уже подключённой колонке.
                                    self.volumes.lock().unwrap().insert(link.0.clone(), level);
                                    changed = true;
                                    if info.percent != level {
                                        {
                                            let mut pending = self.pending.lock().unwrap();
                                            pending.insert(link.0.clone(), (level, 0));
                                        }
                                        let mut one = HashMap::new();
                                        one.insert(link.0.clone(), level);
                                        if let Err(e) = bt.set_volume_each(&one).await {
                                            eprintln!("bt-speakers: громкость: {e}");
                                            let mut pending = self.pending.lock().unwrap();
                                            if pending.get(&link.0).map(|(t, _)| *t) == Some(level) {
                                                pending.remove(&link.0);
                                            }
                                            retry.insert(link.0.clone());
                                        }
                                    }
                                } else {
                                    self.volumes.lock().unwrap().insert(link.0.clone(), info.percent);
                                    changed = true;
                                }
                            } else if prev != Some(info.percent) {
                                self.volumes.lock().unwrap().insert(link.0.clone(), info.percent);
                                changed = true;
                            }
                        }
                    }
                }
            }
            if changed {
                let snapshot = self.volumes.lock().unwrap().clone();
                if let Err(e) = save_volumes(&snapshot) {
                    eprintln!("bt-speakers: {VOLUMES}: {e}");
                }
            }

            // Убираем состояние пропавших колонок.
            let linked: std::collections::HashSet<String> = links.iter().map(|(m, _)| m.clone()).collect();
            self.pending.lock().unwrap().retain(|mac, _| linked.contains(mac));

            known = links.into_iter().filter(|(m, _)| !retry.contains(m)).collect();
        }
    }
    /// Сказать `tee`, куда раздавать звук. Через него играет и единственная колонка: если она пропадёт,
    /// музыку подхватит Станция.
    async fn share(&self, bt: &Bt, awake: &HashMap<(String, u32), u64>, source: bool) {
        let play = self.play();
        if source {
            // Не вышло — одна колонка играет, как без плагина.
            let _ = alsa::enable().await;
        } else {
            alsa::disable().await;
        }
        if !source {
            let _ = std::fs::remove_file(alsa::ROUTE);
            return;
        }
        let mut links: Vec<_> = awake.iter().map(|((mac, _), settled)| (mac, *settled)).collect();
        links.sort();
        let devices = bt.devices().await.unwrap_or_default();
        let settings = self.settings.read().unwrap();
        let mut outputs = vec![];
        if play.station && !links.is_empty() {
            outputs.push(tee::Output { device: tee::STATION.into(), delay: settings.station_delay });
        }
        // Без группы колонка одна, но её сдвиг нужен, чтобы подстроить под неё Станцию.
        if play.group || links.len() == 1 {
            outputs.extend(links.iter().map(|&(mac, _)| {
                let name = devices.iter().find(|d| d.mac == *mac).map(Device::title).unwrap_or_default();
                let same = |n: &&Named| bt::clean_mac(&n.device).map_or(n.device == name, |m| m == *mac);
                tee::Output { device: mac.clone(), delay: settings.names.iter().find(same).map_or(0, |n| n.delay) }
            }));
        }
        if let Err(e) = save(alsa::ROUTE, &json!(tee::Route {
            lag: settings.station_delay,
            pid: std::process::id(),
            outputs,
            alice_off: !self.alice_wanted(),
            settled: links.iter().map(|&(mac, at)| (mac.clone(), at)).collect(),
        })) {
            eprintln!("bt-speakers: {}: {e}", alsa::ROUTE);
        }
    }

    /// Перед удалением плагина: вернуть Станции её настройку, а колонкам полную громкость.
    async fn release(&self) {
        // Повтор громкости ещё идёт: сбросить режим и held до полной громкости.
        {
            let mut settings = self.settings.write().unwrap();
            settings.alice_music = false;
            settings.follow_volume = false;
        }
        self.remember(|s| (s.group, s.station, s.held) = (false, false, None));
        self.remember(|s| s.alice = Some(false));
        alsa::disable_alice().await;
        let _ = std::fs::remove_file(alsa::ROUTE);
        alsa::disable().await;
        if let Ok(bt) = Bt::open().await {
            let _ = bt.set_volume(100).await;
        }
    }
}

struct Speakers(Arc<App>);

/// Строка legacy-настройки «Своя громкость колонки» (PR 4 / main 1.2.1).
fn legacy_volume_rows(raw: &Map<String, Value>) -> Vec<(String, u8)> {
    raw.get("volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let device = row["device"].as_str().unwrap_or("").trim().to_owned();
            if device.is_empty() {
                return None;
            }
            let volume = row["volume"].as_f64().unwrap_or(100.0).clamp(0.0, 100.0) as u8;
            Some((device, volume))
        })
        .collect()
}

/// Общая ручная громкость из legacy-настройки PR 4 (0..100), если она есть.
fn legacy_volume(raw: &Map<String, Value>) -> Option<u8> {
    raw.get("volume").and_then(Value::as_f64).map(|v| v.clamp(0.0, 100.0) as u8)
}

/// Возвращает (новый held, изменились ли volumes, pending name-rows для name-based legacy).
fn migrate_legacy_values(
    raw: &Map<String, Value>,
    held: Option<u8>,
    volumes: &mut HashMap<String, u8>,
) -> (Option<u8>, bool, Vec<LegacyNameVolume>) {
    // 100 — значение по умолчанию/«не трогали» (UNTOUCHED в main 1.2.1): не навязываем.
    let new_held = if held.is_none() {
        legacy_volume(raw).filter(|v| *v != 100)
    } else {
        None
    };
    let mut changed = false;
    let mut name_rows = Vec::new();
    for (device, level) in legacy_volume_rows(raw) {
        if let Some(mac) = bt::clean_mac(&device) {
            if !volumes.contains_key(&mac) {
                volumes.insert(mac, level);
                changed = true;
            }
        } else {
            // Имя без MAC: отложим до появления устройства с совпадающим именем.
            name_rows.push(LegacyNameVolume { device, volume: level });
        }
    }
    (new_held, changed, name_rows)
}

/// Добавить name-based legacy строки в pending без дублей (по нормализованному имени).
fn merge_legacy_name_rows(pending: &mut Vec<LegacyNameVolume>, rows: Vec<LegacyNameVolume>) -> bool {
    let mut changed = false;
    for row in rows {
        let key = norm_name(&row.device);
        if key.is_empty() {
            continue;
        }
        if pending.iter().any(|p| norm_name(&p.device) == key) {
            continue;
        }
        pending.push(row);
        changed = true;
    }
    changed
}

/// Сопоставить pending name-based legacy строки с известными устройствами (без клоббера per-MAC).
/// Строки с уже существующим per-MAC удаляются сразу. Строки без per-MAC НЕ удаляются:
/// вызывающий должен durable-записать volumes.json и только потом удалить их (иначе миграция
/// потеряется для known-but-not-linked устройства).
/// Возвращает (pending изменился, совпадения (имя-ключ, MAC, level) для MAC без per-MAC).
fn resolve_legacy_name_rows(
    pending: &mut Vec<LegacyNameVolume>,
    volumes: &HashMap<String, u8>,
    devices: &[(String, String)],
) -> (bool, Vec<(String, String, u8)>) {
    let mut changed = false;
    let mut apply = Vec::new();
    let mut i = 0;
    while i < pending.len() {
        let key = norm_name(&pending[i].device);
        let matched = devices.iter().find(|(_, name)| {
            let n = norm_name(name);
            !n.is_empty() && n == key
        });
        if let Some((mac, _)) = matched {
            if volumes.contains_key(mac) {
                pending.remove(i); // per-MAC уже есть — безопасно удалить (no-clobber)
                changed = true;
                continue;
            }
            // no-per-MAC: не удаляем pending до durable-save volumes.json
            apply.push((key, mac.clone(), pending[i].volume));
            i += 1;
            continue;
        }
        i += 1;
    }
    (changed, apply)
}

impl App {
    /// Перенести legacy-настройки PR 4 (volume/volumes из plugins.json) в модель B.
    /// Источник: core отдаёт сохранённые ключи в init.settings/configure даже без их объявления
    /// в манифесте (settings_of копирует все сохранённые значения). Не затирает уже заданные
    /// новые значения (volumes.json/held).
    fn migrate_legacy_settings(&self, raw: &Map<String, Value>) {
        let held = self.state().held;
        let mut volumes = self.volumes.lock().unwrap();
        let (new_held, changed, name_rows) = migrate_legacy_values(raw, held, &mut volumes);
        let snapshot = if changed { Some(volumes.clone()) } else { None };
        drop(volumes);
        if let Some(snapshot) = snapshot {
            if let Err(e) = save_volumes(&snapshot) {
                eprintln!("bt-speakers: {VOLUMES}: {e}");
            }
        }

        if !name_rows.is_empty() {
            let mut pending = self.legacy_name_volumes.lock().unwrap();
            if merge_legacy_name_rows(&mut pending, name_rows) {
                let snap = pending.clone();
                drop(pending);
                if let Err(e) = save_legacy_name_volumes(&snap) {
                    eprintln!("bt-speakers: {LEGACY_NAME_VOLUMES}: {e}");
                }
            }
        }

        if let Some(level) = new_held {
            self.remember(|s| {
                if s.held.is_none() {
                    s.held = Some(level);
                }
            });
        }
    }

    async fn render_controls(self: &Arc<Self>) -> Result<Value, String> {
        let settings = self.settings.read().unwrap().clone();
        let play = self.play();
        let bt = Bt::open().await?;
        let links = bt.links().await?;
        if (settings.follow_volume && play.station) || links.is_empty() {
            return Ok(json!({"controls": []}));
        }
        let mut snap = bt.snapshot().await?;
        snap.sort_by(|a, b| a.mac.cmp(&b.mac));
        let volumes = self.volumes.lock().unwrap().clone();
        let mut controls = Vec::new();
        if play.group {
            // Первая по MAC колонка из snapshot; иначе сохранённый уровень первой по MAC.
            let mut macs: Vec<String> = links.iter().map(|(m, _)| m.clone()).collect();
            macs.sort();
            let value = macs
                .iter()
                .find_map(|mac| snap.iter().find(|p| p.mac == *mac).map(|p| p.percent))
                .or_else(|| macs.first().and_then(|mac| volumes.get(mac).copied()));
            if let Some(value) = value {
                controls.push(json!({
                    "id": "group",
                    "label": "Громкость группы",
                    "value": value,
                    "min": 0,
                    "max": 100,
                    "step": 5,
                    "unit": "%"
                }));
            }
        } else {
            let devices = bt.devices().await.unwrap_or_default();
            let mut macs: Vec<String> = links.into_iter().map(|(m, _)| m).collect();
            macs.sort();
            for mac in macs {
                let value = snap
                    .iter()
                    .find(|p| p.mac == mac)
                    .map(|p| p.percent)
                    .or_else(|| volumes.get(&mac).copied());
                let Some(value) = value else { continue };
                let name = devices
                    .iter()
                    .find(|d| d.mac == mac)
                    .map(|d| d.name.clone())
                    .unwrap_or_default();
                let label = if name.is_empty() { mask_mac(&mac) } else { name };
                controls.push(json!({
                    "id": mac,
                    "label": label,
                    "value": value,
                    "min": 0,
                    "max": 100,
                    "step": 5,
                    "unit": "%"
                }));
            }
        }
        Ok(json!({"controls": controls}))
    }

    async fn set_control(self: &Arc<Self>, params: &Value) -> Result<Value, String> {
        let settings = self.settings.read().unwrap().clone();
        if settings.follow_volume && self.play().station {
            return Err("Громкость синхронизируется со Станцией: выключите «Громкость как у Станции» (в смешанном режиме)".into());
        }
        let id = params.get("id").and_then(Value::as_str).ok_or("Нужен id")?;
        let value = params.get("value").and_then(Value::as_f64).ok_or("Нужно значение")?;
        let level = checked_level(value).ok_or("Некорректное значение")?;

        let play = self.play();
        let bt = Bt::open().await?;
        let links = bt.links().await?;
        let targets: Vec<String> = if id == "group" && play.group {
            if links.is_empty() {
                return Err("Нет подключённых колонок".into());
            }
            links.into_iter().map(|(m, _)| m).collect()
        } else {
            let mac = bt::clean_mac(id).ok_or("Неизвестная колонка")?;
            if !links.iter().any(|(m, _)| m == &mac) {
                return Err("Колонка не подключена".into());
            }
            vec![mac]
        };

        {
            let mut pending = self.pending.lock().unwrap();
            for mac in &targets {
                pending.insert(mac.clone(), (level, 0));
            }
        }

        let levels: HashMap<String, u8> = targets.iter().map(|m| (m.clone(), level)).collect();
        let apply = match timeout(Duration::from_millis(1500), bt.set_volume_each(&levels)).await {
            Ok(r) => r,
            Err(_) => Err("Таймаут установки громкости".into()),
        };

        if apply.is_ok() {
            let mut volumes = self.volumes.lock().unwrap();
            let mut changed = false;
            for mac in &targets {
                if volumes.get(mac).copied() != Some(level) {
                    volumes.insert(mac.clone(), level);
                    changed = true;
                }
            }
            let snapshot = if changed { Some(volumes.clone()) } else { None };
            drop(volumes);
            if let Some(snapshot) = snapshot {
                if let Err(e) = save_volumes(&snapshot) {
                    eprintln!("bt-speakers: {VOLUMES}: {e}");
                }
            }
            // pending не снимаем: follow-loop снимет, когда увидит целевое значение,
            // чтобы stale snapshot не перезаписал выбор (гонка pending/snapshot).
        } else {
            let mut pending = self.pending.lock().unwrap();
            for mac in &targets {
                if pending.get(mac).map(|(t, _)| *t) == Some(level) {
                    pending.remove(mac);
                }
            }
        }

        apply?;
        self.render_controls().await
    }
}

impl Plugin for Speakers {
    fn stop(&self) {
        // Выключение плагина в панели — это shutdown, а не uninstall. Без снятия подмены
        // ядро продолжает играть в `tee`, а звук часто остаётся на динамике Станции.
        alsa::disable_sync();
    }

    fn tools(&self) -> Vec<Value> {
        vec![json!({
            "type": "function",
            "name": "bluetooth_speaker",
            "description": "Внешние Bluetooth-колонки, на которые эта Станция выводит звук: поиск рядом, подключение, \
                отключение, состояние и режим (одна колонка, вместе со Станцией, группа колонок). Громкость внешней колонки повторяет громкость Станции: чтобы её изменить, \
                меняй громкость Станции. Не для подключения телефона к Станции и не для других Станций в доме.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "search", "connect", "add", "disconnect", "mode", "music"],
                        "description": "status — что подключено и какие колонки знакомы; search — найти рядом; connect — подключить или переключиться; add — добавить колонку к уже играющим; disconnect — отключить колонку или, без name, вернуть звук на Станцию; mode — сменить режим; music — выбрать, чья музыка идёт на колонку"
                    },
                    "name": {
                        "type": "string",
                        "description": "Для connect, add и disconnect: название колонки, как его назвал пользователь. Для connect пусто — последняя подключённая, для disconnect пусто — все."
                    },
                    "mode": {
                        "type": "string",
                        "enum": Play::TOOL,
                        "description": "Для mode: speaker — играет только одна Bluetooth-колонка; speaker_and_station — она и сама Станция; group — все знакомые Bluetooth-колонки вместе; group_and_station — они и Станция"
                    },
                    "source": {
                        "type": "string",
                        "enum": ["alice", "spotify", "jarvis"],
                        "description": "Для music: spotify — полностью перейти на Spotify, музыка Алисы замолкает («переключи музыку на Spotify», «режим Спотифай» — без названия песни); alice — вернуться к музыке Алисы, Spotify замолкает («переключи музыку на Яндекс Музыку», «режим Яндекс»); jarvis — только отключить музыку Алисы на колонке. Не для просьбы включить песню"
                    }
                },
                "required": ["action"]
            }
        })]
    }

    fn configure(&self, settings: Map<String, Value>) {
        self.0.migrate_legacy_settings(&settings);
        let next = Settings::read(&settings);
        *self.0.settings.write().unwrap() = next;
        self.0.version.fetch_add(1, Ordering::Relaxed);
        self.0.choose_alice();
        self.0.choose_mode(&settings);
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        let (method, app) = (method.to_owned(), self.0.clone());
        Box::pin(async move {
            match method.as_str() {
                "command" => Ok(app.command(params.as_str().unwrap_or("")).await),
                "tool" if params["name"] == "bluetooth_speaker" => app.tool(&params["arguments"]).await,
                "tool" => Err("Нет такого инструмента".into()),
                "panel.action" => app.panel(&params).await,
                "panel.volume.render" => app.render_controls().await,
                "panel.volume.set" => app.set_control(&params).await,
                "uninstall" => {
                    app.release().await;
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            }
        })
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(args) = args.strip_prefix(&["tee".to_owned()][..]) {
        tee::run(args);
        return Ok(());
    }
    if let Some(args) = args.strip_prefix(&["alice".to_owned()][..]) {
        alice::run(args);
        return Ok(());
    }
    if args == ["hub"] {
        hub::run();
        return Ok(());
    }
    serve()
}

#[tokio::main(flavor = "current_thread")]
async fn serve() -> std::io::Result<()> {
    let _ = secure_dir(Path::new("."));
    process::serve_rpc(|init, host| {
        let app = Arc::new(App {
            host,
            settings: RwLock::new(Settings::read(&init.settings)),
            state: Mutex::new(State::load()),
            waking: Mutex::default(),
            alice_failed: Mutex::default(),
            version: AtomicU64::new(0),
            volumes: Mutex::new(load_volumes()),
            legacy_name_volumes: Mutex::new(load_legacy_name_volumes()),
            pending: Mutex::default(),
            hurry: tokio::sync::Notify::new(),
            busy: Arc::default(),
            background: AtomicBool::default(),
            give_way: tokio::sync::Notify::new(),
        });
        app.migrate_legacy_settings(&init.settings);
        app.choose_alice();
        app.choose_mode(&init.settings);
        tokio::spawn(app.clone().keep());
        tokio::spawn(app.clone().follow());
        tokio::spawn(app.clone().listen());
        Ok(Box::new(Speakers(app)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("bt-settings-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Сериализует тесты, которые меняют process-global cwd (load_volumes читает относительный путь).
    fn with_cwd<T>(dir: &std::path::Path, f: impl FnOnce() -> T) -> T {
        let _guard = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir).unwrap();
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let _restore = Restore(prev);
        f()
    }

    fn settings(value: Value) -> Settings {
        Settings::read(value.as_object().unwrap())
    }

    #[test]
    fn write_private_sets_0600_and_replaces_atomically() {
        let dir = scratch("private");
        let path = dir.join("state.json");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"{}").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!dir.join("state.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secure_dir_sets_0700() {
        let dir = scratch("dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        secure_dir(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mask_mac_hides_full_address() {
        assert_eq!(mask_mac("AA:BB:CC:DD:EE:01"), "…:EE:01");
    }

    #[test]
    fn checked_level_clamps_and_rejects_nonfinite() {
        assert_eq!(checked_level(150.0), Some(100));
        assert_eq!(checked_level(-5.0), Some(0));
        assert_eq!(checked_level(f64::NAN), None);
        assert_eq!(checked_level(f64::INFINITY), None);
        assert_eq!(checked_level(39.6), Some(40));
    }

    #[test]
    fn load_volumes_ignores_corrupt_and_bad_keys() {
        let dir = scratch("volumes");
        with_cwd(&dir, || {
            std::fs::write(VOLUMES, "не json").unwrap();
            assert_eq!(load_volumes(), HashMap::new());
            std::fs::write(
                VOLUMES,
                r#"{"AA:BB:CC:DD:EE:01":40,"z":{"x":1},"BB:CC:DD:EE:FF:00":200}"#,
            )
            .unwrap();
            let got = load_volumes();
            assert_eq!(got.get("AA:BB:CC:DD:EE:01"), Some(&40));
            assert_eq!(got.get("BB:CC:DD:EE:FF:00"), Some(&100));
            assert!(!got.contains_key("z"));
            assert_eq!(got.len(), 2);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_volume_parsing_reads_pr4_settings() {
        let raw = json!({
            "volume": 35,
            "volumes": [
                {"device": "AA:BB:CC:DD:EE:01", "volume": 55},
                {"device": "Кухня", "volume": 20},
                {"device": "", "volume": 10}
            ]
        });
        let map = raw.as_object().unwrap();
        assert_eq!(legacy_volume(map), Some(35));
        let rows = legacy_volume_rows(map);
        assert_eq!(rows, vec![("AA:BB:CC:DD:EE:01".to_owned(), 55), ("Кухня".to_owned(), 20)]);
    }

    #[test]
    fn migrate_legacy_settings_seeds_held_and_mac_volumes_without_clobber() {
        let raw = json!({
            "volume": 35,
            "volumes": [
                {"device": "AA:BB:CC:DD:EE:01", "volume": 55},
                {"device": "BB:CC:DD:EE:FF:00", "volume": 20},
                {"device": "Кухня", "volume": 10}
            ]
        });
        let mut volumes = HashMap::from([("AA:BB:CC:DD:EE:01".to_owned(), 77u8)]);
        let (new_held, changed, name_rows) = migrate_legacy_values(raw.as_object().unwrap(), None, &mut volumes);
        assert_eq!(new_held, Some(35));
        assert!(changed);
        assert_eq!(volumes.get("AA:BB:CC:DD:EE:01"), Some(&77)); // не затёрли
        assert_eq!(volumes.get("BB:CC:DD:EE:FF:00"), Some(&20)); // мигрировали MAC
        assert!(!volumes.contains_key("Кухня")); // имя без MAC не маппим сразу
        assert_eq!(name_rows, vec![LegacyNameVolume { device: "Кухня".to_owned(), volume: 10 }]);

        // Повторная миграция не затирает уже заданные значения.
        let raw2 = json!({"volume": 90, "volumes": [{"device": "BB:CC:DD:EE:FF:00", "volume": 90}]});
        let (new_held2, changed2, name_rows2) = migrate_legacy_values(raw2.as_object().unwrap(), Some(35), &mut volumes);
        assert_eq!(new_held2, None);
        assert!(!changed2);
        assert!(name_rows2.is_empty()); // MAC уже есть, name-rows нет
        assert_eq!(volumes.get("BB:CC:DD:EE:FF:00"), Some(&20));
    }

    #[test]
    fn migrate_legacy_untouched_volume_100_does_not_force_held() {
        let raw = json!({"volume": 100});
        let mut volumes = HashMap::new();
        let (new_held, changed, name_rows) = migrate_legacy_values(raw.as_object().unwrap(), None, &mut volumes);
        assert_eq!(new_held, None);
        assert!(!changed);
        assert!(name_rows.is_empty());
    }

    #[test]
    fn legacy_name_rows_resolve_case_insensitive_and_no_clobber() {
        let mut pending = vec![
            LegacyNameVolume { device: "  Кухня  ".to_owned(), volume: 25 },
            LegacyNameVolume { device: "Спальня".to_owned(), volume: 40 },
        ];
        let volumes = HashMap::from([("AA:BB:CC:DD:EE:02".to_owned(), 77u8)]); // уже есть per-MAC
        let devices = vec![
            ("AA:BB:CC:DD:EE:01".to_owned(), "Кухня".to_owned()),
            ("AA:BB:CC:DD:EE:02".to_owned(), "Спальня".to_owned()),
            ("AA:BB:CC:DD:EE:03".to_owned(), "Гостиная".to_owned()),
        ];
        let (pending_changed, matched) = resolve_legacy_name_rows(&mut pending, &volumes, &devices);
        assert!(pending_changed); // Спальня (per-MAC уже есть) удалена
        // Кухня -> EE:01 (нет per-MAC) => матч; pending строка НЕ удаляется до durable-save.
        assert_eq!(matched, vec![("кухня".to_owned(), "AA:BB:CC:DD:EE:01".to_owned(), 25)]);
        assert_eq!(pending.len(), 1);
        assert_eq!(norm_name(&pending[0].device), "кухня");

        // имитация durable-save: записали volumes и удалили pending
        let mut volumes2 = volumes.clone();
        for (_, mac, level) in &matched {
            volumes2.insert(mac.clone(), *level);
        }
        let keys: std::collections::HashSet<String> = matched.iter().map(|(k, _, _)| k.clone()).collect();
        pending.retain(|r| !keys.contains(&norm_name(&r.device)));
        assert!(pending.is_empty());
        assert_eq!(volumes2.get("AA:BB:CC:DD:EE:01"), Some(&25));
        assert_eq!(volumes2.get("AA:BB:CC:DD:EE:02"), Some(&77)); // no-clobber

        // повторно — нечего матчить
        let (pending_changed2, matched2) = resolve_legacy_name_rows(&mut pending, &volumes2, &devices);
        assert!(!pending_changed2);
        assert!(matched2.is_empty());
    }

    #[test]
    fn legacy_name_rows_known_but_not_linked_persists_volume_and_clears_pending() {
        // Устройство известно (есть в devices/имя), но не подключено (links не участвуют в resolve).
        let dir = scratch("legacy-name-durable");
        with_cwd(&dir, || {
            save(VOLUMES, &json!({})).unwrap();
            save_legacy_name_volumes(&[LegacyNameVolume { device: "Кухня".to_owned(), volume: 30 }]).unwrap();

            let mut pending = load_legacy_name_volumes();
            let mut volumes = load_volumes();
            let devices = vec![("AA:BB:CC:DD:EE:01".to_owned(), "Кухня".to_owned())];
            let (_pending_changed, matched) = resolve_legacy_name_rows(&mut pending, &volumes, &devices);
            assert_eq!(matched.len(), 1);
            // durable save (как в follow): сначала volumes.json, потом pending
            for (_, mac, level) in &matched {
                volumes.insert(mac.clone(), *level);
            }
            save_volumes(&volumes).unwrap();
            let keys: std::collections::HashSet<String> = matched.iter().map(|(k, _, _)| k.clone()).collect();
            pending.retain(|r| !keys.contains(&norm_name(&r.device)));
            save_legacy_name_volumes(&pending).unwrap();

            // "рестарт": читаем с диска — per-MAC есть, pending пуст.
            let volumes2 = load_volumes();
            let pending2 = load_legacy_name_volumes();
            assert_eq!(volumes2.get("AA:BB:CC:DD:EE:01"), Some(&30));
            assert!(pending2.is_empty());
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_legacy_name_rows_dedupes_by_normalized_name() {
        let mut pending = vec![LegacyNameVolume { device: "Кухня".to_owned(), volume: 25 }];
        let changed = merge_legacy_name_rows(
            &mut pending,
            vec![
                LegacyNameVolume { device: " кухня ".to_owned(), volume: 90 },
                LegacyNameVolume { device: "Спальня".to_owned(), volume: 40 },
            ],
        );
        assert!(changed);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].volume, 25); // не перезаписали
        assert_eq!(pending[1].device, "Спальня");
    }
}
