//! Rough romanization of lyric lines, entirely offline: Korean (Revised Romanization, without
//! the sound changes between neighbouring letters), Japanese (kana by letter tables; lines that
//! mix kana with kanji are read by a dictionary), Chinese (pinyin with tone marks) and Cyrillic.
//! Lines that are already in Latin letters give `None`.

use pinyin::ToPinyin;

const INITIAL: [&str; 19] = ["g", "kk", "n", "d", "tt", "r", "m", "b", "pp", "s", "ss", "", "j", "jj", "ch", "k", "t", "p", "h"];
const MEDIAL: [&str; 21] = ["a", "ae", "ya", "yae", "eo", "e", "yeo", "ye", "o", "wa", "wae", "oe", "yo", "u", "wo", "we", "wi", "yu", "eu", "ui", "i"];
const FINAL: [&str; 28] = [
    "", "k", "k", "k", "n", "n", "n", "t", "l", "k", "m", "l", "l", "l", "p", "l", "m", "p", "p", "t", "t", "ng", "t", "t", "k", "t", "p", "t",
];

/// The line in Latin letters, or `None` when there is nothing to change.
pub fn romanize(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let has_kana = chars.iter().any(|c| is_kana(*c));
    let has_hangul = chars.iter().any(|c| is_hangul(*c));
    // Japanese with kanji: a dictionary gives the readings, which the letter tables cannot.
    if has_kana && chars.iter().any(|c| is_han(*c)) {
        let japanese = kakasi::convert(text).romaji;
        let tidy = japanese.split_whitespace().collect::<Vec<_>>().join(" ");
        if !tidy.is_empty() && tidy != text.trim() {
            return Some(tidy);
        }
    }
    let mut out = String::new();
    let mut changed = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let run_end = |test: fn(char) -> bool| {
            let mut end = i;
            while end < chars.len() && test(chars[end]) {
                end += 1;
            }
            end
        };
        if is_hangul(c) {
            let end = run_end(is_hangul);
            out.push_str(&hangul(&chars[i..end]));
            out.push(' ');
            changed = true;
            i = end;
        } else if is_kana(c) {
            let end = run_end(is_kana);
            out.push_str(&kana(&chars[i..end]));
            changed = true;
            i = end;
        } else if is_han(c) && !has_kana && !has_hangul {
            let end = run_end(is_han);
            let run: String = chars[i..end].iter().collect();
            for syllable in run.as_str().to_pinyin().flatten() {
                out.push_str(syllable.with_tone());
                out.push(' ');
            }
            changed = true;
            i = end;
        } else if let Some(latin) = cyrillic(c) {
            out.push_str(&latin);
            changed = true;
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    if !changed {
        return None;
    }
    let tidy = out.split_whitespace().collect::<Vec<_>>().join(" ");
    (!tidy.is_empty() && tidy != text.trim()).then_some(tidy)
}

fn is_hangul(c: char) -> bool {
    ('\u{AC00}'..='\u{D7A3}').contains(&c)
}

fn is_han(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c)
}

fn is_kana(c: char) -> bool {
    ('\u{3041}'..='\u{3096}').contains(&c) || ('\u{30A1}'..='\u{30FA}').contains(&c) || c == '\u{30FC}'
}

/// The consonant a final letter takes when the next syllable starts with a vowel.
fn linked(final_letter: usize) -> Option<&'static str> {
    Some(match final_letter {
        1 => "g",
        2 => "kk",
        4 => "n",
        7 => "d",
        8 => "r",
        16 => "m",
        17 => "b",
        19 => "s",
        20 => "ss",
        22 => "j",
        23 => "ch",
        24 => "k",
        25 => "t",
        26 => "p",
        27 => "",
        _ => return None,
    })
}

fn hangul(run: &[char]) -> String {
    let parts: Vec<(usize, usize, usize)> = run
        .iter()
        .map(|c| {
            let code = *c as usize - 0xAC00;
            (code / 588, (code % 588) / 28, code % 28)
        })
        .collect();
    let mut out = String::new();
    let mut carry: Option<&str> = None;
    for (k, &(initial, medial, final_letter)) in parts.iter().enumerate() {
        match carry.take() {
            Some(consonant) => out.push_str(consonant),
            None => out.push_str(INITIAL[initial]),
        }
        out.push_str(MEDIAL[medial]);
        let vowel_next = parts.get(k + 1).is_some_and(|next| next.0 == 11);
        if vowel_next && final_letter != 0 && final_letter != 21 {
            if let Some(consonant) = linked(final_letter) {
                carry = Some(consonant);
                continue;
            }
        }
        out.push_str(FINAL[final_letter]);
    }
    out
}

fn to_hiragana(c: char) -> char {
    if ('\u{30A1}'..='\u{30F6}').contains(&c) {
        char::from_u32(c as u32 - 0x60).unwrap_or(c)
    } else {
        c
    }
}

#[rustfmt::skip]
fn kana_base(c: char) -> Option<&'static str> {
    Some(match c {
        'あ' => "a", 'い' => "i", 'う' => "u", 'え' => "e", 'お' => "o",
        'か' => "ka", 'き' => "ki", 'く' => "ku", 'け' => "ke", 'こ' => "ko",
        'さ' => "sa", 'し' => "shi", 'す' => "su", 'せ' => "se", 'そ' => "so",
        'た' => "ta", 'ち' => "chi", 'つ' => "tsu", 'て' => "te", 'と' => "to",
        'な' => "na", 'に' => "ni", 'ぬ' => "nu", 'ね' => "ne", 'の' => "no",
        'は' => "ha", 'ひ' => "hi", 'ふ' => "fu", 'へ' => "he", 'ほ' => "ho",
        'ま' => "ma", 'み' => "mi", 'む' => "mu", 'め' => "me", 'も' => "mo",
        'や' => "ya", 'ゆ' => "yu", 'よ' => "yo",
        'ら' => "ra", 'り' => "ri", 'る' => "ru", 'れ' => "re", 'ろ' => "ro",
        'わ' => "wa", 'を' => "o", 'ん' => "n",
        'が' => "ga", 'ぎ' => "gi", 'ぐ' => "gu", 'げ' => "ge", 'ご' => "go",
        'ざ' => "za", 'じ' => "ji", 'ず' => "zu", 'ぜ' => "ze", 'ぞ' => "zo",
        'だ' => "da", 'ぢ' => "ji", 'づ' => "zu", 'で' => "de", 'ど' => "do",
        'ば' => "ba", 'び' => "bi", 'ぶ' => "bu", 'べ' => "be", 'ぼ' => "bo",
        'ぱ' => "pa", 'ぴ' => "pi", 'ぷ' => "pu", 'ぺ' => "pe", 'ぽ' => "po",
        _ => return None,
    })
}

fn kana(run: &[char]) -> String {
    let mut out = String::new();
    let mut double = false;
    for &original in run {
        let c = to_hiragana(original);
        match c {
            'っ' => double = true,
            'ー' => {
                if let Some(vowel) = out.chars().last().filter(|v| "aiueo".contains(*v)) {
                    out.push(vowel);
                }
            }
            'ゃ' | 'ゅ' | 'ょ' => {
                let vowel = match c {
                    'ゃ' => 'a',
                    'ゅ' => 'u',
                    _ => 'o',
                };
                if out.ends_with("shi") || out.ends_with("chi") || out.ends_with("ji") {
                    out.pop();
                    out.push(vowel);
                } else if out.ends_with('i') {
                    out.pop();
                    out.push('y');
                    out.push(vowel);
                } else {
                    out.push(vowel);
                }
            }
            'ぁ' | 'ぃ' | 'ぅ' | 'ぇ' | 'ぉ' => {
                let vowel = match c {
                    'ぁ' => 'a',
                    'ぃ' => 'i',
                    'ぅ' => 'u',
                    'ぇ' => 'e',
                    _ => 'o',
                };
                if out.chars().last().is_some_and(|last| "aiueo".contains(last)) {
                    out.pop();
                }
                out.push(vowel);
            }
            _ => match kana_base(c) {
                Some(romaji) => {
                    if double {
                        if romaji.starts_with("ch") {
                            out.push('t');
                        } else if let Some(first) = romaji.chars().next().filter(|f| !"aiueon".contains(*f)) {
                            out.push(first);
                        }
                        double = false;
                    }
                    out.push_str(romaji);
                }
                None => out.push(c),
            },
        }
    }
    out
}

#[rustfmt::skip]
fn cyrillic(c: char) -> Option<String> {
    let lower = c.to_lowercase().next()?;
    let latin = match lower {
        'а' => "a", 'б' => "b", 'в' => "v", 'г' => "g", 'д' => "d", 'е' => "e", 'ё' => "yo",
        'ж' => "zh", 'з' => "z", 'и' => "i", 'й' => "y", 'к' => "k", 'л' => "l", 'м' => "m",
        'н' => "n", 'о' => "o", 'п' => "p", 'р' => "r", 'с' => "s", 'т' => "t", 'у' => "u",
        'ф' => "f", 'х' => "kh", 'ц' => "ts", 'ч' => "ch", 'ш' => "sh", 'щ' => "shch",
        'ъ' | 'ь' => "", 'ы' => "y", 'э' => "e", 'ю' => "yu", 'я' => "ya",
        'і' => "i", 'ї' => "yi", 'є' => "ye", 'ґ' => "g",
        _ => return None,
    };
    if c.is_uppercase() {
        let mut letters = latin.chars();
        let first = letters.next()?.to_uppercase().collect::<String>();
        Some(first + letters.as_str())
    } else {
        Some(latin.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latin_text_is_left_alone() {
        assert_eq!(romanize("Take me home, country roads"), None);
        assert_eq!(romanize(""), None);
    }

    #[test]
    fn korean() {
        assert_eq!(romanize("사랑해").as_deref(), Some("saranghae"));
        assert_eq!(romanize("안녕").as_deref(), Some("annyeong"));
        // A final letter before a vowel moves over to it.
        assert_eq!(romanize("음악").as_deref(), Some("eumak"));
        assert_eq!(romanize("먹어").as_deref(), Some("meogeo"));
        assert_eq!(romanize("사랑해 you").as_deref(), Some("saranghae you"));
    }

    #[test]
    fn japanese_kana() {
        assert_eq!(romanize("さくら").as_deref(), Some("sakura"));
        assert_eq!(romanize("きょう").as_deref(), Some("kyou"));
        assert_eq!(romanize("がっこう").as_deref(), Some("gakkou"));
        assert_eq!(romanize("ありがとう").as_deref(), Some("arigatou"));
        assert_eq!(romanize("ちゃんと").as_deref(), Some("chanto"));
        assert_eq!(romanize("まっちゃ").as_deref(), Some("matcha"));
        assert_eq!(romanize("ファン").as_deref(), Some("fan"));
        assert_eq!(romanize("ラーメン").as_deref(), Some("raamen"));
    }

    #[test]
    fn cyrillic_text() {
        assert_eq!(romanize("Привет").as_deref(), Some("Privet"));
        assert_eq!(romanize("Щука").as_deref(), Some("Shchuka"));
    }

    #[test]
    fn chinese_gets_pinyin() {
        assert_eq!(romanize("你好").as_deref(), Some("nǐ hǎo"));
    }

    #[test]
    fn kanji_with_kana_is_not_read_as_chinese() {
        let line = romanize("君が好き").unwrap();
        assert!(line.contains("ga"), "{line}");
        assert!(!line.contains("jūn"), "{line}");
        assert!(!line.chars().any(is_han), "{line}");
    }
}
