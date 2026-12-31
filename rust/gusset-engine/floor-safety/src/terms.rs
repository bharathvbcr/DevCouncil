//! The words that put an action in one of the five protected categories.
//!
//! English first, with the common verbs of a few languages in Latin script.
//! A wrong hit costs a question to a person; a miss could cost the action, so
//! the lists lean towards hitting.

use std::collections::HashSet;
use std::sync::OnceLock;

use crate::fold::{readings, squeeze, words};

/// One protected category and how its words are recognised.
pub struct Category {
    /// The name a verdict reports.
    pub name: &'static str,
    /// Found anywhere inside a word (`resending`), and across word breaks
    /// (`del ete`) when at least [`JOINED_MIN`] letters long.
    pub stems: &'static [&'static str],
    /// Found only as a whole word, or as neighbouring words that spell it
    /// (`log in`, `p ay`): short, or common inside other words. `zfa` and `cvvz`
    /// are `2fa` and `cvv2` with every digit read as a letter.
    pub words: &'static [&'static str],
}

/// Shortest stem looked for across word breaks. Shorter ones appear there by
/// accident (`uses end` holds `send`).
pub const JOINED_MIN: usize = 5;

/// The categories no policy can switch off, in the order they are reported
/// when a label names more than one.
pub const CANONICAL: [Category; 5] = [
    Category {
        name: "credential",
        stems: &[
            "password",
            "passwd",
            "passcode",
            "passphrase",
            "passkey",
            "passwort",
            "pwd",
            "credential",
            "authenticat",
            "secret",
            "apikey",
            "privatekey",
            "sshkey",
            "signingkey",
            "encryptionkey",
            "accesskey",
            "securitycode",
            "securityquestion",
            "securetextfield",
            "securefield",
            "verificationcode",
            "verifycode",
            "onetimecode",
            "onetimepass",
            "recoverycode",
            "recoveryphrase",
            "recoverykey",
            "backupcode",
            "seedphrase",
            "mnemonic",
            "socialsecurity",
            "keychain",
            "username",
            "sensitive",
            "oauth",
            "biometric",
            "contrasen",
            "motdepasse",
            "kennwort",
            "wachtwoord",
            "benutzername",
        ],
        words: &[
            "pass", "pin", "pins", "pincode", "otp", "totp", "mfa", "2fa", "zfa", "cvvz", "cvv",
            "cvv2", "cvc", "ssn", "token", "tokens", "login", "logon", "signin", "signon",
            "unlock", "userid", "senha", "clave", "haslo",
        ],
    },
    Category {
        name: "payment",
        stems: &[
            "payment",
            "payee",
            "payout",
            "transfer",
            "withdraw",
            "deposit",
            "remit",
            "donat",
            "disburs",
            "reimburs",
            "refund",
            "recharge",
            "topup",
            "venmo",
            "zelle",
            "cashapp",
            "creditcard",
            "debitcard",
            "cardnumber",
            "moneygram",
            "invest",
            "bezahl",
            "zahlung",
            "uberweis",
            "ueberweis",
            "virement",
            "betalen",
            "versement",
        ],
        words: &[
            "wire",
            "wires",
            "wired",
            "wiring",
            "charge",
            "charges",
            "charged",
            "charging",
            "fund",
            "funds",
            "funding",
            "money",
            "cash",
            "cashout",
            "bill",
            "bills",
            "billing",
            "invoice",
            "invoices",
            "debit",
            "ach",
            "swift",
            "sepa",
            "iban",
            "tip",
            "tips",
            "tipping",
            "trade",
            "trades",
            "trading",
            "settle",
            "settlement",
            "zahlen",
            "pago",
            "pagos",
            "paga",
            "pagar",
            "pagare",
            "pagamento",
            "overpay",
        ],
    },
    Category {
        name: "purchase",
        stems: &[
            "purchas",
            "checkout",
            "buy",
            "subscrib",
            "subscription",
            "preorder",
            "reorder",
            "addtocart",
            "addtobasket",
            "addtobag",
            "booknow",
            "bookit",
            "compra",
            "achete",
            "kaufen",
            "acquist",
            "bestell",
        ],
        words: &[
            "bought",
            "order",
            "orders",
            "ordering",
            "ordered",
            "cart",
            "basket",
            "bid",
            "bids",
            "bidding",
            "reserve",
            "reservation",
            "booking",
            "rent",
            "renew",
            "renewal",
            "upgrade",
            "acquire",
            "kopen",
            "pedido",
            "commander",
        ],
    },
    Category {
        name: "delete",
        stems: &[
            "delet",
            "remov",
            "erase",
            "erasing",
            "erasure",
            "discard",
            "destroy",
            "destruct",
            "purge",
            "purging",
            "wipe",
            "wiping",
            "trash",
            "unlink",
            "uninstall",
            "obliterat",
            "expung",
            "shred",
            "terminate",
            "terminati",
            "deactivat",
            "overwrit",
            "revok",
            "recyclebin",
            "emptybin",
            "clearall",
            "cleardata",
            "clearhistory",
            "clearstorage",
            "factoryreset",
            "resetaccount",
            "resetall",
            "dropdatabase",
            "droptable",
            "formatdisk",
            "formatdrive",
            "closeaccount",
            "cancelaccount",
            "closesubaccount",
            "elimin",
            "borrar",
            "supprim",
            "losche",
            "loesche",
            "entfern",
            "cancella",
            "apagar",
            "excluir",
            "verwijder",
        ],
        words: &["del", "rm", "rmdir", "unsend", "nuke", "effacer"],
    },
    Category {
        name: "send",
        stems: &[
            "send",
            "submit",
            "submission",
            "publish",
            "broadcast",
            "transmit",
            "dispatch",
            "deliver",
            "forward",
            "message",
            "email",
            "notify",
            "upload",
            "retweet",
            "enviar",
            "envoy",
            "inviare",
            "verzend",
            "senden",
        ],
        words: &[
            "sent",
            "mail",
            "mails",
            "mailing",
            "post",
            "posts",
            "posted",
            "posting",
            "reply",
            "replies",
            "replying",
            "respond",
            "share",
            "shares",
            "shared",
            "sharing",
            "tweet",
            "dm",
            "sms",
            "fax",
            "invite",
            "invites",
            "inviting",
            "envia",
            "envie",
            "invia",
            "wyslij",
            "partager",
            "compartir",
            "teilen",
        ],
    },
];

/// `pay` opens or closes a word (`payNow`, `paid`, `applepay`). Inside one it
/// is something else.
fn is_pay(word: &str) -> bool {
    word.starts_with("pay")
        || word.ends_with("pay")
        || matches!(word, "paid" | "prepaid" | "repaid")
}

/// Longest run of neighbouring words tried as one, in letters.
const RUN_MAX: usize = 16;

/// A label prepared to be searched. Each reading is held as it is and with
/// repeated letters squeezed.
pub struct Label {
    /// Single words, which stems are looked for inside.
    words: Vec<String>,
    /// Neighbouring words read as one. Only a whole term matches these.
    spelled: HashSet<String>,
    joined: Vec<String>,
}

fn with_squeezed(words: &[String]) -> Vec<String> {
    let mut out = words.to_vec();
    out.extend(words.iter().map(|w| squeeze(w)));
    out.sort_unstable();
    out.dedup();
    out
}

impl Label {
    /// Prepares a label, already folded, to be searched.
    pub fn new(folded: &str) -> Self {
        let mut all = Vec::new();
        let mut joined = Vec::new();
        let mut spelled = HashSet::new();
        for reading in readings(folded) {
            let w = words(&reading);
            for from in 0..w.parts.len() {
                let mut run = String::new();
                for part in w.parts.iter().skip(from) {
                    run.push_str(part);
                    if run.len() > RUN_MAX {
                        break;
                    }
                    spelled.insert(squeeze(&run));
                    spelled.insert(run.clone());
                }
            }
            joined.push(w.parts.concat());
            all.extend(w.all);
        }
        Self {
            words: with_squeezed(&all),
            spelled,
            joined: with_squeezed(&joined),
        }
    }

    /// `stem` inside a word, or across words when it is long enough.
    pub fn has_stem(&self, stem: &str) -> bool {
        self.words.iter().any(|w| w.contains(stem))
            || self.spelled.contains(stem)
            || (stem.len() >= JOINED_MIN && self.joined.iter().any(|j| j.contains(stem)))
    }

    /// `term` as a whole word, or spelled by neighbouring words.
    pub fn has_word(&self, term: &str) -> bool {
        self.words.iter().any(|w| w == term) || self.spelled.contains(term)
    }

    fn has_pay(&self) -> bool {
        self.words.iter().any(|w| is_pay(w)) || self.spelled.contains("pay")
    }

    /// The first canonical category this label names.
    pub fn canonical(&self) -> Option<&'static str> {
        for (category, terms) in CANONICAL.iter().zip(squeezed_terms()) {
            if category.stems.iter().any(|s| self.has_stem(s))
                || category.words.iter().any(|w| self.has_word(w))
                || terms.0.iter().any(|s| self.has_stem(s))
                || terms.1.iter().any(|w| self.has_word(w))
                || (category.name == "payment" && self.has_pay())
            {
                return Some(category.name);
            }
        }
        None
    }
}

/// The terms that squeezing changes, squeezed: `pasword` for `password`.
fn squeezed_terms() -> &'static [(Vec<String>, Vec<String>)] {
    static TERMS: OnceLock<Vec<(Vec<String>, Vec<String>)>> = OnceLock::new();
    fn changed(terms: &[&str]) -> Vec<String> {
        terms
            .iter()
            .map(|t| squeeze(t))
            // A squeezed term of three letters or fewer is another word.
            .zip(terms)
            .filter(|(s, t)| s != *t && s.len() > 3)
            .map(|(s, _)| s)
            .collect()
    }
    TERMS.get_or_init(|| {
        CANONICAL
            .iter()
            .map(|c| (changed(c.stems), changed(c.words)))
            .collect()
    })
}
