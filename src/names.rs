// SPDX-License-Identifier: GPL-3.0-or-later

//! Голосовые фразы и сравнение произнесённого имени с именем колонки в Bluetooth.
//! Распознавание пишет «джей би эл флип пять», а колонка называется «JBL Flip 5».

#[derive(Debug, PartialEq, Eq)]
pub enum Phrase {
    Search,
    /// `noun`: в фразе прямо сказано «колонка», значит, она точно для нас. `add`: играть вместе с остальными.
    Connect { name: String, noun: bool, add: bool },
    /// `sure`: сказано про Bluetooth. Иначе отвечаем, только если колонка сейчас подключена.
    Disconnect { name: String, sure: bool },
    /// Режим: одна колонка или группа, со Станцией или без неё (None — как было).
    Play { group: bool, station: Option<bool> },
    Status,
    /// Чья музыка идёт на колонку.
    Music(Source),
    /// Составная просьба («подключи колонку и включи джаз»): пусть разберёт модель.
    Model,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Alice,
    Spotify,
    /// Музыка Алисы не идёт на колонку, больше ничего не меняем.
    Jarvis,
}

/// «Переключи музыку на Spotify», «музыку на Алису», «режим спотифай», «отключи музыку Алисы».
/// Алиса — ещё и группа, поэтому «переключись на группу Алиса» не наше.
fn music(verb: &str, rest: &[&str]) -> Option<Source> {
    let has = |list: &[&str]| rest.iter().any(|w| list.iter().any(|s| w.starts_with(s)));
    if has(&["колонк", "групп", "песн", "трек", "альбом", "исполнител", "плейлист", "станци"]) || compound(rest) {
        return None;
    }
    let (alice, spotify) = (has(&["алис"]) || has(&["яндекс"]), has(&["спотиф", "spotify", "спотик"]));
    match verb {
        "переключись" | "переключи" | "переключиться" | "перейди" | "вернись" | "верни" | "режим" => match (alice, spotify) {
            (true, false) => Some(Source::Alice),
            (false, true) => Some(Source::Spotify),
            _ => None,
        },
        "музыку" | "музыка" if rest.first() == Some(&"на") => music("режим", rest),
        "отключи" | "выключи" | "убери" if alice && !spotify && has(&["музык"]) => Some(Source::Jarvis),
        _ => None,
    }
}

pub fn norm(text: &str) -> String {
    let text = text.to_lowercase().replace('ё', "е");
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_bt(word: &str) -> bool {
    ["блютуз", "блютус", "bluetooth", "внешн"].iter().any(|s| word.starts_with(s))
}

fn is_noun(word: &str) -> bool {
    word.starts_with("колонк")
}

/// «Не сейчас» или «не надо», как в ядре: такую просьбу разбирает модель.
fn not_now(word: &str) -> bool {
    const LATER: [&str; 18] = [
        "не", "если", "когда", "после", "потом", "позже", "завтра", "час", "часа", "часов", "часик", "полчаса", "утра", "утром",
        "вечера", "вечером", "ночи", "ночью",
    ];
    LATER.contains(&word) || word.starts_with("минут") || word.starts_with("секунд")
}

pub fn parse(text: &str) -> Option<Phrase> {
    let text = norm(text).replace("блю туз", "блютуз").replace("блю тус", "блютус").replace("вай фа", "вайфа").replace("wi fi", "wifi");
    let mut words: Vec<&str> = text.split(' ').filter(|w| *w != "пожалуйста").collect();
    while words.first().is_some_and(|w| ["джарвис", "jarvis", "эй", "слушай", "ну", "так", "давай", "а"].contains(w)) {
        words.remove(0);
    }
    let phrase = recognize(&words)?;
    if words.iter().any(|w| not_now(w)) {
        // Ядра до 0.11.8 на «отключи блютуз колонку через час» сразу выключили бы весь Bluetooth.
        return (words.iter().any(|w| is_bt(w)) && words.iter().any(|w| is_noun(w))).then_some(Phrase::Model);
    }
    Some(phrase)
}

fn recognize(words: &[&str]) -> Option<Phrase> {
    let (&verb, rest) = words.split_first()?;
    let bt = rest.iter().any(|w| is_bt(w));
    let noun = rest.iter().any(|w| is_noun(w));
    let has = |list: &[&str]| rest.iter().any(|w| list.contains(w));

    // Стереопара, вторая Станция, телефон и Wi-Fi — это к ядру.
    const FOREIGN: [&str; 6] = ["стереопар", "телефон", "микрофон", "вайфа", "wifi", "интернет"];
    if rest.iter().any(|w| FOREIGN.iter().any(|s| w.starts_with(s))) {
        return None;
    }
    if (verb == "режим" || rest.first() == Some(&"режим")) && (noun || words.iter().any(|w| w.starts_with("групп"))) {
        return play(words);
    }
    if let Some(source) = music(verb, rest) {
        return Some(Phrase::Music(source));
    }
    match verb {
        "найди" | "поищи" | "ищи" | "покажи" if noun && (bt || has(&["рядом", "поблизости", "новую", "новые"])) => {
            Some(Phrase::Search)
        }
        "какая" | "какие" | "к" if noun && rest.iter().any(|w| w.starts_with("подключен")) => Some(Phrase::Status),
        "подключи" | "подключись" | "подсоедини" | "подсоединись" | "соединись" | "переключись" => connect(rest, noun, bt, false),
        "добавь" if noun => connect(rest, noun, bt, true),
        "переключи" | "выведи" if rest.first() == Some(&"звук") => connect(&rest[1..], noun, bt, false),
        "отключи" | "отключись" | "отсоедини" | "отсоединись" | "убери" if noun => disconnect(rest, bt),
        "выключи" if noun && bt => disconnect(rest, bt),
        "верни" if has(&["звук"]) && has(&["станцию", "обратно", "сюда"]) => {
            Some(Phrase::Disconnect { name: String::new(), sure: false })
        }
        _ => None,
    }
}

/// «Режим обе колонки», «режим группа и станция», «режим одна колонка».
fn play(words: &[&str]) -> Option<Phrase> {
    let has = |list: &[&str]| words.iter().any(|w| list.iter().any(|s| w.starts_with(s)));
    let group = has(&["групп", "все"]);
    let station = has(&["станци", "обе", "вместе"]);
    (group || station || has(&["одн", "только"])).then_some(Phrase::Play { group, station: Some(station) })
}

/// Имя колонки без служебных слов.
fn name(rest: &[&str]) -> String {
    const EXTRA: [&str; 19] = [
        "к", "ко", "на", "с", "по", "от", "мою", "моей", "эту", "этой", "новую", "новой", "другую", "другой", "еще", "все", "всех",
        "из", "группы",
    ];
    rest.iter().filter(|w| !is_bt(w) && !is_noun(w) && !EXTRA.contains(w)).copied().collect::<Vec<_>>().join(" ")
}

fn compound(rest: &[&str]) -> bool {
    rest.iter().any(|w| ["и", "потом", "затем"].contains(w))
}

/// «Отключи колонку», но не «отключи звук колонки»: это беззвучный режим, он в ядре.
fn disconnect(rest: &[&str], bt: bool) -> Option<Phrase> {
    let object = rest.iter().find(|w| !is_bt(w) && !["от", "мою", "моей", "эту", "этой", "все", "всех"].contains(w));
    if object.is_some_and(|w| is_noun(w)) && !compound(rest) {
        return Some(Phrase::Disconnect { name: name(rest), sure: bt });
    }
    // На «отключи звук на блютуз колонке» ядро выключило бы весь Bluetooth, поэтому решает модель.
    bt.then_some(Phrase::Model)
}

fn connect(rest: &[&str], noun: bool, bt: bool, add: bool) -> Option<Phrase> {
    if compound(rest) {
        return (noun && bt).then_some(Phrase::Model);
    }
    let name = name(rest);
    if noun && name.is_empty() && rest.iter().any(|w| ["все", "всех"].contains(w)) {
        return Some(Phrase::Play { group: true, station: None });
    }
    // «подключи блютуз» без колонки — это режим сопряжения с телефоном в ядре.
    (noun || !name.is_empty()).then_some(Phrase::Connect { name, noun, add })
}

const LETTERS: &[(&str, &str)] = &[
    ("эй", "a"), ("би", "b"), ("си", "c"), ("ди", "d"), ("эф", "f"), ("джи", "g"), ("эйч", "h"), ("ай", "i"),
    ("джей", "j"), ("кей", "k"), ("эл", "l"), ("эль", "l"), ("эм", "m"), ("эн", "n"), ("оу", "o"), ("пи", "p"),
    ("кью", "q"), ("ар", "r"), ("эс", "s"), ("ти", "t"), ("ю", "u"), ("ви", "v"), ("икс", "x"), ("экс", "x"),
];
const NUMBERS: &[(&str, u32)] = &[
    ("ноль", 0), ("один", 1), ("два", 2), ("три", 3), ("четыре", 4), ("пять", 5), ("шесть", 6), ("семь", 7),
    ("восемь", 8), ("девять", 9), ("десять", 10), ("одиннадцать", 11), ("двенадцать", 12), ("тринадцать", 13),
    ("четырнадцать", 14), ("пятнадцать", 15), ("шестнадцать", 16), ("семнадцать", 17), ("восемнадцать", 18),
    ("девятнадцать", 19), ("двадцать", 20), ("тридцать", 30), ("сорок", 40), ("пятьдесят", 50), ("шестьдесят", 60),
    ("семьдесят", 70), ("восемьдесят", 80), ("девяносто", 90), ("сто", 100), ("двести", 200), ("триста", 300),
    ("четыреста", 400), ("пятьсот", 500), ("шестьсот", 600), ("семьсот", 700), ("восемьсот", 800), ("девятьсот", 900),
];

fn lookup<T: Copy>(table: &[(&str, T)], word: &str) -> Option<T> {
    table.iter().find(|(k, _)| *k == word).map(|(_, v)| *v)
}

/// Числа подряд: «двести четыре» и «два ноль четыре» — это 204.
fn digits(numbers: &[u32]) -> String {
    let mut parts: Vec<u32> = vec![];
    let mut room = 0;
    for &n in numbers {
        match parts.last_mut() {
            Some(last) if n > 0 && n < room => *last += n,
            _ => parts.push(n),
        }
        room = if n >= 100 { 100 } else if n >= 20 { 10 } else { 0 };
    }
    parts.iter().map(u32::to_string).collect()
}

/// Слово в грубой фонетической записи латиницей: «флип» и «Flip», «сони» и «Sony» дают одно и то же.
fn sound(word: &str) -> String {
    let word = word.replace("дж", "j").replace("ph", "f").replace("ck", "k").replace("oo", "u").replace("ee", "i");
    let mut out = String::new();
    for c in word.chars() {
        let s = match c {
            'а' | 'я' => "a", 'б' => "b", 'в' | 'w' => "v", 'г' => "g", 'д' => "d", 'е' | 'э' => "e", 'ж' => "zh",
            'з' => "z", 'и' | 'й' | 'ы' | 'y' => "i", 'к' | 'q' => "k", 'л' => "l", 'м' => "m", 'н' => "n",
            'о' => "o", 'п' => "p", 'р' => "r", 'с' => "s", 'т' => "t", 'у' | 'ю' => "u", 'ф' => "f", 'х' => "h",
            'ц' => "ts", 'ч' => "ch", 'ш' | 'щ' => "sh", 'ъ' | 'ь' => "", 'x' => "ks",
            _ => {
                if c.is_ascii_digit() || !out.ends_with(c) {
                    out.push(c);
                }
                continue;
            }
        };
        if s.len() != 1 || !out.ends_with(s) {
            out.push_str(s);
        }
    }
    out
}

fn tokens(name: &str) -> Vec<String> {
    let name = norm(name);
    let words: Vec<&str> = name.split(' ').filter(|w| !w.is_empty() && !is_bt(w) && !is_noun(w)).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let run = words[i..].iter().take_while(|w| lookup(LETTERS, w).is_some()).count();
        if run >= 2 {
            out.push(words[i..i + run].iter().filter_map(|w| lookup(LETTERS, w)).collect());
            i += run;
            continue;
        }
        let numbers: Vec<u32> = words[i..].iter().map_while(|w| lookup(NUMBERS, w)).collect();
        if !numbers.is_empty() {
            out.push(digits(&numbers));
            i += numbers.len();
            continue;
        }
        // «Flip5» и «flip 5» — одно и то же.
        let mut part = String::new();
        for c in words[i].chars() {
            if part.chars().last().is_some_and(|p| p.is_ascii_digit() != c.is_ascii_digit()) {
                out.push(sound(&std::mem::take(&mut part)));
            }
            part.push(c);
        }
        out.push(sound(&part));
        i += 1;
    }
    out.retain(|t: &String| !t.is_empty());
    out
}

fn similar(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let next = (diagonal + usize::from(x != y)).min(row[j] + 1).min(row[j + 1] + 1);
            diagonal = std::mem::replace(&mut row[j + 1], next);
        }
    }
    1.0 - row[b.len()] as f64 / a.len().max(b.len()).max(1) as f64
}

/// Насколько сказанное похоже на имя колонки, 0..1.
pub fn score(spoken: &str, name: &str) -> f64 {
    let (said, real) = (tokens(spoken), tokens(name));
    if said.is_empty() || real.is_empty() {
        return 0.0;
    }
    let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    let total: usize = said.iter().map(|t| t.chars().count()).sum();
    let by_word: f64 = said
        .iter()
        .map(|t| {
            let best = real
                .iter()
                .map(|r| if digits(t) || digits(r) { f64::from(u8::from(t == r)) } else { similar(t, r) })
                .fold(0.0, f64::max);
            best * t.chars().count() as f64
        })
        .sum::<f64>()
        / total as f64;
    let whole = similar(&said.concat(), &real.concat());
    // «Flip 5» и «Flip 6» — разные колонки, как бы ни были похожи остальные слова.
    let wrong_model = said.iter().any(|t| digits(t) && !real.contains(t));
    by_word.max(whole) * if wrong_model { 0.6 } else { 1.0 }
}

#[derive(Debug, PartialEq)]
pub enum Pick<T> {
    One(T),
    Many(Vec<T>),
    None,
}

/// Выбрать колонку по имени. Если подходят несколько, возвращаются все: наугад не подключаем.
pub fn pick<T: Clone>(spoken: &str, list: &[T], name: impl Fn(&T) -> &str) -> Pick<T> {
    const ENOUGH: f64 = 0.7;
    const GAP: f64 = 0.1;
    let mut found: Vec<(f64, &T)> = list.iter().map(|d| (score(spoken, name(d)), d)).filter(|(s, _)| *s >= ENOUGH).collect();
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    let Some(best) = found.first().map(|(s, _)| *s) else { return Pick::None };
    found.retain(|(s, _)| best - s < GAP);
    if found.len() == 1 { Pick::One(found[0].1.clone()) } else { Pick::Many(found.into_iter().map(|(_, d)| d.clone()).collect()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connect(name: &str, noun: bool) -> Option<Phrase> {
        Some(Phrase::Connect { name: name.into(), noun, add: false })
    }
    fn disconnect(name: &str, sure: bool) -> Option<Phrase> {
        Some(Phrase::Disconnect { name: name.into(), sure })
    }
    fn play(group: bool, station: Option<bool>) -> Option<Phrase> {
        Some(Phrase::Play { group, station })
    }

    #[test]
    fn understands_commands() {
        for (text, want) in [
            ("Джарвис, найди блютуз колонки", Some(Phrase::Search)),
            ("найди колонки рядом", Some(Phrase::Search)),
            ("поищи колонки рядом", Some(Phrase::Search)),
            ("подключи колонку JBL Flip 5", connect("jbl flip 5", true)),
            ("подключи, пожалуйста, блю туз колонку", connect("", true)),
            ("подключись к колонке кухня", connect("кухня", true)),
            ("переключись на джей би эл", connect("джей би эл", false)),
            ("подключись к wiim", connect("wiim", false)),
            ("переключи звук на колонку сони", connect("сони", true)),
            ("отключи блютуз колонку", disconnect("", true)),
            ("отключи колонку", disconnect("", false)),
            ("отключи все колонки", disconnect("", false)),
            ("отключись от блютуз колонки", disconnect("", true)),
            ("отключи внешнюю колонку сони", disconnect("сони", true)),
            ("убери колонку сони из группы", disconnect("сони", false)),
            ("верни звук на станцию", disconnect("", false)),
            ("добавь колонку сони", Some(Phrase::Connect { name: "сони".into(), noun: true, add: true })),
            ("подключи все колонки", play(true, None)),
            ("режим обе колонки", play(false, Some(true))),
            ("включи режим колонка и станция", play(false, Some(true))),
            ("режим группа колонок", play(true, Some(false))),
            ("включи режим группа и станция", play(true, Some(true))),
            ("режим только одна колонка", play(false, Some(false))),
            ("отключи звук на блютуз колонке", Some(Phrase::Model)),
            ("выключи звук на блютуз колонке", Some(Phrase::Model)),
            ("отключи блютуз колонку и включи свет", Some(Phrase::Model)),
            ("отключи блютуз колонку через час", Some(Phrase::Model)),
            ("отключи блютуз колонку, когда закончится песня", Some(Phrase::Model)),
            ("подключи блютуз колонку JBL завтра утром", Some(Phrase::Model)),
            ("какая колонка подключена", Some(Phrase::Status)),
            ("к какой колонке ты подключен", Some(Phrase::Status)),
            ("подключи блютуз колонку и включи джаз", Some(Phrase::Model)),
        ] {
            assert_eq!(parse(text), want, "{text}");
        }
    }

    #[test]
    fn switches_between_alice_and_spotify() {
        let music = |text| match parse(text) {
            Some(Phrase::Music(source)) => Some(source),
            _ => None,
        };
        for text in ["переключись на спотифай", "Джарвис, переключи музыку на Spotify", "музыку на спотифай", "переключи музыку на спотифай", "перейди на спотифай", "режим спотифай"] {
            assert_eq!(music(text), Some(Source::Spotify), "{text}");
        }
        for text in ["переключись на алису", "Переключи музыку на Яндекс Музыку", "музыку на яндекс", "музыку на Алису", "режим яндекс", "вернись на Алису", "верни музыку Алисы", "режим алиса", "переключись на яндекс музыку"] {
            assert_eq!(music(text), Some(Source::Alice), "{text}");
        }
        assert_eq!(music("отключи музыку Алисы"), Some(Source::Jarvis));
        for text in ["переключись на группу алиса", "включи алису", "включи спотифай", "включи музыку алисы", "переключись на колонку алиса", "отключи алису", "переключи трек", "переключи музыку", "переключи музыку на следующую", "музыку на колонку"] {
            assert_eq!(music(text), None, "{text}");
        }
    }

    #[test]
    fn leaves_other_commands_alone() {
        for text in [
            "",
            "включи блютуз",
            "подключи блютуз",
            "выключи блютуз",
            "выключи колонку",
            "верни звук",
            "верни звук на колонке",
            "отключи звук колонки",
            "отключи звук на колонке",
            "отключи подсветку колонки",
            "убери звук колонки",
            "режим ночной",
            "включи ночной режим на колонке",
            "отключи колонку и включи свет",
            "отключи колонку через полчаса",
            "отключи колонку минут через десять",
            "подключи колонку сони в восемь вечера",
            "верни звук на станцию, когда закончится песня",
            "переключи музыку на Spotify через час",
            "режим группа колонок после ужина",
            "добавь колонку сони, а не джей би эл",
            "подключи колонку к вайфаю",
            "подключи колонку к wi-fi",
            "найди колонки",
            "включи музыку на колонке",
            "перенеси музыку на колонку миди",
            "переключи музыку на колонку миди",
            "подключи стереопару с лайт",
            "подключи телефон по блютуз",
            "как подключить блютуз колонку",
            "не подключай колонку",
            "какая погода",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    #[test]
    fn matches_russian_speech_to_latin_names() {
        for (said, name) in [
            ("jbl flip 5", "JBL Flip 5"),
            ("джей би эл флип пять", "JBL Flip 5"),
            ("флип 5", "JBL Flip5"),
            ("сони", "SONY SRS-XB13"),
            ("маршал", "Marshall Emberton"),
            ("гинзу", "Ginzzu-204"),
            ("гинзу 204", "Ginzzu-204"),
            ("гинзу двести четыре", "Ginzzu-204"),
            ("гинзу два ноль четыре", "Ginzzu-204"),
            ("бумбокс сто двадцать пять", "Boombox 125"),
            ("кухня", "Кухня"),
        ] {
            assert!(score(said, name) >= 0.7, "{said} → {name}: {}", score(said, name));
        }
        for (said, name) in [("сони", "JBL Flip 5"), ("телефон", "JBL Flip 5"), ("свет", "SONY SRS-XB13"), ("флип 6", "JBL Flip 5"), ("гинзу двести пять", "Ginzzu-204"), ("бокс 5", "Box 55")] {
            assert!(score(said, name) < 0.7, "{said} → {name}: {}", score(said, name));
        }
    }

    #[test]
    fn never_guesses_between_similar_speakers() {
        let list = ["JBL Flip 5", "JBL Flip 6", "SONY SRS-XB13"];
        assert_eq!(pick("флип 6", &list, |s| s), Pick::One("JBL Flip 6"));
        assert_eq!(pick("jbl", &list, |s| s), Pick::Many(vec!["JBL Flip 5", "JBL Flip 6"]));
        assert_eq!(pick("бошь", &list, |s| s), Pick::None);
    }
}
