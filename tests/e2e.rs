// SPDX-License-Identifier: GPL-3.0-or-later

//! Плагин целиком: настоящий процесс, настоящий dbus-daemon и протокол ядра (api 2).
//! BlueZ, BlueALSA и колонки здесь ненастоящие.
#![cfg(target_os = "linux")]

use jarvis_plugin_sdk::process::rpc::Peer;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};
use zbus::{Connection, ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

const SINK: &str = "0000110b-0000-1000-8000-00805f9b34fb";
const SOURCE: &str = "0000110a-0000-1000-8000-00805f9b34fb";
const JBL: &str = "AA:BB:CC:DD:EE:01";
const SONY: &str = "AA:BB:CC:DD:EE:02";
const MARSHALL: &str = "AA:BB:CC:DD:EE:03";
const PHONE: &str = "AA:BB:CC:DD:EE:04";
const GINZZU: &str = "AA:BB:CC:DD:EE:05";

#[derive(Clone)]
struct Fake {
    mac: &'static str,
    name: &'static str,
    uuids: Vec<String>,
    class: u32,
    paired: bool,
    trusted: bool,
    audio: bool,
    /// Включена и рядом.
    on: bool,
    /// Видна только во время поиска.
    hidden: bool,
    /// Сколько раз пробовали подключить.
    calls: u32,
    /// Сколько раз не ответит на вызов при сопряжении.
    deaf: u8,
    /// Ключ сохранён и переживёт отключение.
    bonded: bool,
    /// Не даёт сохранить ключ, и после отключения BlueZ считает её несопряжённой.
    forgetful: bool,
    /// Номер подключения и громкость в BlueALSA: после каждого подключения снова полная.
    sequence: u32,
    volume: u16,
}

const FULL: u16 = 0x7f7f;
const STATION_CONF: &str = include_str!("20-bluealsa.conf");
const STATION_SOUND: &str = include_str!("asound-mini2.conf");
const MAIN_CONF: &str = "# главный файл ALSA\n";

impl Fake {
    fn new(mac: &'static str, name: &'static str, uuid: &str, class: u32, paired: bool) -> Self {
        let uuids = if paired { vec![uuid.to_owned()] } else { vec![] };
        Self { mac, name, uuids, class, paired, trusted: false, audio: false, on: true, hidden: !paired, calls: 0, deaf: 0, bonded: paired, forgetful: false, sequence: 0, volume: FULL }
    }
}

fn dev_path(mac: &str) -> String {
    format!("/org/bluez/hci0/dev_{}", mac.replace(':', "_"))
}

type World = Arc<Mutex<Vec<Fake>>>;
type Objects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedVariant>>>;

fn own(v: Variant<'_>) -> OwnedVariant {
    v.try_to_owned().unwrap()
}
fn path(p: &str) -> OwnedObjectPath {
    ObjectPath::try_from(p).unwrap().into()
}

struct BluezObjects(World);
#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl BluezObjects {
    fn get_managed_objects(&self) -> Objects {
        let adapter = HashMap::from([("org.bluez.Adapter1".to_owned(), HashMap::from([("Powered".to_owned(), own(Variant::from(true)))]))]);
        let mut all = HashMap::from([(path("/org/bluez/hci0"), adapter)]);
        for d in self.0.lock().unwrap().iter().filter(|d| !d.hidden) {
            let props = HashMap::from([
                ("Address".to_owned(), own(Variant::from(d.mac))),
                ("Name".to_owned(), own(Variant::from(d.name))),
                ("Alias".to_owned(), own(Variant::from(d.name))),
                ("Paired".to_owned(), own(Variant::from(d.paired))),
                ("Trusted".to_owned(), own(Variant::from(d.trusted))),
                ("Connected".to_owned(), own(Variant::from(d.audio))),
                ("Class".to_owned(), own(Variant::from(d.class))),
                ("RSSI".to_owned(), own(Variant::from(-50i16))),
                ("UUIDs".to_owned(), own(Variant::from(d.uuids.clone()))),
            ]);
            all.insert(path(&dev_path(d.mac)), HashMap::from([("org.bluez.Device1".to_owned(), props)]));
        }
        all
    }
}

struct AlsaObjects(World);
#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl AlsaObjects {
    fn get_managed_objects(&self) -> Objects {
        let world = self.0.lock().unwrap();
        let active = world.iter().filter(|d| d.audio);
        active
            .map(|d| {
                let p = format!("/org/bluealsa/hci0/dev_{}/a2dpsrc/sink", d.mac.replace(':', "_"));
                let props = HashMap::from([
                    ("Sequence".to_owned(), own(Variant::from(d.sequence))),
                    ("Volume".to_owned(), own(Variant::from(d.volume))),
                ]);
                (path(&p), HashMap::from([("org.bluealsa.PCM1".to_owned(), props)]))
            })
            .collect()
    }
}

struct Pcm(World, &'static str);
#[zbus::interface(name = "org.bluealsa.PCM1")]
impl Pcm {
    #[zbus(property)]
    fn volume(&self) -> u16 {
        self.0.lock().unwrap().iter().find(|d| d.mac == self.1).unwrap().volume
    }
    #[zbus(property)]
    fn set_volume(&self, value: u16) {
        self.0.lock().unwrap().iter_mut().find(|d| d.mac == self.1).unwrap().volume = value;
    }
}

struct Adapter(World, Arc<Mutex<bool>>);
#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    fn set_discovery_filter(&self, filter: HashMap<String, OwnedVariant>) {
        assert_eq!(*filter["Transport"], Variant::from("bredr"));
    }
    fn start_discovery(&self) {
        self.0.lock().unwrap().iter_mut().filter(|d| d.on).for_each(|d| d.hidden = false);
    }
    fn stop_discovery(&self) {}
    fn remove_device(&self, device: ObjectPath<'_>) {
        let mut world = self.0.lock().unwrap();
        let d = world.iter_mut().find(|d| dev_path(d.mac) == device.as_str()).unwrap();
        (d.audio, d.paired, d.bonded, d.trusted, d.hidden) = (false, false, false, false, true);
    }
    #[zbus(property)]
    fn powered(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn set_powered(&self, _on: bool) {}
    #[zbus(property)]
    fn pairable(&self) -> bool {
        *self.1.lock().unwrap()
    }
    #[zbus(property)]
    fn set_pairable(&self, on: bool) {
        *self.1.lock().unwrap() = on;
    }
}

type AgentSlot = Arc<Mutex<Option<(String, String)>>>;
struct Agents(AgentSlot);
#[zbus::interface(name = "org.bluez.AgentManager1")]
impl Agents {
    fn register_agent(&self, #[zbus(header)] header: zbus::message::Header<'_>, agent: ObjectPath<'_>, capability: &str) {
        assert_eq!(capability, "NoInputNoOutput");
        *self.0.lock().unwrap() = Some((header.sender().unwrap().to_string(), agent.to_string()));
    }
    fn unregister_agent(&self, _agent: ObjectPath<'_>) {
        *self.0.lock().unwrap() = None;
    }
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum BluezError {
    #[zbus(error)]
    ZBus(zbus::Error),
    ConnectionAttemptFailed(String),
}

struct Speaker {
    world: World,
    mac: &'static str,
    agent: AgentSlot,
    pairable: Arc<Mutex<bool>>,
}
impl Speaker {
    fn edit<T>(&self, f: impl FnOnce(&mut Fake) -> T) -> T {
        f(self.world.lock().unwrap().iter_mut().find(|d| d.mac == self.mac).unwrap())
    }
}
#[zbus::interface(name = "org.bluez.Device1")]
impl Speaker {
    async fn pair(&self, #[zbus(connection)] conn: &Connection) -> Result<(), BluezError> {
        // Так ответила настоящая Станция Мини 2: колонка видна в поиске, но не отвечает на вызов.
        let silent = self.edit(|d| {
            let silent = d.deaf > 0;
            d.deaf = d.deaf.saturating_sub(1);
            d.hidden |= silent;
            silent
        });
        if silent {
            return Err(BluezError::ConnectionAttemptFailed("Page Timeout".into()));
        }
        let (owner, agent) = self.agent.lock().unwrap().clone().expect("сопряжение без агента");
        let ask = async |mac: &str| {
            let body = (ObjectPath::try_from(dev_path(mac)).unwrap(), 123456u32);
            conn.call_method(Some(owner.as_str()), agent.as_str(), Some("org.bluez.Agent1"), "RequestConfirmation", &body).await
        };
        assert!(ask(PHONE).await.is_err(), "агент пустил чужое устройство");
        ask(self.mac).await.expect("агент отказал выбранной колонке");
        // Ядро в режиме «Передача» выключает Pairable, и тогда ключ живёт только до отключения.
        let kept = *self.pairable.lock().unwrap();
        self.edit(|d| {
            d.paired = true;
            d.bonded = kept && !d.forgetful;
            d.uuids = vec![SINK.to_owned()];
        });
        Ok(())
    }
    fn cancel_pairing(&self) {}
    fn connect(&self) -> zbus::fdo::Result<()> {
        self.edit(|d| {
            d.calls += 1;
            let was = d.audio;
            d.audio = d.on && (d.paired || d.trusted);
            if d.audio && !was {
                (d.sequence, d.volume) = (d.sequence + 1, FULL);
            }
            d.paired |= d.audio;
            if d.audio { Ok(()) } else { Err(zbus::fdo::Error::Failed("br-connection-page-timeout".into())) }
        })
    }
    fn connect_profile(&self, uuid: &str) -> zbus::fdo::Result<()> {
        assert_eq!(uuid, SINK);
        self.connect()
    }
    async fn disconnect(&self) {
        // Настоящий BlueZ отвечает только через 2 секунды (DISCONNECT_TIMER), а ядро столько не ждёт.
        tokio::time::sleep(Duration::from_millis(2100)).await;
        self.edit(|d| {
            d.audio = false;
            d.paired &= d.bonded;
        });
    }
    #[zbus(property)]
    fn trusted(&self) -> bool {
        self.edit(|d| d.trusted)
    }
    #[zbus(property)]
    fn set_trusted(&self, on: bool) {
        self.edit(|d| d.trusted = on);
    }
}

struct Lab {
    dir: PathBuf,
    world: World,
    said: Arc<Mutex<Vec<String>>>,
    plugin: Peer,
    alsa: Option<Child>,
    pairable: Arc<Mutex<bool>>,
    /// Что сказали Алисе.
    asked: Arc<Mutex<Vec<Vec<u8>>>>,
    _keep: (Child, Child, Connection),
}

impl Lab {
    async fn start(source: bool) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("bt-speakers-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("20-bluealsa.conf"), STATION_CONF).unwrap();
        let mut bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let address = BufReader::new(bus.stdout.take().unwrap()).lines().next_line().await.unwrap().unwrap();

        let world: World = Arc::new(Mutex::new(vec![
            Fake::new(JBL, "JBL Flip 5", SINK, 0x240414, true),
            Fake::new(SONY, "SONY SRS-XB13", SINK, 0x240414, true),
            Fake::new(MARSHALL, "Marshall Emberton", SINK, 0x240414, false),
            Fake::new(PHONE, "Мой телефон", SOURCE, 0x5a020c, true),
            Fake::new(GINZZU, "Ginzzu-204", SINK, 0x240484, false),
        ]));
        let agent = AgentSlot::default();
        let pairable = Arc::new(Mutex::new(false));
        let mut mock = zbus::connection::Builder::address(address.as_str())
            .name("org.bluez")
            .name("org.bluealsa")
            .serve_at("/", BluezObjects(world.clone()))
            .serve_at("/org/bluealsa", AlsaObjects(world.clone()))
            .serve_at("/org/bluez", Agents(agent.clone()))
            .serve_at("/org/bluez/hci0", Adapter(world.clone(), pairable.clone()));
        for mac in [JBL, SONY, MARSHALL, PHONE, GINZZU] {
            mock = mock.serve_at(dev_path(mac), Speaker { world: world.clone(), mac, agent: agent.clone(), pairable: pairable.clone() });
            let pcm = format!("/org/bluealsa/hci0/dev_{}/a2dpsrc/sink", mac.replace(':', "_"));
            mock = mock.serve_at(pcm, Pcm(world.clone(), mac));
        }
        let mock = mock.build().await.unwrap();

        let alsa = Some(fake_bluealsa(&dir, source));
        let amixer = dir.join("amixer");
        let script = format!("#!/bin/sh\n[ \"$*\" = \"-c 0 sget Master\" ] && cat {}\n", dir.join("master").display());
        std::fs::write(&amixer, script).unwrap();
        std::fs::set_permissions(&amixer, std::fs::Permissions::from_mode(0o755)).unwrap();
        station_volume(&dir, 100);
        std::fs::write(dir.join("station.conf"), STATION_SOUND).unwrap();
        std::fs::write(dir.join("main.conf"), MAIN_CONF).unwrap();
        // Проверка после подмены: устройство открывается, пока рядом нет файла `mute`.
        let aplay = dir.join("aplay");
        let script = format!("#!/bin/sh\necho \"$MALLOC_ARENA_MAX $*\" >> {0}/checks\n[ ! -e {0}/mute ]\n", dir.display());
        std::fs::write(&aplay, script).unwrap();
        std::fs::set_permissions(&aplay, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Канал, по которому с Алисой говорят другие программы Станции.
        let quasar = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let asked = Arc::new(Mutex::new(vec![]));
        let (listener, log) = (quasar.try_clone().unwrap(), asked.clone());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut frame = vec![];
                let _ = std::io::Read::read_to_end(&mut stream, &mut frame);
                log.lock().unwrap().push(frame);
            }
        });
        let bin = std::env::var("BT_SPEAKERS_BIN").unwrap_or(env!("CARGO_BIN_EXE_bt-speakers").into());
        let mut child = Command::new(bin)
            .current_dir(&dir)
            .env_clear()
            .env("DBUS_SYSTEM_BUS_ADDRESS", &address)
            .env("BT_SPEAKERS_AMIXER", &amixer)
            .env("BT_SPEAKERS_ALSA_CONF", dir.join("20-bluealsa.conf"))
            .env("BT_SPEAKERS_ASOUND", dir.join("station.conf"))
            .env("BT_SPEAKERS_ALSA_MAIN", dir.join("main.conf"))
            .env("BT_SPEAKERS_APLAY", dir.join("aplay"))
            .env("BT_SPEAKERS_LOG", dir.join("log"))
            .env("BT_SPEAKERS_ALICE_LOG", dir.join("maind.log"))
            .env("BT_SPEAKERS_SOLOIST", dir.join("soloist"))
            .env("BT_SPEAKERS_QUASAR", quasar.local_addr().unwrap().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let said = Arc::new(Mutex::new(vec![]));
        let log = said.clone();
        let plugin = Peer::open(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
            Box::new(move |_, method, params| {
                assert_eq!(method, "say");
                log.lock().unwrap().push(params["text"].as_str().unwrap().to_owned());
                Box::pin(async { Ok(Value::Null) })
            }),
        );
        let init = plugin.call("init", json!({"api": 2, "settings": {}, "info": {}}), Duration::from_secs(5)).await.unwrap();
        // Правила ядра для инструментов: плоский вид, без вложенного "function".
        assert_eq!(init["tools"][0]["type"], "function");
        assert_eq!(init["tools"][0]["name"], "bluetooth_speaker");
        assert!(init["tools"][0]["parameters"].is_object());
        Self { dir, world, said, plugin, alsa, pairable, asked, _keep: (bus, child, mock) }
    }

    async fn command(&self, text: &str) -> Value {
        // Дольше ядро не ждёт.
        self.plugin.call("command", json!(text), Duration::from_secs(2)).await.expect(text)
    }
    async fn tool(&self, args: Value) -> String {
        let params = json!({"name": "bluetooth_speaker", "arguments": args});
        self.plugin.call("tool", params, Duration::from_secs(15)).await.unwrap().as_str().unwrap().to_owned()
    }
    async fn panel(&self, action: &str, step: &str, value: &str) -> Value {
        let params = json!({"action": action, "step": step, "value": value});
        self.plugin.call("panel.action", params, Duration::from_secs(21)).await.unwrap()
    }
    async fn heard(&self) -> String {
        for _ in 0..400 {
            if let Some(text) = self.said.lock().unwrap().pop() {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("плагин ничего не сказал");
    }
    fn playing(&self) -> Vec<&'static str> {
        self.world.lock().unwrap().iter().filter(|d| d.audio).map(|d| d.mac).collect()
    }
    /// Дождаться громкости колонки в процентах от полной.
    async fn sounds_at(&self, index: usize, percent: u16) {
        let level = (percent * 127 + 50) / 100;
        for _ in 0..40 {
            if self.world.lock().unwrap()[index].volume == level << 8 | level {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("громкость {:#x}, а нужно {percent}%", self.world.lock().unwrap()[index].volume);
    }
    /// Колонка отключилась и вернулась: BlueALSA начинает с полной громкости.
    async fn reconnect(&self, index: usize) {
        self.world.lock().unwrap()[index].audio = false;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut world = self.world.lock().unwrap();
        world[index].audio = true;
        world[index].sequence += 1;
        world[index].volume = FULL;
    }
    fn target(&self) -> Value {
        serde_json::from_slice::<Value>(&std::fs::read(self.dir.join("state.json")).unwrap()).unwrap()["targets"][0].clone()
    }
    fn alsa_conf(&self) -> String {
        std::fs::read_to_string(self.dir.join("20-bluealsa.conf")).unwrap()
    }
    /// Дождаться, пока раздача пойдёт ровно на эти устройства с такими задержками.
    async fn shared(&self, want: &[(&str, u64)]) {
        let mut now = Value::Null;
        for _ in 0..150 {
            now = std::fs::read(self.dir.join("outputs.json")).map_or(Value::Null, |raw| serde_json::from_slice(&raw).unwrap());
            let list = now["outputs"].as_array().cloned().unwrap_or_default();
            if list.len() == want.len() && want.iter().all(|(d, ms)| list.contains(&json!({"device": d, "delay": ms}))) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("раздача {now}, а нужна {want:?}");
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        drop(self.alsa.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// «Тише», кнопка или ползунок: ядро двигает регулятор Master.
fn station_volume(dir: &Path, percent: u8) {
    let text = format!("Simple mixer control 'Master',0\n  Mono:\n  Front Left: Playback 1 [{percent}%] [-22.80dB]\n");
    std::fs::write(dir.join("master.tmp"), text).unwrap();
    std::fs::rename(dir.join("master.tmp"), dir.join("master")).unwrap();
}

/// Процесс с именем и аргументами, с которыми ядро запускает BlueALSA в каждом из режимов.
fn fake_bluealsa(dir: &Path, source: bool) -> Child {
    let exe = dir.join("bluealsad");
    std::fs::write(&exe, "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let profile = if source { "a2dp-source" } else { "a2dp-sink" };
    Command::new(exe).args(["-p", profile, "--sbc-quality=high", "-S"]).kill_on_drop(true).spawn().unwrap()
}

#[tokio::test]
async fn works_like_on_the_station() {
    // Режим приёма: объясняем, что включить, и ничего не трогаем.
    let lab = Lab::start(false).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(lab.alsa_conf(), STATION_CONF);
    let answer = lab.command("подключи колонку jbl flip 5").await;
    assert!(answer.as_str().unwrap().contains("Передача"), "{answer}");
    assert!(lab.panel("connect", "", "").await["message"].as_str().unwrap().contains("Передача"));
    assert!(lab.playing().is_empty());
    drop(lab);

    let lab = Lab::start(true).await;
    assert_eq!(lab.command("какая колонка подключена").await, "Внешняя колонка не подключена. Знакомые: JBL Flip 5, SONY SRS-XB13.");

    // Чужие фразы остаются ядру и другим плагинам.
    for text in ["включи блютуз", "отключи колонку", "подключись к телефону", "какая погода"] {
        assert_eq!(lab.command(text).await, Value::Null, "{text}");
    }
    assert_eq!(lab.command("подключи блютуз колонку и включи джаз").await, json!({"passthrough": true}));

    // Голос: ответ сразу, результат позже.
    assert_eq!(lab.command("подключи колонку джей би эл флип пять").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert_eq!(lab.playing(), [JBL]);
    assert_eq!(lab.target(), JBL);
    assert!(lab.world.lock().unwrap()[0].trusted);

    // Колонка повторяет громкость Станции в смешанном режиме, но свои кнопки колонки не перебивает.
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));
    station_volume(&lab.dir, 45);
    lab.sounds_at(0, 45).await;
    lab.world.lock().unwrap()[0].volume = 0x1010;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(lab.world.lock().unwrap()[0].volume, 0x1010);
    station_volume(&lab.dir, 30);
    lab.sounds_at(0, 30).await;
    assert!(lab.tool(json!({"action":"mode","mode":"speaker"})).await.contains("Только Bluetooth-колонка"));

    // Беззвучный режим — дело ядра, даже когда колонка подключена.
    assert_eq!(lab.command("отключи звук колонки").await, Value::Null);
    assert_eq!(lab.command("отключи звук на блютуз колонке").await, json!({"passthrough": true}));
    assert_eq!(lab.playing(), [JBL]);

    // Переключение: прежняя колонка отключается, иначе ядро осталось бы на ней.
    assert_eq!(lab.tool(json!({"action": "connect", "name": "Sony"})).await, "Звук идёт на колонку SONY SRS-XB13.");
    assert_eq!(lab.playing(), [SONY]);
    lab.sounds_at(1, 30).await;
    assert_eq!(lab.tool(json!({"action": "status"})).await, "Подключена колонка SONY SRS-XB13.");

    // Новая колонка: поиск, сопряжение своим агентом, подключение. На первый вызов она не ответила.
    lab.world.lock().unwrap()[2].deaf = 1;
    assert_eq!(lab.tool(json!({"action": "connect", "name": "маршал"})).await, "Звук идёт на колонку Marshall Emberton.");
    assert_eq!(lab.playing(), [MARSHALL]);

    // Сопряжение сохранилось: иначе панель не покажет колонку в списке, а ядро не подключит её само.
    assert!(lab.world.lock().unwrap()[2].bonded, "ключ не сохранён");
    assert!(!*lab.pairable.lock().unwrap(), "Станция осталась открытой для сопряжения");

    // Колонка видна, но занята телефоном: две попытки и подсказка. Звук остаётся на прежней.
    lab.world.lock().unwrap()[4].deaf = 2;
    assert!(lab.command("подключи колонку гинзу двести четыре").await.as_str().unwrap().starts_with("Ищу рядом"));
    let text = lab.heard().await;
    assert!(text.contains("Ginzzu-204 не отвечает") && text.contains("телефону"), "{text}");
    assert_eq!(lab.world.lock().unwrap()[4].deaf, 0);
    assert!(!*lab.pairable.lock().unwrap(), "Станция осталась открытой для сопряжения");
    assert_eq!(lab.playing(), [MARSHALL]);

    // Освободилась: сопрягается, а после отключения остаётся знакомой, хотя ключ не сохранён.
    lab.world.lock().unwrap()[4].forgetful = true;
    assert_eq!(lab.tool(json!({"action": "connect", "name": "Ginzzu GM-204"})).await, "Звук идёт на колонку Ginzzu-204.");
    assert_eq!(lab.playing(), [GINZZU]);
    assert_eq!(lab.command("отключи колонку").await, "Отключаю Ginzzu-204.");
    assert_eq!(lab.heard().await, "Отключил Ginzzu-204. Звук снова на Станции.");
    assert!(!lab.world.lock().unwrap()[4].paired);
    assert!(lab.tool(json!({"action": "status"})).await.contains("Ginzzu-204"));
    assert_eq!(lab.command("подключи колонку гинзу").await, "Подключаю Ginzzu-204.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку Ginzzu-204.");
    // Обрыв: возвращается сама.
    {
        let mut world = lab.world.lock().unwrap();
        (world[4].audio, world[4].paired) = (false, false);
    }
    let started = tokio::time::Instant::now();
    while lab.playing().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(45), "Ginzzu не вернулась");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(lab.playing(), [GINZZU]);

    // Своё название из настроек.
    let names = json!({"auto_connect": true, "follow_volume": true, "names": [{"phrase": "Кухня", "device": "aa-bb-cc-dd-ee-01"}]});
    lab.plugin.call("configure", names.clone(), Duration::from_secs(5)).await.unwrap();
    assert_eq!(lab.command("переключись на колонку кухня").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    // Повтор громкости выключили на ходу: громкость не меняется (не сбрасывается в 100%).
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));
    station_volume(&lab.dir, 30);
    lab.sounds_at(0, 30).await;
    let mut off = names.clone();
    off["follow_volume"] = json!(false);
    lab.plugin.call("configure", off, Duration::from_secs(5)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let level30 = (30u16 * 127 + 50) / 100;
    assert_eq!(
        lab.world.lock().unwrap()[0].volume,
        level30 << 8 | level30,
        "true->false не должно менять громкость"
    );
    let mut on = names;
    on["follow_volume"] = json!(true);
    lab.plugin.call("configure", on, Duration::from_secs(5)).await.unwrap();
    lab.sounds_at(0, 30).await;
    assert!(lab.tool(json!({"action":"mode","mode":"speaker"})).await.contains("Только Bluetooth-колонка"));

    // Обрыв: колонка вернулась в сеть, плагин подключает её сам и молча.
    lab.world.lock().unwrap()[0].audio = false;
    let started = tokio::time::Instant::now();
    while lab.playing().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(45), "колонка не вернулась");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(lab.playing(), [JBL]);
    assert!(lab.said.lock().unwrap().is_empty());
    // После обрыва BlueALSA начала с полной громкости.
    lab.sounds_at(0, 30).await;

    // «Отключи» действует насовсем.
    assert_eq!(lab.command("отключи колонку").await, "Отключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Отключил JBL Flip 5. Звук снова на Станции.");
    assert_eq!(lab.target(), Value::Null);
    assert_eq!(lab.command("отключи блютуз колонку").await, "Внешняя колонка и так не подключена.");
    tokio::time::sleep(Duration::from_secs(22)).await;
    assert!(lab.playing().is_empty(), "фоновая проверка вернула отключённую колонку");

    // Выключенная колонка: понятная ошибка вместо тишины.
    lab.world.lock().unwrap()[1].on = false;
    assert_eq!(lab.command("подключи колонку сони").await, "Подключаю SONY SRS-XB13.");
    assert!(lab.command("подключи колонку jbl").await.as_str().unwrap().contains("ещё занимаюсь"));
    assert!(lab.heard().await.contains("SONY SRS-XB13 не отвечает"));

    assert!(lab.command("найди блютуз колонки").await.as_str().unwrap().starts_with("Ищу"));
    let found = lab.heard().await;
    assert!(found.contains("JBL Flip 5") && found.contains("Marshall Emberton") && !found.contains("Телефон"), "{found}");

    // Карточка в панели: список без телефона, затем выбор.
    let reply = lab.panel("connect", "", "").await;
    let options = reply["prompt"]["options"].as_array().unwrap();
    assert_eq!(options.len(), 4, "{reply}");
    assert!(options.iter().all(|o| o["value"] != PHONE));
    let step = reply["prompt"]["step"].as_str().unwrap();
    assert_eq!(lab.panel("connect", step, JBL).await["message"], "Звук идёт на колонку JBL Flip 5.");
    lab.sounds_at(0, 30).await;
    assert_eq!(lab.panel("disconnect", "", "").await["message"], "Отключил JBL Flip 5. Звук снова на Станции.");

    // Удаление плагина возвращает колонке полную громкость.
    assert_eq!(lab.panel("connect", step, JBL).await["message"], "Звук идёт на колонку JBL Flip 5.");
    lab.sounds_at(0, 30).await;
    lab.plugin.call("uninstall", Value::Null, Duration::from_secs(5)).await.unwrap();
    lab.sounds_at(0, 100).await;
}

/// Режимы: со Станцией, группа, обратно. Настройка ALSA подменяется настоящим монтированием,
/// поэтому тест нужно запускать в своём пространстве имён: `unshare -Urm`.
#[tokio::test]
async fn plays_on_several_speakers() {
    let lab = Lab::start(true).await;
    if !may_mount() {
        return;
    }
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    // Одна колонка тоже играет через раздачу, чтобы при её пропаже музыка перешла на Станцию.
    assert!(lab.alsa_conf().contains(" tee "));
    lab.shared(&[(JBL, 0)]).await;
    // Колонка только что подключена: первые секунды с ней вместе должна играть Станция.
    let route: Value = serde_json::from_slice(&std::fs::read(lab.dir.join("outputs.json")).unwrap()).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let left = route["settled"][JBL].as_u64().unwrap() as i64 - now as i64;
    assert!((1500..=3500).contains(&left), "колонке осталось просыпаться {left} мс");

    // Станция и колонка.
    let text = lab.tool(json!({"action": "mode", "mode": "speaker_and_station"})).await;
    assert_eq!(text, "Режим «Станция и Bluetooth-колонка». Звук идёт на колонку JBL Flip 5 и Станцию.");
    lab.shared(&[("default", 200), (JBL, 0)]).await;
    let conf = lab.alsa_conf();
    assert!(conf.contains("pcm.bluealsa_direct {") && conf.contains(" tee "), "{conf}");
    assert_eq!(
        lab.tool(json!({"action": "status"})).await,
        "Режим «Станция и Bluetooth-колонка». Звук идёт на колонку JBL Flip 5 и Станцию."
    );

    // Задержки из настроек применяются на ходу.
    let settings = |mode: &str| {
        let names = json!([{"phrase": "", "device": "JBL Flip 5", "delay": 30}, {"phrase": "—"}]);
        json!({"mode": mode, "station_delay": 260, "names": names})
    };
    lab.plugin.call("configure", settings("Станция и Bluetooth-колонка"), Duration::from_secs(5)).await.unwrap();
    lab.shared(&[("default", 260), (JBL, 30)]).await;

    // Группа: подключаются все знакомые колонки, телефон не трогаем.
    assert_eq!(lab.command("режим группа колонок").await, "Включаю режим «Группа Bluetooth-колонок».");
    assert_eq!(lab.heard().await, "Режим «Группа Bluetooth-колонок». Звук идёт на колонки JBL Flip 5, SONY SRS-XB13.");
    assert_eq!(lab.playing(), [JBL, SONY]);
    lab.shared(&[(JBL, 30), (SONY, 0)]).await;

    // Новая колонка входит в группу, прежние не отключаются. Громкость у всех одна.
    assert!(lab.command("добавь колонку маршал").await.as_str().unwrap().starts_with("Ищу рядом"));
    assert_eq!(lab.heard().await, "Звук идёт на колонки JBL Flip 5, Marshall Emberton, SONY SRS-XB13.");
    assert!(lab.tool(json!({"action":"mode","mode":"group_and_station"})).await.contains("и Станцию"));
    station_volume(&lab.dir, 40);
    for index in [0, 1, 2] {
        lab.sounds_at(index, 40).await;
    }
    assert!(lab.tool(json!({"action":"mode","mode":"group"})).await.contains("Группа Bluetooth-колонок"));
    lab.shared(&[(JBL, 30), (SONY, 0), (MARSHALL, 0)]).await;

    // Убрать одну; остальные играют. Выпавшая возвращается сама.
    assert_eq!(lab.command("убери колонку сони").await, "Отключаю SONY SRS-XB13.");
    assert_eq!(lab.heard().await, "Отключил SONY SRS-XB13. Звук идёт на колонки JBL Flip 5, Marshall Emberton.");
    lab.world.lock().unwrap()[2].audio = false;
    let started = tokio::time::Instant::now();
    while lab.playing() != [JBL, MARSHALL] {
        assert!(started.elapsed() < Duration::from_secs(45), "колонка не вернулась в группу");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Список колонок в панели: отключить, забыть.
    let list = lab.panel("speakers", "", "").await;
    assert_eq!(list["prompt"]["options"].as_array().unwrap().len(), 3, "{list}");
    assert!(list.to_string().contains("Marshall Emberton · играет"), "{list}");
    let card = lab.panel("speakers", "manage", MARSHALL).await;
    assert_eq!(card["prompt"]["options"][0]["label"], "Отключить", "{card}");
    let forget = card["prompt"]["options"][1]["value"].as_str().unwrap();
    assert!(lab.panel("speakers", "do", forget).await["message"].as_str().unwrap().starts_with("Забыл Marshall Emberton."));
    assert_eq!(lab.playing(), [JBL]);
    let card = lab.panel("speakers", "manage", SONY).await;
    assert_eq!(card["prompt"]["options"][0]["label"], "Добавить в группу", "{card}");
    let add = card["prompt"]["options"][0]["value"].as_str().unwrap();
    assert_eq!(lab.panel("speakers", "do", add).await["message"], "Звук идёт на колонки JBL Flip 5, SONY SRS-XB13.");

    // В настройках выбрали одну колонку: лишняя отключается.
    lab.plugin.call("configure", settings("Только Bluetooth-колонка"), Duration::from_secs(5)).await.unwrap();
    for _ in 0..100 {
        if lab.playing() == [JBL] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(lab.playing(), [JBL]);
    lab.shared(&[(JBL, 30)]).await;

    // Удаление плагина возвращает всё на место.
    assert!(lab.tool(json!({"action": "mode", "mode": "group_and_station"})).await.contains("и Станцию"));
    assert_ne!(lab.alsa_conf(), STATION_CONF);
    lab.plugin.call("uninstall", Value::Null, Duration::from_secs(5)).await.unwrap();
    assert_eq!(lab.alsa_conf(), STATION_CONF);
}

/// Выключение плагина в панели: ядро шлёт `shutdown`, а не `uninstall`, и ждёт ответа 600 мс.
#[tokio::test]
async fn turning_the_plugin_off_returns_the_station_sound() {
    let lab = Lab::start(true).await;
    if !may_mount() {
        return;
    }
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action": "mode", "mode": "speaker_and_station"})).await.contains("Станцию"));
    assert_ne!(lab.alsa_conf(), STATION_CONF);
    lab.plugin.call("shutdown", Value::Null, Duration::from_millis(600)).await.unwrap();
    // Плагин ещё завершается: за это время подмена не должна вернуться.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(lab.alsa_conf(), STATION_CONF);
    assert!(!lab.dir.join("outputs.json").exists());
}

/// Мелочи, на которых человек слышал неверный ответ.
#[tokio::test]
async fn small_requests_do_what_they_say() {
    let lab = Lab::start(true).await;
    // Ни колонки, ни Spotify: чужую просьбу не перехватываем и музыку Алисы не трогаем.
    assert_eq!(lab.command("режим спотифай").await, Value::Null);
    assert!(lab.asked.lock().unwrap().is_empty());

    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    // Названа другая знакомая колонка: играющую не отключаем. Непонятное слово не мешает.
    assert_eq!(lab.command("отключи колонку сони").await, "Колонка сони не подключена. Сейчас играет JBL Flip 5.");
    assert_eq!(lab.playing(), [JBL]);
    assert_eq!(lab.command("отключи колонку от станции").await, "Отключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Отключил JBL Flip 5. Звук снова на Станции.");
    // Знакомых колонок две, но последняя известна и после отключения.
    assert_eq!(lab.command("подключи колонку").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
}

/// Плагин зовёт выключенную колонку, а человек просит другую: ждать конца попытки он не должен.
#[tokio::test]
async fn background_reconnect_gives_way_to_a_person() {
    let lab = Lab::start(true).await;
    lab.command("подключи колонку jbl flip 5").await;
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    let before = {
        let mut world = lab.world.lock().unwrap();
        (world[0].on, world[0].audio) = (false, false);
        world[0].calls
    };
    let started = tokio::time::Instant::now();
    while lab.world.lock().unwrap()[0].calls == before {
        assert!(started.elapsed() < Duration::from_secs(45), "плагин не пробовал вернуть колонку");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(lab.command("подключи колонку сони").await, "Подключаю SONY SRS-XB13.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку SONY SRS-XB13.");
    assert_eq!(lab.playing(), [SONY]);
}

/// Одну колонку из группы забыли в панели ядра: остальные плагин всё равно возвращает.
#[tokio::test]
async fn a_forgotten_speaker_does_not_stop_the_rest_of_the_group() {
    let lab = Lab::start(true).await;
    if !may_mount() {
        return;
    }
    assert_eq!(lab.command("режим группа колонок").await, "Включаю режим «Группа Bluetooth-колонок».");
    assert_eq!(lab.heard().await, "Режим «Группа Bluetooth-колонок». Звук идёт на колонки JBL Flip 5, SONY SRS-XB13.");
    assert_eq!(lab.target(), JBL, "первой в списке должна быть забытая");
    {
        let mut world = lab.world.lock().unwrap();
        (world[0].audio, world[0].hidden) = (false, true);
        world[1].audio = false;
    }
    let started = tokio::time::Instant::now();
    while lab.playing() != [SONY] {
        assert!(started.elapsed() < Duration::from_secs(45), "вторая колонка не вернулась");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn may_mount() -> bool {
    let root = std::fs::read_to_string("/proc/self/uid_map").unwrap().trim_start().starts_with("0 ") && unsafe { libc::geteuid() } == 0;
    if !root {
        eprintln!("пропущен: нужны права на монтирование (unshare -Urm)");
    }
    root
}

impl Lab {
    /// Дождаться, пока основной звук Станции будет подменён для Алисы или вернётся на место.
    async fn alice_moved(&self, moved: bool) -> String {
        let read = |name: &str| std::fs::read_to_string(self.dir.join(name)).unwrap();
        for _ in 0..80 {
            let (station, main) = (read("station.conf"), read("main.conf"));
            if moved && station.contains(" alice ") && main != MAIN_CONF || !moved && station == STATION_SOUND && main == MAIN_CONF {
                return station;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("подмена: нужна {moved}, а сейчас\n{}", read("station.conf"));
    }
}

/// Музыку Алисы переносим только по желанию и только пока есть куда. Не вышло — всё возвращаем.
#[tokio::test]
async fn moves_the_music_of_alice() {
    let lab = Lab::start(true).await;
    if !may_mount() {
        return;
    }
    let maind = fake_alice();
    let configure = async |on: bool| {
        lab.plugin.call("configure", json!({"alice_music": on}), Duration::from_secs(5)).await.unwrap();
    };

    // Выключено: звук Алисы не тронут, а на странице сказано почему.
    lab.command("подключи колонку jbl flip 5").await;
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    tokio::time::sleep(Duration::from_secs(2)).await;
    lab.alice_moved(false).await;
    let status = lab.panel("status", "", "").await["message"].as_str().unwrap().to_owned();
    assert!(status.starts_with("Подключена колонка JBL Flip 5. Музыка, которую включила Алиса, остаётся"), "{status}");
    assert_eq!(lab.command("какая колонка подключена").await, "Подключена колонка JBL Flip 5.");

    configure(true).await;
    let conf = lab.alice_moved(true).await;
    if let Ok(dir) = std::env::var("DUMP_DIR") {
        std::fs::write(Path::new(&dir).join("patched.conf"), &conf).unwrap();
    }
    let checks = std::fs::read_to_string(lab.dir.join("checks")).unwrap();
    let tail = " -q -D default -t raw -r 48000 -c 2 -f S16_LE /dev/null";
    assert!(checks.starts_with(&format!("{tail}\n2{tail}\n")), "проверены и Джарвис, и Алиса: {checks}");
    assert!(checks.contains("bluealsa_direct"), "колонка не занята заранее: {checks}");
    assert_eq!(lab.panel("status", "", "").await["message"], "Подключена колонка JBL Flip 5.");

    // Колонки нет — звук Алисы как на заводе. Вернулась — снова идёт на неё.
    lab.command("отключи колонку").await;
    lab.alice_moved(false).await;
    lab.command("подключи колонку jbl flip 5").await;
    lab.alice_moved(true).await;
    configure(false).await;
    lab.alice_moved(false).await;

    // Динамик после подмены не открылся: Станция не должна замолчать.
    std::fs::write(lab.dir.join("mute"), "").unwrap();
    configure(true).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    lab.alice_moved(false).await;
    let status = lab.panel("status", "", "").await["message"].as_str().unwrap().to_owned();
    assert!(status.ends_with("она остаётся на динамике Станции."), "{status}");
    std::fs::remove_file(lab.dir.join("mute")).unwrap();

    // Удаление плагина и выключенная Алиса.
    configure(false).await;
    configure(true).await;
    lab.alice_moved(true).await;
    drop(maind);
    lab.alice_moved(false).await;
    lab.plugin.call("uninstall", Value::Null, Duration::from_secs(5)).await.unwrap();
    lab.alice_moved(false).await;
}

/// Проигрыватель Алисы: по нему плагин видит, что она работает, и узнаёт её звук.
fn fake_alice() -> Child {
    let mut maind = Command::new("/bin/sh");
    maind.arg0("/system/vendor/quasar/maind").args(["-c", "while :; do sleep 1; done", "--mediad"]).env("MALLOC_ARENA_MAX", "2");
    maind.kill_on_drop(true).spawn().unwrap()
}

/// «Переключись на Spotify» и «переключись на Алису»: голосом, через ассистента и через сам Soloist.
#[tokio::test]
async fn switches_between_alice_and_spotify() {
    let lab = Lab::start(true).await;
    if !may_mount() {
        return;
    }
    let _maind = fake_alice();
    let configure = async |on: bool| {
        lab.plugin.call("configure", json!({"alice_music": on}), Duration::from_secs(5)).await.unwrap();
    };
    configure(true).await;
    lab.command("подключи колонку jbl flip 5").await;
    lab.alice_moved(true).await;

    // Spotify на Станции нет: честно говорим об этом, но музыку Алисы отключаем и ставим на паузу.
    assert!(lab.command("переключись на спотифай").await.as_str().unwrap().contains("Spotify на этой Станции не нашёл"));
    lab.alice_moved(false).await;
    let pause = b"\x1c\0\0\0\xe2\x0f\x15\x3a\x0fAliceCapability\x42\x02\x08\x06\xe8\x0f\xd2\x01";
    assert_eq!(*lab.asked.lock().unwrap(), [pause.to_vec()]);
    let status = lab.panel("status", "", "").await["message"].as_str().unwrap().to_owned();
    assert!(status.contains("отключена голосом"), "{status}");

    let soloist = lab.dir.join("soloist");
    for dir in ["bin", "scripts", "data/requests"] {
        std::fs::create_dir_all(soloist.join(dir)).unwrap();
    }
    let root = soloist.display();
    std::fs::write(soloist.join("bin/soloist-cli"), format!("echo \"$*\" >> {root}/calls; echo \"$2\" > {root}/data/requests/mode_state\n")).unwrap();
    std::fs::write(soloist.join("scripts/control.sh"), format!("echo \"$*\" >> {root}/calls\n")).unwrap();
    let calls = async |want: &str| {
        for _ in 0..50 {
            if std::fs::read_to_string(soloist.join("calls")).unwrap_or_default() == want {
                return std::fs::remove_file(soloist.join("calls")).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("Soloist: {:?}, а нужно {want:?}", std::fs::read_to_string(soloist.join("calls")));
    };

    assert_eq!(lab.command("Джарвис, переключись на Алису").await, "Готово, на колонку снова идёт музыка Яндекса. Можно включать.");
    calls("mode yandex\npause\n").await;
    lab.alice_moved(true).await;
    assert_eq!(lab.asked.lock().unwrap().len(), 1, "Алису ставить на паузу не нужно");

    let answer = lab.tool(json!({"action": "music", "source": "spotify"})).await;
    assert!(answer.starts_with("Переключаю на Spotify."), "{answer}");
    calls("mode spotify\nplay\n").await;
    lab.alice_moved(false).await;
    assert_eq!(lab.asked.lock().unwrap().len(), 2);
    // Колонку по-прежнему держит тот же процесс, но музыку Алисы на неё не пускает.
    let route: Value = serde_json::from_slice(&std::fs::read(lab.dir.join("outputs.json")).unwrap()).unwrap();
    assert_eq!(route["alice_off"], true);
    assert!(lab.dir.join("alice.sock").exists());

    // «Алиса, режим Яндекс» и «Алиса, режим Спотифай» Soloist выполняет сам, а мы следуем за ним.
    tokio::time::sleep(Duration::from_secs(4)).await;
    std::fs::write(soloist.join("data/requests/mode_state"), "yandex\n").unwrap();
    lab.alice_moved(true).await;
    std::fs::write(soloist.join("data/requests/mode_state"), "spotify\n").unwrap();
    lab.alice_moved(false).await;

    // Сказали самой Алисе. Она включит музыку примерно через секунду, и к этому времени всё должно быть готово.
    let tell_alice = |text: &str| {
        let line = format!("[7:8] [2026-12-27 14:44:47.044] [sdk] [info] [a.cpp:414] onAliceStateChanged: BUSY, recognizedPhrase='{text}'\n");
        let mut log = std::fs::File::options().append(true).create(true).open(lab.dir.join("maind.log")).unwrap();
        std::io::Write::write_all(&mut log, line.as_bytes()).unwrap();
    };
    let begin = tokio::time::Instant::now();
    tell_alice("Переключи музыку на яндекс музыку");
    lab.alice_moved(true).await;
    let took = begin.elapsed().as_millis();
    eprintln!("музыка Алисы готова идти на колонку через {took} мс");
    assert!(took < 900);
    calls("mode yandex\npause\n").await;
    tell_alice("Включи группу алиса");
    tell_alice("Переключи музыку на спотифай");
    lab.alice_moved(false).await;
    calls("mode spotify\nplay\n").await;
    assert_eq!(lab.asked.lock().unwrap().len(), 3);

    // Перемена в настройках важнее сказанного раньше.
    configure(false).await;
    configure(true).await;
    lab.alice_moved(true).await;
    assert_eq!(lab.command("отключи музыку алисы").await, "Музыку Яндекса на колонку больше не вывожу.");
    lab.alice_moved(false).await;
    assert!(!soloist.join("calls").exists(), "Soloist трогать не просили");
}

#[tokio::test]
async fn toggle_false_to_true_writes_station_level_even_if_same() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));

    // Станция 30, follow=true -> 30% (sync активен только в смешанном режиме)
    station_volume(&lab.dir, 30);
    lab.sounds_at(0, 30).await;

    // follow=false
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    // внешне world[0].volume=60%
    let level60 = (60u16 * 127 + 50) / 100;
    lab.world.lock().unwrap()[0].volume = level60 << 8 | level60;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(lab.world.lock().unwrap()[0].volume, level60 << 8 | level60);

    // configure follow_volume=true -> sounds_at(0,30)
    lab.plugin
        .call("configure", json!({"follow_volume": true, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    lab.sounds_at(0, 30).await;
}

#[tokio::test]
async fn toggle_true_to_false_leaves_volume() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));

    // Станция 30, follow=true -> 30% (sync активен только в смешанном режиме)
    station_volume(&lab.dir, 30);
    lab.sounds_at(0, 30).await;

    // configure follow_volume=false -> 1.5 c, всё ещё 30% (не 100)
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let level30 = (30u16 * 127 + 50) / 100;
    assert_eq!(
        lab.world.lock().unwrap()[0].volume,
        level30 << 8 | level30,
        "true->false не должно менять громкость"
    );
}

fn volumes_json(dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("volumes.json")).unwrap_or_else(|_| b"{}".to_vec())).unwrap()
}

async fn wait_volumes_json(dir: &Path, want: Value) {
    for _ in 0..60 {
        let now = std::fs::read(dir.join("volumes.json")).ok().and_then(|r| serde_json::from_slice(&r).ok()).unwrap_or(Value::Null);
        if now == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("volumes.json = {:?}, want {}", std::fs::read_to_string(dir.join("volumes.json")).ok(), want);
}


#[tokio::test]
async fn render_hides_controls_when_sync_on_or_no_links() {
    let lab = Lab::start(true).await;
    // follow=true by default, no links
    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    assert_eq!(v, json!({"controls": []}));

    // connect a speaker, BT-only + follow=true => controls ARE shown (sync неактивен)
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    let controls = v["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 1, "BT-only+follow=true должен отдавать контролы: {v}");
    assert_eq!(controls[0]["id"], JBL);

    // mixed + follow=true => controls hidden (sync active)
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));
    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    assert_eq!(v, json!({"controls": []}));
}

#[tokio::test]
async fn render_single_and_group_controls() {
    let lab = Lab::start(true).await;
    if !may_mount() {
        return;
    }
    // connect two speakers in group mode
    assert_eq!(lab.command("режим группа колонок").await, "Включаю режим «Группа Bluetooth-колонок».");
    assert_eq!(
        lab.heard().await,
        "Режим «Группа Bluetooth-колонок». Звук идёт на колонки JBL Flip 5, SONY SRS-XB13."
    );
    // follow=false
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;

    // group -> one control id="group", value = first by MAC (JBL ..01)
    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    let controls = v["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 1, "{v}");
    assert_eq!(controls[0]["id"], "group");
    assert_eq!(controls[0]["label"], "Громкость группы");
    // JBL is first by MAC (..01), volume is FULL => 100%
    assert_eq!(controls[0]["value"], 100);
    assert_eq!(controls[0]["min"], 0);
    assert_eq!(controls[0]["max"], 100);
    assert_eq!(controls[0]["step"], 5);
    assert_eq!(controls[0]["unit"], "%");

    // switch to non-group mode (single speaker) -> per-MAC control
    let text = lab.tool(json!({"action": "mode", "mode": "speaker"})).await;
    assert!(text.contains("Только Bluetooth-колонка"), "{text}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    let controls = v["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 1, "{v}");
    let id = controls[0]["id"].as_str().unwrap();
    assert!(id == JBL || id == SONY, "{v}");
    assert_eq!(controls[0]["value"], 100);
    let label = controls[0]["label"].as_str().unwrap();
    assert!(label == "JBL Flip 5" || label == "SONY SRS-XB13", "{v}");
}

#[tokio::test]
async fn render_two_controls_in_non_group_mode() {
    let lab = Lab::start(true).await;
    // connect JBL, then add SONY as a second PCM (2 links, non-group mode)
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    {
        let mut world = lab.world.lock().unwrap();
        let sony = &mut world[1];
        sony.audio = true;
        sony.sequence += 1;
        sony.volume = FULL;
    }
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    let controls = v["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 2, "{v}");
    assert_eq!(controls[0]["id"], JBL);
    assert_eq!(controls[0]["label"], "JBL Flip 5");
    assert_eq!(controls[0]["value"], 100);
    assert_eq!(controls[1]["id"], SONY);
    assert_eq!(controls[1]["label"], "SONY SRS-XB13");
    assert_eq!(controls[1]["value"], 100);
}

#[tokio::test]
async fn set_control_writes_pcm_and_volumes_json() {
    let lab = Lab::start(true).await;
    if !may_mount() {
        return;
    }
    // group with two speakers
    assert_eq!(lab.command("режим группа колонок").await, "Включаю режим «Группа Bluetooth-колонок».");
    assert_eq!(
        lab.heard().await,
        "Режим «Группа Bluetooth-колонок». Звук идёт на колонки JBL Flip 5, SONY SRS-XB13."
    );
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;

    // group set -> both PCM and both MACs in volumes.json
    let res = lab.plugin
        .call("panel.volume.set", json!({"id": "group", "value": 40}), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(res["controls"][0]["id"], "group");
    assert_eq!(res["controls"][0]["value"], 40);
    lab.sounds_at(0, 40).await;
    lab.sounds_at(1, 40).await;
    wait_volumes_json(&lab.dir, json!({JBL: 40, SONY: 40})).await;
    let meta = std::fs::metadata(lab.dir.join("volumes.json")).unwrap().permissions().mode() & 0o777;
    assert_eq!(meta, 0o600);

    // single speaker mode: set by MAC
    let text = lab.tool(json!({"action": "mode", "mode": "speaker"})).await;
    assert!(text.contains("Только Bluetooth-колонка"), "{text}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    let id = v["controls"][0]["id"].as_str().unwrap().to_owned();
    assert!(id == JBL || id == SONY, "{v}");
    let res = lab.plugin
        .call("panel.volume.set", json!({"id": id, "value": 55}), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(res["controls"][0]["value"], 55);
    let idx = if id == JBL { 0 } else { 1 };
    lab.sounds_at(idx, 55).await;
    // the other stays as set before
    let other = if id == JBL { SONY } else { JBL };
    let vols = volumes_json(&lab.dir);
    assert_eq!(vols[&id], 55);
    assert_eq!(vols[other], 40);

    // bad value/id -> Err
    let bad = lab.plugin.call("panel.volume.set", json!({"id": JBL, "value": "oops"}), Duration::from_secs(5)).await;
    assert!(bad.is_err());
    let bad = lab.plugin.call("panel.volume.set", json!({"id": "AA:BB:CC:DD:EE:99", "value": 10}), Duration::from_secs(5)).await;
    assert!(bad.is_err());
}

#[tokio::test]
async fn restores_saved_level_after_reconnect() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;

    // save 35%
    lab.plugin
        .call("panel.volume.set", json!({"id": JBL, "value": 35}), Duration::from_secs(5))
        .await
        .unwrap();
    lab.sounds_at(0, 35).await;
    wait_volumes_json(&lab.dir, json!({JBL: 35})).await;

    // disconnect (audio=false)
    {
        let mut world = lab.world.lock().unwrap();
        world[0].audio = false;
    }
    tokio::time::sleep(Duration::from_millis(1200)).await;

    // reconnect: audio=true, sequence+1, Volume=FULL
    {
        let mut world = lab.world.lock().unwrap();
        let d = &mut world[0];
        d.audio = true;
        d.sequence += 1;
        d.volume = FULL;
    }
    lab.sounds_at(0, 35).await;
}

#[tokio::test]
async fn external_button_change_updates_volumes_json() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;

    // external button: change raw volume to 70% (no panel.set)
    let level = ((70u16 * 127 + 50) / 100) as u8;
    {
        let mut world = lab.world.lock().unwrap();
        world[0].volume = ((level as u16) << 8) | (level as u16);
    }
    wait_volumes_json(&lab.dir, json!({JBL: 70})).await;
    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    assert_eq!(v["controls"][0]["value"], 70);
}

#[tokio::test]
async fn follow_toggle_does_not_change_volume() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));

    // sync -> manual: громкость не должна прыгнуть
    station_volume(&lab.dir, 30);
    lab.sounds_at(0, 30).await;
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let level30 = (30u16 * 127 + 50) / 100;
    assert_eq!(lab.world.lock().unwrap()[0].volume, level30 << 8 | level30);

    // manual -> sync: громкость Станции применяется снова
    lab.plugin
        .call("configure", json!({"follow_volume": true, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    lab.sounds_at(0, 30).await;
}

#[tokio::test]
async fn release_restores_full_volume() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    // set to 40% so we can observe restore to 100%
    lab.plugin
        .call("panel.volume.set", json!({"id": JBL, "value": 40}), Duration::from_secs(5))
        .await
        .unwrap();
    lab.sounds_at(0, 40).await;

    lab.plugin.call("uninstall", Value::Null, Duration::from_secs(5)).await.unwrap();
    lab.sounds_at(0, 100).await;
}

#[tokio::test]
async fn set_control_rejected_when_sync_on() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));
    let err = lab.plugin
        .call("panel.volume.set", json!({"id": JBL, "value": 40}), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(err.contains("Громкость синхронизируется"), "{err}");
}

#[tokio::test]
async fn stale_snapshot_after_set_control_does_not_lose_target() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;

    // Панель ставит 40%.
    let res = lab.plugin
        .call("panel.volume.set", json!({"id": JBL, "value": 40}), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(res["controls"][0]["value"], 40);
    wait_volumes_json(&lab.dir, json!({JBL: 40})).await;

    // Имитируем stale snapshot на коротком окне: мир показывает 100%.
    {
        let mut world = lab.world.lock().unwrap();
        world[0].volume = FULL;
    }
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let vols = volumes_json(&lab.dir);
    assert_eq!(vols[JBL], 40, "stale snapshot overwrote target: {vols}");

    // Реальное значение стало целевым — pending снимается.
    let level40 = ((40u16 * 127 + 50) / 100) as u8;
    {
        let mut world = lab.world.lock().unwrap();
        world[0].volume = ((level40 as u16) << 8) | (level40 as u16);
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // После подтверждения target внешние изменения снова отслеживаются.
    let level70 = ((70u16 * 127 + 50) / 100) as u8;
    {
        let mut world = lab.world.lock().unwrap();
        world[0].volume = ((level70 as u16) << 8) | (level70 as u16);
    }
    wait_volumes_json(&lab.dir, json!({JBL: 70})).await;
}

/// Повтор выключили на 30 %: колонка держит 30 % и после обрыва, а новая начинает с того же уровня.
#[tokio::test]
async fn volume_after_sync_off_survives_a_reconnect() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));
    station_volume(&lab.dir, 30);
    lab.sounds_at(0, 30).await;
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    lab.sounds_at(0, 30).await;
    lab.reconnect(0).await;
    lab.sounds_at(0, 30).await;
    // Громкость Станции на колонки больше не действует.
    station_volume(&lab.dir, 80);
    lab.reconnect(1).await;
    lab.sounds_at(1, 30).await;
    wait_volumes_json(&lab.dir, json!({JBL: 30, SONY: 30})).await;

    // Выбранное ползунком важнее уровня, оставшегося от Станции.
    lab.plugin.call("panel.volume.set", json!({"id": SONY, "value": 60}), Duration::from_secs(5)).await.unwrap();
    lab.sounds_at(1, 60).await;
    lab.reconnect(1).await;
    lab.sounds_at(1, 60).await;
    lab.sounds_at(0, 30).await;
}

/// BT-only + follow_volume=true (default): Master не копируется, контролы доступны, set работает.
#[tokio::test]
async fn bt_only_ignores_station_volume_and_offers_controls() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");

    // D3-сид дал 100% (station_volume по умолчанию 100). Меняем Master на 30 — BT не должен следовать.
    station_volume(&lab.dir, 30);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let level30 = (30u16 * 127 + 50) / 100;
    assert_ne!(
        lab.world.lock().unwrap()[0].volume,
        level30 << 8 | level30,
        "BT-only: Master не должен копироваться в BT"
    );

    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    let controls = v["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 1, "{v}");
    assert_eq!(controls[0]["id"], JBL);

    let res = lab.plugin
        .call("panel.volume.set", json!({"id": JBL, "value": 40}), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(res["controls"][0]["value"], 40);
    lab.sounds_at(0, 40).await;
    wait_volumes_json(&lab.dir, json!({JBL: 40})).await;
}

/// Свежий BT-only старт (held/volumes.json пусты): сидируем громкость BT от текущего Master один раз.
#[tokio::test]
async fn fresh_bt_only_seeds_held_from_station_once() {
    let lab = Lab::start(true).await;
    station_volume(&lab.dir, 45);

    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    lab.sounds_at(0, 45).await;

    // Дальше Master меняется — BT остаётся на 45 (независим).
    station_volume(&lab.dir, 70);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let level45 = (45u16 * 127 + 50) / 100;
    assert_eq!(
        lab.world.lock().unwrap()[0].volume,
        level45 << 8 | level45,
        "после сида BT не должен следовать за Master"
    );
}

/// Смешанный режим + follow_volume=true: sync как раньше.
#[tokio::test]
async fn mixed_sync_still_copies_master() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));

    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    assert_eq!(v, json!({"controls": []}));
    let err = lab.plugin
        .call("panel.volume.set", json!({"id": JBL, "value": 40}), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(err.contains("Громкость синхронизируется"), "{err}");

    station_volume(&lab.dir, 55);
    lab.sounds_at(0, 55).await;
}

/// Смешанный режим + follow_volume=false: BT независим, Master не копируется.
#[tokio::test]
async fn mixed_manual_is_independent() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;

    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    let controls = v["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 1, "{v}");

    lab.plugin
        .call("panel.volume.set", json!({"id": JBL, "value": 35}), Duration::from_secs(5))
        .await
        .unwrap();
    lab.sounds_at(0, 35).await;
    wait_volumes_json(&lab.dir, json!({JBL: 35})).await;

    station_volume(&lab.dir, 80);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let level35 = (35u16 * 127 + 50) / 100;
    assert_eq!(
        lab.world.lock().unwrap()[0].volume,
        level35 << 8 | level35,
        "mixed+manual: Master не должен копироваться"
    );
}

/// mixed(sync on) -> BT-only: громкость BT не прыгает, контролы появляются.
#[tokio::test]
async fn mode_switch_sync_to_bt_only_keeps_level() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));

    station_volume(&lab.dir, 60);
    lab.sounds_at(0, 60).await;

    assert!(lab.tool(json!({"action":"mode","mode":"speaker"})).await.contains("Только Bluetooth-колонка"));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let level60 = (60u16 * 127 + 50) / 100;
    assert_eq!(
        lab.world.lock().unwrap()[0].volume,
        level60 << 8 | level60,
        "при переходе в BT-only громкость не должна прыгать"
    );

    let v = lab.plugin.call("panel.volume.render", json!({}), Duration::from_secs(5)).await.unwrap();
    let controls = v["controls"].as_array().unwrap();
    assert_eq!(controls.len(), 1, "{v}");
    assert_eq!(controls[0]["id"], JBL);
}

/// BT-only manual (per-MAC сохранён) -> mixed+sync: Master побеждает, volumes.json сохраняется.
#[tokio::test]
async fn returning_to_mixed_sync_restores_master_and_keeps_volumes_json() {
    let lab = Lab::start(true).await;
    assert_eq!(lab.command("подключи колонку jbl flip 5").await, "Подключаю JBL Flip 5.");
    assert_eq!(lab.heard().await, "Звук идёт на колонку JBL Flip 5.");

    // BT-only manual: сохраняем per-MAC 35.
    lab.plugin
        .call("configure", json!({"follow_volume": false, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    lab.plugin
        .call("panel.volume.set", json!({"id": JBL, "value": 35}), Duration::from_secs(5))
        .await
        .unwrap();
    lab.sounds_at(0, 35).await;
    wait_volumes_json(&lab.dir, json!({JBL: 35})).await;

    // Возвращаемся в mixed+sync: Master (100 по умолчанию) должен победить.
    lab.plugin
        .call("configure", json!({"follow_volume": true, "auto_connect": false}), Duration::from_secs(5))
        .await
        .unwrap();
    assert!(lab.tool(json!({"action":"mode","mode":"speaker_and_station"})).await.contains("Станцию"));
    lab.sounds_at(0, 100).await;

    // per-MAC значение в volumes.json осталось.
    wait_volumes_json(&lab.dir, json!({JBL: 35})).await;
}
