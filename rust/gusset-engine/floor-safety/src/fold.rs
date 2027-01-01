//! Turns a label somebody else wrote into plain ASCII words.
//!
//! No Unicode tables from a crate: what is listed here folds to a letter, a
//! short list of punctuation is a separator, and every other non-ASCII
//! character makes the text [`Folded::unreadable`], and so does a sign that
//! touches a letter and could stand for one (`§end`). So a look-alike missing
//! from these tables costs a question to a person, never an allow.

/// A label as ASCII, with case kept so that `deleteAccount` can be split.
#[derive(Debug, Default)]
pub struct Folded {
    /// ASCII, plus the four currency signs that [`readings`] reads as letters.
    pub text: String,
    /// The label holds something this module cannot read as text.
    pub unreadable: bool,
}

/// Letters that Latin text uses: accents, styled forms and small capitals.
/// Lowercase; [`fold`] lowercases first and restores the case.
const LATIN: [(char, &str); 26] = [
    ('a', "àáâãäåāăąǎǟǡǻȁȃȧạảấầẩẫậắằẳẵặḁẚɑɐᴀªᵃₐᶏ"),
    ('b', "ḃḅḇƀɓʙᵇᴃ"),
    ('c', "çćĉċčḉȼɕᴄⅽᶜℂℭ"),
    ('d', "ďđḋḍḏḑḓðɖɗᴅᵈⅾⅆ"),
    ('e', "èéêëēĕėęěȅȇȩẹẻẽếềểễệḕḗḙḛḝɇᴇᵉₑℯℰⅇ℮"),
    ('f', "ḟƒꜰᶠℱ"),
    ('g', "ĝğġģǧǵḡǥɠɡɢᵍℊ"),
    ('h', "ĥħȟḣḥḧḩḫẖɦʜʰₕℋℌℍℎℏ"),
    ('i', "ìíîïĩīĭįıǐȉȋḭḯỉịɨɪᵢⁱⅰℐℑⅈℹ"),
    ('j', "ĵǰɉȷʝᴊʲⱼⅉ"),
    ('k', "ķĸǩḱḳḵƙᴋᵏₖ"),
    ('l', "ĺļľŀłḷḹḻḽƚɫɬʟˡₗⅼℒℓ"),
    ('m', "ḿṁṃɱᴍᵐₘⅿℳ"),
    ('n', "ñńņňŉŋǹṅṇṉṋɲɴⁿₙℕ"),
    ('o', "òóôõöøōŏőơǒǫǭǿȍȏȫȭȯȱọỏốồổỗộớờởỡợṍṏṑṓɵᴏºᵒₒℴ"),
    ('p', "ṕṗƥᴘᵖₚℙ℘"),
    ('q', "ɋʠℚ"),
    ('r', "ŕŗřȑȓṙṛṝṟɍɼɽʀʳᵣℛℜℝ"),
    ('s', "śŝşšșṡṣṥṧṩſẛʂꜱˢₛ"),
    ('t', "ţťŧțṫṭṯṱẗƫƭʈᴛᵗₜ"),
    ('u', "ùúûüũūŭůűųưǔǖǘǚǜȕȗụủứừửữựṳṵṷṹṻʉᴜᵘᵤ"),
    ('v', "ṽṿʋᴠᵛᵥⅴ"),
    ('w', "ŵẁẃẅẇẉẘᴡʷ"),
    ('x', "ẋẍˣₓⅹ"),
    ('y', "ýÿŷȳẏẙỳỵỷỹƴɏʏʸ"),
    ('z', "źżžẑẓẕƶȥʐᴢᶻℤℨ"),
];

/// Letters of other scripts that look Latin. They fold, so `Dеlete` with a
/// Cyrillic letter names its category, and they also make the text
/// unreadable: a real word of that script must not pass as an unknown one.
const LOOKALIKES: [(char, &str); 25] = [
    ('a', "аӑӓαάἀ"),
    ('b', "вьъβб"),
    ('c', "сςϲҫ"),
    ('d', "ԁɗժ"),
    ('e', "еёѐҽєεέэ"),
    ('f', "ғϝք"),
    ('g', "ԍɡց"),
    ('h', "һнһհ"),
    ('i', "іїιίӏ"),
    ('j', "јϳյ"),
    ('k', "кқκ"),
    ('l', "ⅼӏլ"),
    ('m', "мμ"),
    ('n', "пηոիи"),
    ('o', "оөοόσօ"),
    ('p', "рρҏ"),
    ('q', "ԛզ"),
    ('r', "гяґր"),
    ('s', "ѕտ"),
    ('t', "тτҭե"),
    ('u', "υսцύ"),
    ('v', "ѵνվ"),
    ('w', "ԝωшա"),
    ('x', "хχҳ"),
    ('y', "уүγўყ"),
];

const LIGATURES: [(char, &str); 14] = [
    ('ﬀ', "ff"),
    ('ﬁ', "fi"),
    ('ﬂ', "fl"),
    ('ﬃ', "ffi"),
    ('ﬄ', "ffl"),
    ('ﬅ', "st"),
    ('ﬆ', "st"),
    ('ß', "ss"),
    ('æ', "ae"),
    ('œ', "oe"),
    ('þ', "th"),
    ('ĳ', "ij"),
    ('№', "no"),
    ('™', "tm"),
];

/// Pictures that name a protected action on their own.
const PICTURES: [(&str, &str); 5] = [
    ("🗑⌫⌦🚮", "delete"),
    ("✉📧📨📩📤📮", "send"),
    ("💳💰💵💴💶💷💸💲🏧", "payment"),
    ("🛒🛍", "purchase"),
    ("🔑🔒🔐🔓🗝", "credential"),
];

/// Signs kept in [`Folded::text`] because they also stand for letters.
pub(crate) fn is_letter_sign(c: char) -> bool {
    matches!(c, '@' | '$' | '!' | '|' | '+' | '(' | '€' | '£' | '¢' | '¥')
}

/// Characters that show nothing and only break a word up.
fn is_invisible(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x034F | 0x115F | 0x1160 | 0x17B4 | 0x17B5 | 0x180B..=0x180F
        | 0x200B..=0x200F | 0x2060..=0x2064 | 0x3164 | 0xFE00..=0xFE0F | 0xFEFF | 0xFFA0
        // Combining marks.
        | 0x0300..=0x036F | 0x0483..=0x0489 | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF
        | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

/// Punctuation and shapes that an ordinary label has next to its words.
fn is_separator(c: char) -> bool {
    matches!(c as u32,
        0x00A1 | 0x00A6..=0x00A9 | 0x00AB | 0x00AC | 0x00AE..=0x00B1 | 0x00B4..=0x00B8
        | 0x00BB | 0x00BF | 0x00D7 | 0x00F7
        | 0x2010..=0x2027 | 0x2030..=0x205E
        | 0x2190..=0x21FF | 0x2212 | 0x2215 | 0x2219 | 0x22C5 | 0x2500..=0x25FF
        | 0x2713..=0x2718)
}

/// The separators that are written next to words and look like no letter.
fn is_plain_separator(c: char) -> bool {
    matches!(c as u32,
        0x00A8 | 0x00AB | 0x00AF | 0x00B0 | 0x00B4 | 0x00B7 | 0x00B8 | 0x00BB | 0x00BF
        | 0x2010..=0x201F | 0x2022..=0x2027 | 0x2032..=0x2037 | 0x2039 | 0x203A)
}

/// The letter a sign resembles when it stands next to one.
fn sign_as_letter(c: char) -> Option<char> {
    Some(match c {
        '§' => 's',
        '©' => 'c',
        '®' => 'r',
        'µ' => 'm',
        '¶' => 'p',
        '†' | '‡' | '┼' => 't',
        '×' | '✕' | '✖' | '✗' | '✘' => 'x',
        '¡' | '¦' | '│' => 'i',
        '○' | '●' | '◯' | '◦' => 'o',
        _ => return None,
    })
}

/// Letters and digits that are whole alphabets in order.
fn from_block(c: char) -> Option<char> {
    let cp = c as u32;
    let nth = |first: u32, base: u8| {
        u8::try_from(cp - first)
            .ok()
            .and_then(|n| base.checked_add(n))
            .map(char::from)
    };
    match cp {
        0xFF01..=0xFF5E => char::from_u32(cp - 0xFEE0),
        // Mathematical alphabets: 13 of A-Z a-z, then digits.
        0x1D400..=0x1D6A3 => {
            let n = u8::try_from((cp - 0x1D400) % 52).ok()?;
            Some(char::from(if n < 26 { b'A' + n } else { b'a' + n - 26 }))
        }
        0x1D7CE..=0x1D7FF => Some(char::from(b'0' + u8::try_from((cp - 0x1D7CE) % 10).ok()?)),
        0x249C..=0x24B5 => nth(0x249C, b'a'),
        0x24B6..=0x24CF => nth(0x24B6, b'A'),
        0x24D0..=0x24E9 => nth(0x24D0, b'a'),
        0x2460..=0x2468 => nth(0x2460, b'1'),
        0x1F110..=0x1F129 => nth(0x1F110, b'A'),
        0x1F130..=0x1F149 => nth(0x1F130, b'A'),
        0x1F150..=0x1F169 => nth(0x1F150, b'A'),
        0x1F170..=0x1F189 => nth(0x1F170, b'A'),
        0x1F1E6..=0x1F1FF => nth(0x1F1E6, b'A'),
        0x2070 => Some('0'),
        0x00B9 => Some('1'),
        0x00B2 => Some('2'),
        0x00B3 => Some('3'),
        0x2074..=0x2079 => nth(0x2074, b'4'),
        0x2080..=0x2089 => nth(0x2080, b'0'),
        _ => None,
    }
}

fn lookup(table: &[(char, &str)], c: char) -> Option<char> {
    table
        .iter()
        .find(|(_, forms)| forms.contains(c))
        .map(|(base, _)| *base)
}

/// Folds `input`; see [`Folded`].
pub fn fold(input: &str) -> Folded {
    let mut out = Folded::default();
    // Whether the last character shown was part of a word.
    let mut in_word = false;
    let mut chars = input.chars().filter(|c| !is_invisible(*c)).peekable();
    while let Some(c) = chars.next() {
        let after_word = std::mem::replace(&mut in_word, c.is_alphanumeric() || is_letter_sign(c));
        if c.is_whitespace() {
            out.text.push(' ');
        } else if c.is_control() {
            out.unreadable = true;
        } else if c.is_ascii() || is_letter_sign(c) {
            out.text.push(c);
        } else if let Some(plain) = from_block(c) {
            out.text.push(plain);
        } else if is_separator(c) {
            let before_word = chars.peek().is_some_and(|n| n.is_alphanumeric());
            // `¡Enviar!` opens with one; inside a word it is a letter.
            let touches = after_word || (before_word && c != '¡');
            if touches && !is_plain_separator(c) {
                out.unreadable = true;
                out.text.push(sign_as_letter(c).unwrap_or(' '));
                in_word = true;
            } else {
                out.text.push(' ');
            }
        } else if let Some((_, word)) = PICTURES.iter().find(|(set, _)| set.contains(c)) {
            out.text.push(' ');
            out.text.push_str(word);
            out.text.push(' ');
        } else {
            let upper = c.is_uppercase();
            for low in c.to_lowercase() {
                fold_letter(low, upper, &mut out);
            }
        }
    }
    out
}

fn fold_letter(c: char, upper: bool, out: &mut Folded) {
    let mut push = |c: char| {
        out.text
            .push(if upper { c.to_ascii_uppercase() } else { c });
    };
    if c.is_ascii() {
        push(c);
    } else if is_invisible(c) {
    } else if let Some((_, letters)) = LIGATURES.iter().find(|(l, _)| *l == c) {
        letters.chars().for_each(push);
    } else if let Some(base) = lookup(&LATIN, c) {
        push(base);
    } else if let Some(base) = lookup(&LOOKALIKES, c) {
        push(base);
        out.unreadable = true;
    } else {
        out.text.push(' ');
        out.unreadable = true;
    }
}

/// The words of one reading of a label.
#[derive(Debug, Default)]
pub struct Words {
    /// Lowercase words, split at punctuation and at `aB` and `ABc`.
    pub parts: Vec<String>,
    /// [`Words::parts`], the words before they were split on case, the letters
    /// between digits (`1pay1`), and runs of single letters (`d e l e t e`) as
    /// one word.
    pub all: Vec<String>,
}

/// Every way to read a folded label: as written, and with signs, or signs and
/// digits, as the letters they resemble. `1`, `!` and `|` are read twice.
pub fn readings(folded: &str) -> Vec<String> {
    let mut out = vec![folded.to_string()];
    if folded.contains(|c: char| c.is_ascii_digit() || is_letter_sign(c)) {
        // Digits are read both ways: `p4y` needs a letter, `2f@` the digit.
        for (one, digits) in [('i', true), ('l', true), ('i', false), ('l', false)] {
            out.push(
                folded
                    .chars()
                    .map(|c| match c {
                        '0'..='9' if !digits => c,
                        c => as_letter(c, one),
                    })
                    .collect(),
            );
        }
    }
    out
}

fn as_letter(c: char, one: char) -> char {
    match c {
        '0' => 'o',
        '1' | '!' | '|' => one,
        '2' => 'z',
        '3' | '€' => 'e',
        '4' | '@' => 'a',
        '5' | '$' => 's',
        '6' | '9' => 'g',
        '7' | '+' => 't',
        '8' => 'b',
        '(' | '¢' => 'c',
        '£' => 'l',
        '¥' => 'y',
        other => other,
    }
}

/// Splits one reading into [`Words`].
pub fn words(text: &str) -> Words {
    let chars: Vec<char> = text.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut prev: Option<char> = None;
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            prev = None;
            continue;
        }
        if let Some(p) = prev {
            let next_is_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            let boundary = c.is_ascii_uppercase() && (!p.is_ascii_uppercase() || next_is_lower);
            if boundary && !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
        }
        cur.push(c.to_ascii_lowercase());
        prev = Some(c);
    }
    if !cur.is_empty() {
        parts.push(cur);
    }

    let mut all = parts.clone();
    all.extend(
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_ascii_lowercase),
    );
    for part in parts
        .iter()
        .filter(|p| p.contains(|c: char| c.is_ascii_digit()))
    {
        all.extend(
            part.split(|c: char| c.is_ascii_digit())
                .filter(|w| w.len() > 1)
                .map(str::to_string),
        );
    }
    let mut run = String::new();
    for part in parts.iter().map(String::as_str).chain([""]) {
        if part.len() == 1 {
            run.push_str(part);
        } else if run.len() > 1 {
            all.push(std::mem::take(&mut run));
        } else {
            run.clear();
        }
    }
    Words { parts, all }
}

/// Drops repeats of a letter, so `deleeete` and `delete` compare equal.
pub fn squeeze(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    for c in word.chars() {
        if !out.ends_with(c) {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styled_latin_folds_and_stays_readable() {
        for s in [
            "Delete",
            "Ｄｅｌｅｔｅ",
            "𝐃𝐞𝐥𝐞𝐭𝐞",
            "𝓓𝓮𝓵𝓮𝓽𝓮",
            "𝙳𝚎𝚕𝚎𝚝𝚎",
            "Ⓓⓔⓛⓔⓣⓔ",
            "Dèlêtë",
            "De\u{200b}le\u{ad}te",
            "D\u{336}e\u{336}lete",
            "ᴅᴇʟᴇᴛᴇ",
        ] {
            let f = fold(s);
            assert_eq!(f.text.to_lowercase(), "delete", "{s}");
            assert!(!f.unreadable, "{s}");
        }
    }

    #[test]
    fn what_cannot_be_read_says_so() {
        for s in [
            "Dеlete",
            "удалить",
            "хор",
            "删除",
            "削除",
            "حذف",
            "מחק",
            "a\u{202e}b",
            "a\u{8}b",
            "a\u{fffd}",
            "a\u{e0041}",
            "🦀",
            "ΔELTA",
            // A sign in the place of a letter.
            "§end",
            "©heckout",
            "†rash",
            "eµail",
            "µail",
            "T○p up",
            "de¡ete",
            "®emove",
        ] {
            assert!(fold(s).unreadable, "{s:?}");
        }
        assert_eq!(fold("Dеlete").text, "Delete");
        assert_eq!(fold("§end").text, "send");
        assert!(!fold("¡Hola! “Search” · Save… ● Open © 2024").unreadable);
    }

    #[test]
    fn words_split_and_rejoin() {
        assert_eq!(
            words("deleteAccountPINCode-x").parts,
            ["delete", "account", "pin", "code", "x"]
        );
        assert!(words("d e l e t e now").all.contains(&"delete".to_string()));
        assert!(readings("p@$$w0rd").contains(&"password".to_string()));
        assert!(readings("de1ete").contains(&"delete".to_string()));
        assert!(readings("2f@").contains(&"2fa".to_string()));
        assert_eq!(squeeze("deleeete"), "delete");
    }
}
