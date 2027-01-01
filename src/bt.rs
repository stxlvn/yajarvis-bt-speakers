// SPDX-License-Identifier: GPL-3.0-or-later

//! BlueZ и BlueALSA по D-Bus. На каждую операцию открывается своё соединение: когда оно закрывается,
//! BlueZ сам прекращает начатый поиск и забывает агента сопряжения, даже если плагин упал.

use std::{collections::HashMap, path::Path, time::Duration};
use tokio::time::{Instant, sleep, timeout};
use zbus::{Connection, DynamicType, ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

const BLUEZ: &str = "org.bluez";
const BLUEALSA: &str = "org.bluealsa";
const PCM: &str = "org.bluealsa.PCM1";
const DEVICE: &str = "org.bluez.Device1";
const ADAPTER: &str = "org.bluez.Adapter1";
const AUDIO_SINK: &str = "0000110b-0000-1000-8000-00805f9b34fb";
const AGENT: &str = "/yajarvis/bt_speakers/agent";
const QUICK: Duration = Duration::from_millis(1500);

type Props = HashMap<String, OwnedVariant>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, Props>>;

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub path: OwnedObjectPath,
    pub mac: String,
    pub name: String,
    pub paired: bool,
    pub trusted: bool,
    pub connected: bool,
    pub speaker: bool,
    pub rssi: Option<i16>,
}

impl Device {
    fn read(path: &OwnedObjectPath, props: &Props) -> Option<Self> {
        let text = |key: &str| match props.get(key).map(|v| &**v) {
            Some(Variant::Str(s)) => s.trim().to_owned(),
            _ => String::new(),
        };
        let flag = |key: &str| matches!(props.get(key).map(|v| &**v), Some(Variant::Bool(true)));
        let mac = clean_mac(&text("Address"))?;
        // Имя приходит по воздуху от чужого устройства и потом произносится вслух.
        let name: String = [text("Name"), text("Alias")]
            .into_iter()
            .find(|n| !n.is_empty() && clean_mac(n).is_none())
            .map(|n| n.chars().filter(|c| !c.is_control()).take(48).collect())
            .unwrap_or_default();
        let uuids: Vec<String> = match props.get("UUIDs").map(|v| &**v) {
            Some(Variant::Array(a)) => a
                .iter()
                .filter_map(|v| if let Variant::Str(s) = v { Some(s.to_lowercase()) } else { None })
                .collect(),
            _ => vec![],
        };
        let class = match props.get("Class").map(|v| &**v) {
            Some(Variant::U32(c)) => *c,
            _ => 0,
        };
        // До сопряжения список служб обычно пуст, тогда судим по классу: 0x04 — аудиоустройства.
        let speaker = uuids.iter().any(|u| u == AUDIO_SINK)
            || (uuids.is_empty() && ((class >> 8) & 0x1f == 0x04 || text("Icon").starts_with("audio")));
        Some(Self {
            path: path.clone(),
            mac,
            name,
            paired: flag("Paired"),
            trusted: flag("Trusted"),
            connected: flag("Connected"),
            speaker,
            rssi: match props.get("RSSI").map(|v| &**v) {
                Some(Variant::I16(v)) => Some(*v),
                _ => None,
            },
        })
    }

    /// Уже подключали. Одного `Paired` мало: если ключ не сохранился, после отключения BlueZ считает
    /// колонку несопряжённой, но доверие, которое мы ей выдали, помнит.
    pub fn known(&self) -> bool {
        self.paired || self.trusted
    }

    pub fn title(&self) -> &str {
        if self.name.is_empty() { &self.mac } else { &self.name }
    }
}

pub fn clean_mac(raw: &str) -> Option<String> {
    let mac = raw.trim().to_ascii_uppercase().replace(['-', '_'], ":");
    let parts: Vec<&str> = mac.split(':').collect();
    let ok = parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()));
    ok.then(|| parts.join(":"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Станция сама отправляет звук: режим «Передача (модем)» в панели.
    Source,
    /// Станция принимает звук с телефона.
    Sink,
    /// BlueALSA не запущена.
    Off,
}

/// Режим выбирает ядро, запуская BlueALSA с разными профилями. Настройки ядра плагину не видны,
/// поэтому смотрим на аргументы процесса, так же как само ядро.
pub fn mode() -> Mode {
    mode_in(Path::new("/proc"))
}

fn mode_in(proc: &Path) -> Mode {
    for entry in std::fs::read_dir(proc).into_iter().flatten().flatten() {
        if !entry.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let comm = std::fs::read_to_string(entry.path().join("comm")).unwrap_or_default();
        if !matches!(comm.trim(), "bluealsa" | "bluealsad") {
            continue;
        }
        let raw = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        let args = String::from_utf8_lossy(&raw);
        return if args.contains("a2dp-source") && !args.contains("a2dp-sink") { Mode::Source } else { Mode::Sink };
    }
    Mode::Off
}

/// Ядро запускает плагин без переменных среды, а путь к шине у прошивок бывает разный.
fn bus_address() -> String {
    if let Ok(address) = std::env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        return address;
    }
    for config in ["/etc/dbus-1/system.conf", "/usr/share/dbus-1/system.conf"] {
        let text = std::fs::read_to_string(config).unwrap_or_default();
        if let Some(address) = text.split("<listen>").nth(1).and_then(|s| s.split("</listen>").next()) {
            return address.trim().to_owned();
        }
    }
    let run = "/run/dbus/system_bus_socket";
    format!("unix:path={}", if Path::new(run).exists() { run } else { "/var/run/dbus/system_bus_socket" })
}

/// Агент отвечает только про ту колонку, которую назвал человек: чужое устройство через него
/// не сопряжётся. Штатного агента Станции не трогаем.
struct Agent(OwnedObjectPath);

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
}

impl Agent {
    fn check(&self, device: &ObjectPath<'_>) -> Result<(), AgentError> {
        if device.as_str() == self.0.as_str() { Ok(()) } else { Err(AgentError::Rejected("not requested".into())) }
    }
}

#[zbus::interface(name = "org.bluez.Agent1")]
impl Agent {
    fn release(&self) {}
    fn cancel(&self) {}
    fn request_pin_code(&self, device: ObjectPath<'_>) -> Result<String, AgentError> {
        // Старые колонки без Secure Simple Pairing ждут стандартный код.
        self.check(&device).map(|_| "0000".into())
    }
    fn request_confirmation(&self, device: ObjectPath<'_>, _passkey: u32) -> Result<(), AgentError> {
        self.check(&device)
    }
    fn request_authorization(&self, device: ObjectPath<'_>) -> Result<(), AgentError> {
        self.check(&device)
    }
    fn authorize_service(&self, device: ObjectPath<'_>, _uuid: String) -> Result<(), AgentError> {
        self.check(&device)
    }
}

/// Выход BlueALSA на подключённую колонку.
struct Output {
    path: OwnedObjectPath,
    mac: String,
    props: Props,
}

/// Громкость в том виде, в каком её хранит эта версия BlueALSA: по байту на канал, 0..=127.
fn volume_value(current: &Variant<'_>, percent: u8) -> Option<Variant<'static>> {
    let level = ((u16::from(percent.min(100)) * 127 + 50) / 100) as u8;
    match current {
        Variant::U16(_) => Some(Variant::from(u16::from_be_bytes([level, level]))),
        Variant::Array(channels) => Some(Variant::from(vec![level; channels.len()])),
        _ => None,
    }
}

/// Снимок PCM BlueALSA: то, что реально выставлено на выходе.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcmInfo {
    pub mac: String,
    pub sequence: u32,
    pub percent: u8,
    pub soft: bool,
}

/// Процент громкости из свойства BlueALSA `Volume`.
/// `U16(n)` → старший байт; массив → первый байт; `percent = (level*100 + 63)/127`.
pub fn read_percent(v: &Variant<'_>) -> Option<u8> {
    let level = match v {
        Variant::U16(n) => ((n >> 8) & 0xff) as u8,
        Variant::Array(a) => match a.iter().next()? {
            Variant::U8(b) => *b,
            _ => return None,
        },
        _ => return None,
    };
    Some(((u16::from(level) * 100 + 63) / 127) as u8)
}

pub struct Bt(Connection);

impl Bt {
    pub async fn open() -> Result<Self, String> {
        let connect = async { zbus::connection::Builder::address(bus_address().as_str()).build().await };
        match timeout(QUICK, connect).await {
            Ok(Ok(conn)) => Ok(Self(conn)),
            Ok(Err(e)) => {
                eprintln!("bt-speakers: D-Bus: {e}");
                Err("Не удалось связаться с Bluetooth Станции.".into())
            }
            Err(_) => Err("Bluetooth Станции не отвечает.".into()),
        }
    }

    async fn call<B>(&self, dest: &str, path: &str, method: (&str, &str), body: &B, wait: Duration) -> Result<zbus::Message, String>
    where
        B: serde::Serialize + DynamicType,
    {
        match timeout(wait, self.0.call_method(Some(dest), path, Some(method.0), method.1, body)).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(zbus::Error::MethodError(name, text, _))) => Err(format!("{name}: {}", text.unwrap_or_default())),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("timeout".into()),
        }
    }

    async fn objects(&self, dest: &str, path: &str) -> Result<Objects, String> {
        let method = ("org.freedesktop.DBus.ObjectManager", "GetManagedObjects");
        let reply = self.call(dest, path, method, &(), QUICK).await?;
        reply.body().deserialize().map_err(|e| e.to_string())
    }

    async fn set(&self, dest: &str, path: &str, iface: &str, key: &str, value: Variant<'_>) -> Result<(), String> {
        let method = ("org.freedesktop.DBus.Properties", "Set");
        self.call(dest, path, method, &(iface, key, value), Duration::from_secs(4)).await.map(|_| ())
    }

    pub async fn devices(&self) -> Result<Vec<Device>, String> {
        let objects = self.objects(BLUEZ, "/").await.map_err(|e| {
            eprintln!("bt-speakers: BlueZ: {e}");
            "Bluetooth Станции не отвечает.".to_owned()
        })?;
        let mut list: Vec<Device> =
            objects.iter().filter_map(|(path, ifaces)| Device::read(path, ifaces.get(DEVICE)?)).collect();
        list.sort_by(|a, b| (b.connected, b.known(), b.rssi, &a.name).cmp(&(a.connected, a.known(), a.rssi, &b.name)));
        Ok(list)
    }

    /// Колонки и наушники, которые уже подключали.
    pub async fn known(&self) -> Result<Vec<Device>, String> {
        Ok(self.devices().await?.into_iter().filter(|d| d.known() && d.speaker).collect())
    }

    async fn adapter(&self) -> Result<String, String> {
        let objects = self.objects(BLUEZ, "/").await?;
        let paths = objects.iter().filter(|(_, i)| i.contains_key(ADAPTER)).map(|(p, _)| p.to_string());
        let path = paths.min().ok_or("На этой Станции не найден Bluetooth.")?;
        self.set(BLUEZ, &path, ADAPTER, "Powered", true.into()).await.map_err(|e| {
            eprintln!("bt-speakers: Powered: {e}");
            "Не удалось включить Bluetooth.".to_owned()
        })?;
        Ok(path)
    }

    async fn pcms(&self) -> Result<Vec<Output>, String> {
        let objects = self.objects(BLUEALSA, "/org/bluealsa").await?;
        let read = |(path, mut ifaces): (OwnedObjectPath, HashMap<String, Props>)| {
            let mac = clean_mac(path.strip_suffix("/a2dpsrc/sink")?.rsplit_once("/dev_")?.1)?;
            Some(Output { mac, path, props: ifaces.remove(PCM).unwrap_or_default() })
        };
        Ok(objects.into_iter().filter_map(read).collect())
    }

    /// Адреса устройств, на которые BlueALSA готова выводить музыку. `Connected` у BlueZ для этого
    /// мало: так отмечаются и подключения без звука.
    pub async fn outputs(&self) -> Result<Vec<String>, String> {
        Ok(self.pcms().await?.into_iter().map(|p| p.mac).collect())
    }

    /// Нынешние подключения. После переподключения той же колонки значение другое: BlueALSA
    /// нумерует подключения, а громкость каждый раз начинает с полной.
    pub async fn links(&self) -> Result<Vec<(String, u32)>, String> {
        let number = |p: &Output| if let Some(Variant::U32(n)) = p.props.get("Sequence").map(|v| &**v) { *n } else { 0 };
        let mut links: Vec<_> = self.pcms().await?.into_iter().map(|p| (p.mac.clone(), number(&p))).collect();
        links.sort();
        Ok(links)
    }

    /// Громкость подключённых колонок в процентах.
    pub async fn set_volume(&self, percent: u8) -> Result<(), String> {
        for pcm in self.pcms().await? {
            if let Some(value) = pcm.props.get("Volume").and_then(|v| volume_value(v, percent)) {
                self.set(BLUEALSA, pcm.path.as_str(), PCM, "Volume", value).await?;
            }
        }
        Ok(())
    }

    /// Своя громкость каждой колонке: ключ — MAC. Неизвестные MAC пропускаем.
    /// Записи идут параллельно; общий дедлайн задаёт вызывающий.
    pub async fn set_volume_each(&self, levels: &HashMap<String, u8>) -> Result<(), String> {
        let mut tasks = tokio::task::JoinSet::new();
        for pcm in self.pcms().await? {
            let Some(&percent) = levels.get(&pcm.mac) else { continue };
            let Some(value) = pcm.props.get("Volume").and_then(|v| volume_value(v, percent)) else { continue };
            let conn = self.0.clone();
            let path = pcm.path.to_string();
            tasks.spawn(async move {
                Bt(conn).set(BLUEALSA, &path, PCM, "Volume", value).await
            });
        }
        let mut first_err: Option<String> = None;
        while let Some(res) = tasks.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
                Ok(Err(_)) => {}
                Err(e) if first_err.is_none() => first_err = Some(e.to_string()),
                Err(_) => {}
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Снимок текущих PCM: MAC, Sequence, percent, soft (нет SoftVolume → soft=true).
    /// PCM без читаемого Volume пропускаются.
    pub async fn snapshot(&self) -> Result<Vec<PcmInfo>, String> {
        let mut out = Vec::new();
        for pcm in self.pcms().await? {
            let Some(volume) = pcm.props.get("Volume") else { continue };
            let Some(percent) = read_percent(volume) else { continue };
            let sequence = match pcm.props.get("Sequence").map(|v| &**v) {
                Some(Variant::U32(n)) => *n,
                _ => 0,
            };
            let soft = !matches!(pcm.props.get("SoftVolume").map(|v| &**v), Some(Variant::Bool(false)));
            out.push(PcmInfo { mac: pcm.mac, sequence, percent, soft });
        }
        Ok(out)
    }

    /// Включить/выключить программную громкость BlueALSA для PCM колонки.
    #[allow(dead_code)] // используется в B7 (follow loop)
    pub async fn set_soft_volume(&self, mac: &str, soft: bool) -> Result<(), String> {
        for pcm in self.pcms().await? {
            if pcm.mac == mac {
                return self
                    .set(BLUEALSA, pcm.path.as_str(), PCM, "SoftVolume", Variant::from(soft))
                    .await;
            }
        }
        Err("PCM не найден".into())
    }

    /// Поиск колонок. `enough` позволяет закончить раньше, когда нужная уже нашлась.
    pub async fn discover(&self, time: Duration, enough: impl Fn(&[Device]) -> bool) -> Result<Vec<Device>, String> {
        let adapter = self.adapter().await?;
        // Музыку принимает только классический Bluetooth. Без фильтра BlueZ часть времени тратит на BLE.
        let filter = HashMap::from([("Transport", Variant::from("bredr"))]);
        if let Err(e) = self.call(BLUEZ, &adapter, (ADAPTER, "SetDiscoveryFilter"), &(filter,), QUICK).await {
            eprintln!("bt-speakers: фильтр поиска: {e}");
        }
        if let Err(e) = self.call(BLUEZ, &adapter, (ADAPTER, "StartDiscovery"), &(), Duration::from_secs(3)).await
            && !e.contains("InProgress")
        {
            eprintln!("bt-speakers: StartDiscovery: {e}");
            return Err("Не удалось начать поиск Bluetooth.".into());
        }
        let until = Instant::now() + time;
        let mut found;
        loop {
            sleep(Duration::from_secs(1).min(time)).await;
            found = self.devices().await?;
            // Без имени показывать нечего, а колонка, до которой не дотянулись, не нужна в списке новых.
            found.retain(|d| d.speaker && !d.name.is_empty() && (d.known() || d.connected || d.rssi.is_some()));
            if enough(&found) || Instant::now() >= until {
                break;
            }
        }
        let _ = self.call(BLUEZ, &adapter, (ADAPTER, "StopDiscovery"), &(), QUICK).await;
        Ok(found)
    }

    /// Сопряжение новой колонки. Если она не ответила на вызов, BlueZ сразу её забывает,
    /// поэтому перед второй попыткой ищем её заново.
    async fn pair(&self, device: &Device) -> Result<(), String> {
        let silent = |r: &Result<(), String>| r.as_ref().is_err_and(|e| e.contains("ConnectionAttemptFailed"));
        let mut result = self.try_pair(device).await;
        if silent(&result) {
            let same = |list: &[Device]| list.iter().any(|d| d.mac == device.mac);
            if same(&self.discover(Duration::from_secs(8), same).await?) {
                result = self.try_pair(device).await;
            }
        }
        let name = device.title();
        if silent(&result) {
            return Err(format!(
                "Колонка {name} не отвечает. Возможно, она уже подключена к телефону: выключите на нём Bluetooth, \
                снова включите на колонке режим сопряжения и повторите."
            ));
        }
        result.map_err(|_| format!("Не получилось выполнить сопряжение с {name}. Включите на колонке режим сопряжения и повторите."))
    }

    async fn try_pair(&self, device: &Device) -> Result<(), String> {
        let failed = |e: String| {
            eprintln!("bt-speakers: сопряжение с {}: {e}", device.mac);
            e
        };
        let server = self.0.object_server();
        server.at(AGENT, Agent(device.path.clone())).await.map_err(|e| failed(e.to_string()))?;
        let agent = ObjectPath::try_from(AGENT).map_err(|e| failed(e.to_string()))?;
        let manager = "org.bluez.AgentManager1";
        let registered = self.call(BLUEZ, "/org/bluez", (manager, "RegisterAgent"), &(&agent, "NoInputNoOutput"), QUICK).await;
        registered.map_err(failed)?;
        // Без Pairable ключ живёт только до отключения, а ядро в режиме «Передача» его выключает.
        let adapter = device.path.as_str().rsplit_once('/').map_or("/org/bluez/hci0", |(a, _)| a).to_owned();
        let closed = !self.pairable(&adapter).await;
        if closed && let Err(e) = self.set(BLUEZ, &adapter, ADAPTER, "Pairable", true.into()).await {
            eprintln!("bt-speakers: Pairable: {e}");
        }
        let result = self.call(BLUEZ, device.path.as_str(), (DEVICE, "Pair"), &(), Duration::from_secs(25)).await;
        if result.as_ref().is_err_and(|e| e == "timeout") {
            let _ = self.call(BLUEZ, device.path.as_str(), (DEVICE, "CancelPairing"), &(), QUICK).await;
        }
        if closed {
            let _ = self.set(BLUEZ, &adapter, ADAPTER, "Pairable", false.into()).await;
        }
        let _ = self.call(BLUEZ, "/org/bluez", (manager, "UnregisterAgent"), &(&agent,), QUICK).await;
        let _ = server.remove::<Agent, _>(AGENT).await;
        match result {
            Err(e) if !e.contains("AlreadyExists") => Err(failed(e)),
            _ => Ok(()),
        }
    }

    async fn pairable(&self, adapter: &str) -> bool {
        let objects = self.objects(BLUEZ, "/").await.unwrap_or_default();
        let props = objects.iter().find(|(path, _)| path.as_str() == adapter).and_then(|(_, i)| i.get(ADAPTER));
        matches!(props.and_then(|p| p.get("Pairable")).map(|v| &**v), Some(Variant::Bool(true)))
    }

    async fn output_ready(&self, mac: &str, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        loop {
            if self.outputs().await.is_ok_and(|list| list.iter().any(|m| m == mac)) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            sleep(Duration::from_millis(250)).await;
        }
    }

    /// Поднять звук на знакомую колонку. Ключа может и не быть: тогда BlueZ договорится о нём заново.
    pub async fn link(&self, device: &Device) -> Result<(), String> {
        let path = device.path.as_str();
        if self.output_ready(&device.mac, Duration::ZERO).await {
            return Ok(());
        }
        // Ядро могло начать своё автоподключение в ту же секунду.
        for _ in 0..3 {
            match self.call(BLUEZ, path, (DEVICE, "Connect"), &(), Duration::from_secs(15)).await {
                Err(e) if e.contains("InProgress") => sleep(Duration::from_secs(1)).await,
                Err(e) => {
                    eprintln!("bt-speakers: Connect {}: {e}", device.mac);
                    break;
                }
                Ok(_) => break,
            }
        }
        if self.output_ready(&device.mac, Duration::from_secs(4)).await {
            return Ok(());
        }
        // Соединение могло остаться без звука, например после перезапуска BlueALSA.
        if let Err(e) = self.call(BLUEZ, path, (DEVICE, "ConnectProfile"), &(AUDIO_SINK,), Duration::from_secs(8)).await {
            eprintln!("bt-speakers: ConnectProfile {}: {e}", device.mac);
        }
        if self.output_ready(&device.mac, Duration::from_secs(4)).await {
            return Ok(());
        }
        Err(format!("Колонка {} не отвечает. Проверьте, что она включена, рядом и не занята телефоном.", device.title()))
    }

    /// Сопряжение (если нужно) и подключение. Без `together` прежняя колонка отключается: ядро выводит
    /// звук на одно устройство и, пока подключены обе, выбирает сохранённую в панели, а не новую.
    pub async fn connect(&self, device: &Device, together: bool) -> Result<(), String> {
        self.adapter().await?;
        if !device.paired {
            self.pair(device).await?;
        }
        // Доверенная колонка сможет сама вернуться после включения.
        if let Err(e) = self.set(BLUEZ, device.path.as_str(), DEVICE, "Trusted", true.into()).await {
            eprintln!("bt-speakers: Trusted {}: {e}", device.mac);
        }
        self.link(device).await?;
        if together {
            return Ok(());
        }
        for other in self.active().await?.iter().filter(|d| d.mac != device.mac) {
            self.disconnect(other).await?;
        }
        Ok(())
    }

    /// Колонки, на которые сейчас можно выводить звук.
    pub async fn active(&self) -> Result<Vec<Device>, String> {
        let outputs = self.outputs().await.unwrap_or_default();
        if outputs.is_empty() {
            return Ok(vec![]);
        }
        Ok(self.devices().await?.into_iter().filter(|d| outputs.contains(&d.mac)).collect())
    }

    pub async fn disconnect(&self, device: &Device) -> Result<(), String> {
        self.call(BLUEZ, device.path.as_str(), (DEVICE, "Disconnect"), &(), Duration::from_secs(6)).await.map(|_| ()).map_err(|e| {
            eprintln!("bt-speakers: Disconnect {}: {e}", device.mac);
            format!("Не получилось отключить {}.", device.title())
        })
    }

    /// Разорвать сопряжение: колонка пропадёт из списка знакомых.
    pub async fn forget(&self, device: &Device) -> Result<(), String> {
        let adapter = self.adapter().await?;
        self.call(BLUEZ, &adapter, (ADAPTER, "RemoveDevice"), &(&device.path,), Duration::from_secs(6)).await.map(|_| ()).map_err(|e| {
            eprintln!("bt-speakers: RemoveDevice {}: {e}", device.mac);
            format!("Не получилось забыть {}.", device.title())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(props: &[(&str, Variant<'_>)]) -> Option<Device> {
        let props = props.iter().map(|(k, v)| (k.to_string(), v.try_to_owned().unwrap())).collect();
        Device::read(&ObjectPath::try_from("/org/bluez/hci0/dev_F4_4E_FC_3F_34_72").unwrap().into(), &props)
    }

    #[test]
    fn tells_speakers_from_phones() {
        let mac = ("Address", Variant::from("F4:4E:FC:3F:34:72"));
        let uuids = |u: &str| ("UUIDs", Variant::from(vec![u.to_owned()]));
        // Класс из живой строки в тестах ядра: колонка до сопряжения, список служб пуст.
        let fresh = device(&[mac.clone(), ("Alias", Variant::from("F4-4E-FC-3F-34-72")), ("Class", Variant::from(2360324u32))]).unwrap();
        assert!(fresh.speaker && fresh.name.is_empty());
        assert_eq!(fresh.title(), "F4:4E:FC:3F:34:72");
        assert!(device(&[mac.clone(), uuids("0000110B-0000-1000-8000-00805F9B34FB")]).unwrap().speaker);
        // Телефон отдаёт звук (110a), но не принимает.
        assert!(!device(&[mac.clone(), uuids("0000110a-0000-1000-8000-00805f9b34fb"), ("Icon", Variant::from("phone"))]).unwrap().speaker);
        assert!(!device(&[mac, ("Class", Variant::from(0x5a020cu32))]).unwrap().speaker);
        assert!(device(&[("Address", Variant::from("junk"))]).is_none());
    }

    #[test]
    fn volume_fits_every_bluealsa() {
        // Станция Мини 2, BlueALSA 4.1.1: полная громкость двух каналов.
        let full = Variant::from(32639u16);
        assert_eq!(volume_value(&full, 100), Some(Variant::from(32639u16)));
        assert_eq!(volume_value(&full, 55), Some(Variant::from(0x4646u16)));
        assert_eq!(volume_value(&full, 0), Some(Variant::from(0u16)));
        // Новые версии хранят массив байтов.
        assert_eq!(volume_value(&Variant::from(vec![127u8, 127]), 100), Some(Variant::from(vec![127u8, 127])));
        assert_eq!(volume_value(&Variant::from(true), 50), None);
    }

    #[test]
    fn read_percent_rounds_u16_and_array() {
        assert_eq!(read_percent(&Variant::from(0x0000u16)), Some(0));
        assert_eq!(read_percent(&Variant::from(0x4646u16)), Some(55));
        assert_eq!(read_percent(&Variant::from(0x5A5Au16)), Some(71));
        assert_eq!(read_percent(&Variant::from(0x7F7Fu16)), Some(100));
        assert_eq!(read_percent(&Variant::from(vec![0u8, 0])), Some(0));
        assert_eq!(read_percent(&Variant::from(Vec::<u8>::new())), None);
        assert_eq!(read_percent(&Variant::from("nope")), None);
    }

    #[test]
    fn percent_level_roundtrip() {
        for p in [0u8, 25, 40, 55, 70, 90, 100] {
            let level = ((u16::from(p) * 127 + 50) / 100) as u8;
            let v = Variant::from(u16::from_be_bytes([level, level]));
            assert_eq!(read_percent(&v), Some(p), "roundtrip for {p}");
        }
    }

    #[test]
    fn device_name_is_safe_to_say() {
        let d = device(&[("Address", Variant::from("F4:4E:FC:3F:34:72")), ("Name", Variant::from(format!("JBL\n\u{7}{}", "x".repeat(200))))]).unwrap();
        assert!(d.name.starts_with("JBLx") && d.name.chars().count() == 48);
    }

    #[test]
    fn reads_the_mode_from_bluealsa_arguments() {
        let root = std::env::temp_dir().join(format!("bt-speakers-proc-{}", std::process::id()));
        let process = root.join("321");
        std::fs::create_dir_all(&process).unwrap();
        std::fs::create_dir_all(root.join("self")).unwrap();
        assert_eq!(mode_in(&root), Mode::Off);
        // Аргументы, с которыми BlueALSA запускает ядро (bluealsa_args).
        for (comm, args, want) in [
            ("bluealsad", "/usr/bin/bluealsad\0-p\0a2dp-source\0--sbc-quality=xq+\0-S\0", Mode::Source),
            ("bluealsa", "/usr/bin/bluealsa\0-p\0a2dp-source\0-p\0hfp-ag\0--sbc-quality=high\0", Mode::Source),
            ("bluealsad", "/usr/bin/bluealsad\0-p\0a2dp-sink\0--sbc-quality=high\0-S\0", Mode::Sink),
            ("bluealsa", "/usr/bin/bluealsa\0-p\0a2dp-sink\0-p\0a2dp-source\0-p\0hfp-ag\0", Mode::Sink),
            ("bluealsa-aplay", "/usr/bin/bluealsa-aplay\0", Mode::Off),
        ] {
            std::fs::write(process.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(process.join("cmdline"), args).unwrap();
            assert_eq!(mode_in(&root), want, "{args}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
