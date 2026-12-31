// SPDX-License-Identifier: GPL-3.0-or-later

//! Подмена устройства ALSA `bluealsa`, на которое играет ядро. Ядро умеет выводить звук только на одну
//! колонку и обрывает музыку, если она пропала. Поэтому мы просим ALSA отдавать звук процессу `tee`:
//! он играет на всех нужных колонках, а при пропаже переводит музыку на Станцию.
//! Файлы Станции не меняются: поверх настройки монтируется наша копия, и после перезагрузки её нет.
//!
//! Так же, но отдельно и только по желанию, подменяется основное устройство `default` для процессов Алисы:
//! тогда на колонки идёт и та музыка, которую включила она.

use crate::alice::Mark;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

/// Настоящее устройство под подменой. Через него раздача играет на остальные колонки.
pub const DIRECT: &str = "bluealsa_direct";
const HEAD: &str = "pcm.bluealsa {";
const COPY: &str = "bluealsa.conf";
/// Маршрут раздачи: его пишет плагин и читает `tee`.
pub const ROUTE: &str = "outputs.json";

fn find() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("BT_SPEAKERS_ALSA_CONF") {
        return Some(path.into());
    }
    let dirs = ["/etc/alsa/conf.d", "/usr/share/alsa/alsa.conf.d"];
    let files = dirs.iter().filter_map(|d| fs::read_dir(d).ok()).flatten().flatten().map(|e| e.path());
    files.filter(|p| fs::read_to_string(p).is_ok_and(|t| t.contains(HEAD))).min()
}

/// Настройка Станции, в которой `bluealsa` отдаёт музыку и голос команде `tee`. Микрофон гарнитуры
/// (профиль sco) по-прежнему идёт напрямую. Если плагина уже нет, `aplay` играет на одну колонку, как раньше.
fn render(original: &str, exe: &str, route: &str) -> Option<String> {
    // Пути попадут внутрь команды оболочки и строки ALSA.
    let plain = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
    if !plain(exe) || !plain(route) || original.matches(HEAD).count() != 1 {
        return None;
    }
    // Параметры устройства (DEV, PROFILE и прочие) у версий BlueALSA разные, поэтому берём их как есть.
    let args = original.split_once(HEAD)?.1.split_once("\n\ttype ")?.0;
    if !args.contains("@args.DEV") || !args.contains("@args.PROFILE") {
        return None;
    }
    let real = original.replacen(HEAD, &format!("pcm.{DIRECT} {{"), 1);
    let given = "\t@args [ DEV ]\n\t@args.DEV { type string }";
    Some(format!(
        "{real}
# Плагин bt-speakers: звук сразу на несколько колонок.
pcm.bt_speakers_a2dp {{
{given}
\ttype null
}}
pcm.bt_speakers_sco {{
{given}
\ttype plug
\tslave.pcm {{ @func concat strings [ \"{DIRECT}:DEV=\" $DEV \",PROFILE=sco\" ] }}
}}
{HEAD}{args}
\ttype file
\tslave.pcm {{ @func concat strings [ \"bt_speakers_\" $PROFILE \":DEV=\" $DEV ] }}
\tfile {{
\t\t@func concat
\t\tstrings [
\t\t\t\"|if [ -x {exe} ]; then exec {exe} tee {route} \" $DEV \" \" $PROFILE \" %r %c %f; \"
\t\t\t\"else exec aplay -q -D {DIRECT}:DEV=\" $DEV \",PROFILE=\" $PROFILE \" -t raw -r %r -c %c -f %f; fi\"
\t\t]
\t}}
\tformat raw
}}
"
    ))
}

/// Основная настройка звука Станции и файл, с которого ALSA начинает чтение.
fn station_files() -> (PathBuf, PathBuf) {
    let path = |key: &str, usual: &str| std::env::var(key).unwrap_or_else(|_| usual.into()).into();
    (path("BT_SPEAKERS_ASOUND", "/etc/asound.conf"), path("BT_SPEAKERS_ALSA_MAIN", "/usr/share/alsa/alsa.conf"))
}

const DEFAULT: &str = "pcm.!default {";
/// Устройство по-прежнему ведёт на динамик: им играют все, кроме Алисы.
const OUT: &str = "bt_speakers_out_";
const ALICE_COPIES: [&str; 2] = ["asound.conf", "alsa.conf"];
const STAMP: &str = "# bt-speakers";

/// Содержимое фигурных скобок, которые открываются в самом начале `text`.
fn block(text: &str) -> Option<&str> {
    let (mut depth, mut comment) = (0, false);
    for (i, c) in text.char_indices() {
        match c {
            '\n' => comment = false,
            '#' => comment = true,
            _ if comment => {}
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[..=i]);
                }
            }
            _ if depth == 0 => return None,
            _ => {}
        }
    }
    None
}

/// Настройка Станции, в которой процессы Алисы (их выдаёт переменная окружения `mark`) играют в `bt-speakers alice`,
/// а все остальные — как раньше. Запись с микрофонов не трогаем.
fn render_station(original: &str, mark: &Mark, exe: &str, route: &str) -> Option<String> {
    let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
    let Mark { key, value } = mark;
    if ![key, value, exe, route].into_iter().all(plain) || original.contains(STAMP) || original.matches(DEFAULT).count() != 1 {
        return None;
    }
    let default = block(&original[original.find(DEFAULT)? + DEFAULT.len() - 1..])?;
    if !default.contains("playback.pcm") {
        return None;
    }
    Some(format!(
        "{original}
{STAMP}: музыка Алисы на Bluetooth-колонках.
pcm.{OUT}none {default}
pcm.bt_speakers_null {{
\ttype null
}}
pcm.\"{OUT}{value}\" {{
\ttype file
\tslave.pcm bt_speakers_null
\tfile \"|if [ -x {exe} ]; then exec {exe} alice {route} %r %c %f; else unset {key} LD_PRELOAD LD_LIBRARY_PATH; exec aplay -q -D default -t raw -r %r -c %c -f %f; fi\"
\tformat raw
}}
pcm.default.!playback {{
\tpcm {{
\t\t@func refer
\t\tname {{ @func concat strings [ \"pcm.{OUT}\" {{ @func getenv vars [ {key} ] default none }} ] }}
\t}}
}}
"
    ))
}

async fn system(command: &str, args: &[&str]) -> Result<(), String> {
    run(command, args, None).await
}

async fn run(command: &str, args: &[&str], mark: Option<&Mark>) -> Result<(), String> {
    let mut child = Command::new("/bin/sh");
    child.arg("-c").arg(format!("exec {command} \"$@\"")).arg(command).args(args);
    child.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").kill_on_drop(true);
    if let Some(mark) = mark {
        child.env(&mark.key, &mark.value);
    }
    match timeout(Duration::from_secs(3), child.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(format!("{command}: {}", String::from_utf8_lossy(&out.stderr).trim())),
        Ok(Err(e)) => Err(format!("{command}: {e}")),
        Err(_) => Err(format!("{command}: timeout")),
    }
}

fn mounted(conf: &Path) -> bool {
    fs::read_to_string(conf).is_ok_and(|t| t.contains(&format!("pcm.{DIRECT} {{")))
}

/// Включить раздачу. Повторный вызов ничего не меняет.
pub async fn enable() -> Result<(), String> {
    let failed = |e: String| {
        eprintln!("bt-speakers: раздача звука: {e}");
        "На этой Станции не получилось включить звук на нескольких колонках.".to_owned()
    };
    let conf = find().ok_or_else(|| failed("нет настройки pcm.bluealsa".into()))?;
    let here = std::env::current_dir().map_err(|e| failed(e.to_string()))?;
    let exe = std::env::current_exe().map_err(|e| failed(e.to_string()))?;
    let (exe, route) = (exe.to_string_lossy().into_owned(), here.join(ROUTE).to_string_lossy().into_owned());
    if mounted(&conf) {
        if fs::read_to_string(&conf).is_ok_and(|t| t.contains(&format!(" exec {exe} tee {route} "))) {
            return Ok(());
        }
        disable().await;
    }
    let original = fs::read_to_string(&conf).map_err(|e| failed(e.to_string()))?;
    let text = render(&original, &exe, &route).ok_or_else(|| failed("незнакомый вид настройки pcm.bluealsa".into()))?;
    fs::write(COPY, text).map_err(|e| failed(e.to_string()))?;
    let copy = here.join(COPY);
    system("mount", &["-o", "bind", &copy.to_string_lossy(), &conf.to_string_lossy()]).await.map_err(failed)
}

/// Вернуть настройку Станции.
pub async fn disable() {
    let Some(conf) = find() else { return };
    for _ in 0..3 {
        if !mounted(&conf) {
            return;
        }
        if let Err(e) = system("umount", &[&conf.to_string_lossy()]).await {
            eprintln!("bt-speakers: раздача звука: {e}");
            return;
        }
    }
}

/// Снять подмену сразу: ядро даёт плагину на `shutdown` около 600 мс.
pub fn disable_sync() {
    if let Some(conf) = find() {
        umount_sync(&conf, || mounted(&conf));
    }
    let (station, main) = station_files();
    umount_sync(&station, || stamped(&station));
    umount_sync(&main, || stamped(&main));
    let _ = fs::remove_file(ROUTE);
}

fn umount_sync(path: &Path, still: impl Fn() -> bool) {
    for _ in 0..3 {
        if !still() {
            return;
        }
        let status = std::process::Command::new("umount")
            .arg(path)
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .status();
        if !matches!(status, Ok(s) if s.success()) {
            eprintln!("bt-speakers: раздача звука: не снялась {}", path.display());
            return;
        }
    }
}

fn stamped(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|t| t.contains(STAMP))
}

/// Пустить на колонки и музыку Алисы. Действует с её следующего трека: уже открытое устройство не меняется.
pub async fn enable_alice(mark: &Mark) -> Result<(), String> {
    let (station, main) = station_files();
    let text = |e: std::io::Error| e.to_string();
    let here = std::env::current_dir().map_err(text)?;
    let exe = std::env::current_exe().map_err(text)?.to_string_lossy().into_owned();
    let route = here.join(ROUTE).to_string_lossy().into_owned();
    let ours = |t: String| t.contains(&format!("exec {exe} alice {route} ")) && t.contains(&format!("pcm.\"{OUT}{}\"", mark.value)) && t.contains(&format!("vars [ {} ]", mark.key));
    if stamped(&main) && fs::read_to_string(&station).is_ok_and(ours) {
        return Ok(());
    }
    disable_alice().await;
    let original = fs::read_to_string(&station).map_err(text)?;
    let patched = render_station(&original, mark, &exe, &route).ok_or("незнакомый вид настройки звука Станции")?;
    // Программа, которая уже работает, перечитывает настройку, только когда меняется главный файл ALSA.
    let copies = [patched, format!("{}\n{STAMP}\n", fs::read_to_string(&main).map_err(text)?)];
    let mut result = Ok(());
    for ((name, content), target) in ALICE_COPIES.iter().zip(copies).zip([&station, &main]) {
        fs::write(name, content).map_err(text)?;
        if result.is_ok() {
            result = system("mount", &["-o", "bind", &here.join(name).to_string_lossy(), &target.to_string_lossy()]).await;
        }
    }
    // Здесь меняется основной звук Станции, поэтому сразу проверяем: устройство должно открыться и у нас,
    // и у Алисы. Иначе всё возвращаем.
    let aplay = crate::tee::aplay();
    let silence = ["-q", "-D", crate::tee::STATION, "-t", "raw", "-r", "48000", "-c", "2", "-f", "S16_LE", "/dev/null"];
    for mark in [None, Some(mark)] {
        if result.is_ok() {
            result = run(&aplay, &silence, mark).await;
        }
    }
    if result.is_err() {
        disable_alice().await;
    }
    result
}

/// Вернуть Алисе динамик Станции.
pub async fn disable_alice() {
    let (station, main) = station_files();
    for path in [&station, &main] {
        for _ in 0..3 {
            if !stamped(path) {
                break;
            }
            if let Err(e) = system("umount", &[&path.to_string_lossy()]).await {
                eprintln!("bt-speakers: музыка Алисы: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Сокращённая копия настройки со Станции Мини 2, на Миди такая же.
    const STATION: &str = include_str!("../tests/20-bluealsa.conf");

    #[test]
    fn keeps_the_real_device_under_another_name() {
        let text = render(STATION, "/data/opt/jarvisd/plugins/bt-speakers/bt-speakers", "/data/x/outputs.json").unwrap();
        assert_eq!(text.matches("pcm.bluealsa {").count(), 1);
        assert_eq!(text.matches("pcm.bluealsa_direct {").count(), 1);
        assert_eq!(text.matches("@args.SOFTVOL {").count(), 2);
        assert_eq!(text.matches("type bluealsa\n").count(), STATION.matches("type bluealsa\n").count());
        assert_eq!(text.matches('{').count(), text.matches('}').count());
        // Уже подменённую настройку второй раз не оборачиваем, чужие пути в команду не пускаем.
        assert!(render(STATION, "/data/a b", "/x").is_none());
        assert!(render(STATION, "/data/$(id)", "/x").is_none());
        assert!(render("pcm.other {}", "/a", "/x").is_none());
    }

    const MINI2: &str = include_str!("../tests/asound-mini2.conf");
    const MIDI: &str = include_str!("../tests/asound-midi.conf");

    #[test]
    fn sends_only_alice_to_the_speakers() {
        let mark = |key: &str, value: &str| Mark { key: key.into(), value: value.into() };
        let alice = mark("MALLOC_ARENA_MAX", "2");
        for conf in [MINI2, MIDI] {
            let text = render_station(conf, &alice, "/data/x/bt-speakers", "/data/x/outputs.json").unwrap();
            assert!(text.starts_with(conf), "настройка Станции должна остаться как была");
            // Для остальных — точная копия прежнего устройства.
            let block = |name: &str| block(&text[text.find(name).unwrap() + name.len() - 1..]).unwrap();
            assert_eq!(block("pcm.!default {"), block("pcm.bt_speakers_out_none {"));
            let code: String = text.lines().map(|l| l.split('#').next().unwrap()).collect();
            assert_eq!(code.matches('{').count(), code.matches('}').count());
            // Подменённую настройку второй раз не меняем.
            assert!(render_station(&text, &alice, "/data/x/bt-speakers", "/x").is_none());
        }
        for (key, value, exe) in [("A", "", "/a"), ("A", "$(id)", "/a"), ("A;", "2", "/a"), ("A", "2", "/a b")] {
            assert!(render_station(MINI2, &mark(key, value), exe, "/x").is_none(), "{key} {value} {exe}");
        }
        assert!(render_station("pcm.other {}", &alice, "/a", "/x").is_none());
    }

    #[test]
    fn shutdown_unmount_is_safe_when_nothing_is_mounted() {
        disable_sync();
    }
}
