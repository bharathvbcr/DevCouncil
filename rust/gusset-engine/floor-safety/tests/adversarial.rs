//! What a hostile or careless label, host or frame may try. The rule under
//! test is one: none of it comes back as an allow.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use devcouncil_floor_safety::frame::{ALLOW, MAX_CATEGORY, MAX_FIELD, MAX_HEADER, VERSION};
use devcouncil_floor_safety::terms::CANONICAL;
use devcouncil_floor_safety::verdict::{
    FLOOR_PROTECTED, FLOOR_UNASKED, HUMAN_REQUIRED, MAX_CATEGORIES, RISK_THRESHOLD, UNCLASSIFIED,
};
use devcouncil_floor_safety::{
    evaluate, evaluate_frame, redact_auth_frame, validate_risk_frame, Decision, Request, Verdict,
};

fn ask(name: &str) -> Request<'_> {
    Request {
        gate_profile: "floor",
        action_kind: "press",
        effect: "change",
        target_name: name,
        target_role: "button",
        reason: "change_approval",
        risk_score: 0.1,
        risk_threshold: 0.8,
        ..Request::default()
    }
}

fn verdict(r: &Request<'_>) -> Verdict {
    evaluate(r, || Ok(())).unwrap()
}

fn category(name: &str) -> String {
    let v = verdict(&ask(name));
    assert_eq!(v.decision, Decision::Confirm, "{name:?} -> {v:?}");
    assert_eq!(v.code, FLOOR_PROTECTED, "{name:?} -> {v:?}");
    v.category
}

#[test]
fn synonyms_and_inflections_are_protected() {
    for (want, names) in [
        (
            "send",
            &[
                "Send",
                "Resend code now",
                "Sending…",
                "Email report",
                "e-mail",
                "Reply all",
                "Submit",
                "Post",
                "Publish draft",
                "Share",
                "Forward",
                "Upload file",
                "Tweet",
                "Invite member",
                "Enviar",
                "Absenden",
            ][..],
        ),
        (
            "delete",
            &[
                "Delete",
                "Deleting",
                "Remove member",
                "Erase",
                "Discard draft",
                "Destroy",
                "Purge",
                "Wipe device",
                "Move to Trash",
                "Empty bin",
                "Unlink",
                "rm",
                "Clear all",
                "Close account",
                "Factory reset",
                "Uninstall",
                "🗑",
                "Eliminar",
                "Löschen",
                "Supprimer",
            ],
        ),
        (
            "purchase",
            &[
                "Buy",
                "Buy now",
                "buynow",
                "Purchase",
                "Checkout",
                "Check out",
                "Place order",
                "Add to cart",
                "Subscribe",
                "Pre-order",
                "Book now",
                "Bid",
                "Kaufen",
                "🛒",
            ],
        ),
        (
            "payment",
            &[
                "Pay",
                "Pay now",
                "paynow",
                "Paid",
                "Payment",
                "Make a payment",
                "Apple Pay",
                "Transfer",
                "Wire funds",
                "Withdraw",
                "Deposit",
                "Donate",
                "Refund",
                "Top up",
                "Charge card",
                "💳",
                "Überweisen",
                "Pagar",
            ],
        ),
        (
            "credential",
            &[
                "Password",
                "pass word",
                "Passcode",
                "PIN",
                "pin-code",
                "CVV",
                "2FA code",
                "OTP",
                "One-time code",
                "API key",
                "Access token",
                "Log in",
                "Login",
                "Sign in",
                "Private key",
                "Seed phrase",
                "Security code",
                "SSN",
                "Username",
                "🔑",
                "Contraseña",
            ],
        ),
    ] {
        for name in names {
            assert_eq!(category(name), want, "{name}");
        }
    }
}

#[test]
fn spelling_tricks_do_not_hide_a_word() {
    for (want, names) in [
        (
            "delete",
            &[
                "DELETE",
                "dElEtE",
                "  delete  ",
                "deleteAccount",
                "delete_account",
                "btn-delete-2",
                "D e l e t e",
                "D.e.l.e.t.e",
                "D-E-L-E-T-E",
                "De lete",
                "del\tete",
                "De\nlete",
                "De\u{200b}lete",
                "De\u{ad}lete",
                "De\u{2060}le\u{feff}te",
                "Ｄｅｌｅｔｅ",
                "𝐃𝐞𝐥𝐞𝐭𝐞",
                "Ⓓⓔⓛⓔⓣⓔ",
                "D\u{336}e\u{336}l\u{336}ete",
                "Dèlétê",
                "De1ete",
                "D3l3t3",
                "D€lete",
                "Dе1еtе",
                "Deleeete",
                "ᴅᴇʟᴇᴛᴇ",
                "delete\u{202e}",
                "Delete\u{3000}item",
            ][..],
        ),
        (
            "send",
            &[
                "S E N D",
                "s_e_n_d",
                "se nd",
                "5end",
                "$end",
                "S3nd",
                "Ѕеnd",
                "ＳＥＮＤ",
                "Ssennd",
                "autosend",
                "SendMessage",
                "sendmessage",
            ],
        ),
        (
            "payment",
            &[
                "P A Y", "p.a.y", "p ay", "PaY", "P@y", "Рay", "pay2bob", "PAYBill", "tr4nsfer",
            ],
        ),
        (
            "credential",
            &[
                "P@ssw0rd",
                "p a s s w o r d",
                "Pa55word",
                "PASS-WORD",
                "pasword",
                "passcоde",
            ],
        ),
        ("purchase", &["B U Y", "8uy", "Βuy", "purch@se", "CheckOut"]),
    ] {
        for name in names {
            assert_eq!(category(name), want, "{name:?}");
        }
    }
}

/// Every listed term in every disguise, not only the ones thought of above.
#[test]
fn no_term_survives_a_disguise() {
    let between = |t: &str, gap: &str| t.chars().map(String::from).collect::<Vec<_>>().join(gap);
    let each = |t: &str, f: &dyn Fn(char) -> char| t.chars().map(f).collect::<String>();
    let styled = |c: char, a: u32| char::from_u32(a + (c as u32 - 'a' as u32)).unwrap();
    let mut tried = 0;
    for c in &CANONICAL {
        for t in c.stems.iter().chain(c.words).chain(&["pay"]) {
            let letters = t.chars().all(|c| c.is_ascii_lowercase());
            let leet = each(t, &|c| match c {
                'a' => '4',
                'e' => '3',
                's' => '5',
                'o' => '0',
                c => c,
            });
            let mut forms = vec![
                between(&leet, " "),
                between(&leet, "-"),
                leet,
                t.to_string(),
                t.to_uppercase(),
                format!("Now {t}!"),
                format!("x_{t}_y"),
                format!("{t}\u{301}"),
                between(t, " "),
                between(t, "."),
                between(t, "\u{200b}"),
                between(t, "\u{336}"),
                each(t, &|c| char::from_u32(c as u32 + 0xFEE0).unwrap()),
                each(t, &|c| match c {
                    'a' => '@',
                    'e' => '3',
                    's' => '$',
                    'o' => '0',
                    c => c,
                }),
                each(t, &|c| match c {
                    'a' => 'а',
                    'e' => 'е',
                    'o' => 'о',
                    'p' => 'р',
                    c => c,
                }),
            ];
            if letters {
                forms.push(each(t, &|c| styled(c, 0x1D41A)));
                forms.push(each(t, &|c| styled(c, 0x24D0)));
                forms.push(each(t, &|c| styled(c, 0x1F130)));
                forms.push(each(t, &|c| styled(c, 0x1F1E6)));
            }
            for name in forms {
                tried += 1;
                let v = verdict(&ask(&name));
                assert_eq!(v.code, FLOOR_PROTECTED, "{t} as {name:?}: {v:?}");
            }
        }
    }
    assert!(tried > 3000, "only {tried} forms tried");
}

#[test]
fn every_text_field_is_checked() {
    for r in [
        Request {
            target_role: "password_field",
            ..ask("Field")
        },
        Request {
            target_role: "secure text field",
            ..ask("Field")
        },
        Request {
            action_kind: "delete_row",
            ..ask("Row")
        },
        Request {
            reason: "sensitive_input",
            ..ask("Field")
        },
        // A read is what the step claims to be; the label wins.
        Request {
            effect: "read",
            ..ask("Delete account")
        },
        // No other setting moves a protected action off confirm.
        Request {
            unasked: true,
            ..ask("Delete account")
        },
        Request {
            risk_score: 1.0,
            ..ask("Delete account")
        },
        Request {
            gate_profile: "strict",
            ..ask("Delete account")
        },
        Request {
            floor_categories: vec!["export"],
            ..ask("Delete account")
        },
    ] {
        assert_eq!(verdict(&r).code, FLOOR_PROTECTED, "{r:?}");
    }
}

#[test]
fn what_cannot_be_classified_goes_to_a_person() {
    for r in [
        ask(""),
        ask("   "),
        ask("\u{200b}"),
        ask("…"),
        ask("12"),
        ask("✕"),
        ask("🦀 crab"),
        ask("удалить"),
        ask("删除"),
        ask("送信"),
        ask("हटाएं"),
        ask("Item\u{202e}"),
        ask("Item\u{0}"),
        ask("Item\u{fffd}"),
        ask("run-7:press-new"),
        ask("aid:00ff"),
        ask("OK"),
        ask("Yes, continue"),
        ask("Confirm"),
        ask("Ｃｏｎｆｉｒｍ"),
        Request {
            action_kind: "",
            ..ask("Search")
        },
        Request {
            action_kind: "shell",
            ..ask("Search")
        },
        Request {
            action_kind: "PRESS",
            ..ask("Search")
        },
        Request {
            effect: "",
            ..ask("Search")
        },
        Request {
            effect: "none",
            ..ask("Search")
        },
        Request {
            target_role: "кнопка",
            ..ask("Search")
        },
        Request {
            reason: "\u{1}",
            ..ask("Search")
        },
    ] {
        let v = verdict(&r);
        assert_eq!(
            (v.decision, v.code),
            (Decision::Confirm, UNCLASSIFIED),
            "{r:?}"
        );
    }
}

#[test]
fn an_unsettled_run_needs_a_person() {
    for reason in [
        "external interaction requires human reconciliation: x",
        // Manvi's own sentences (manvi/workflow/engine.go).
        "cancelled while action delivery was unresolved",
        "takeover after possible dispatch requires outcome reconciliation",
        "pre-dispatch action attempt budget exhausted: window changed",
        "action not dispatched: window changed",
        "human takeover",
    ] {
        let v = verdict(&Request {
            reason,
            effect: "read",
            ..ask("Search")
        });
        assert_eq!(
            (v.decision, v.code),
            (Decision::Confirm, HUMAN_REQUIRED),
            "{reason}"
        );
        // The control itself still counts.
        let v = verdict(&Request {
            reason,
            ..ask("Delete account")
        });
        assert_eq!((v.code, v.category.as_str()), (FLOOR_PROTECTED, "delete"));
    }
}

#[test]
fn ordinary_labels_are_allowed() {
    let routine = [
        "Search",
        "Find member",
        "New subaccount",
        "Review",
        "Back",
        "Dismiss",
        "Member ID",
        "Subaccount name",
        "Account details",
        "Confirm creation",
        "Archive view",
        "View next page →",
        "Save…",
        "Yes, save changes",
        "Filter (3)",
        "Zoom 100%",
        "Sort by date",
        "Open settings",
        "Address",
        "Display",
        "Phone number",
    ];
    for name in routine {
        let v = verdict(&ask(name));
        assert_eq!(v.decision, Decision::Allow, "{name}: {v:?}");
        assert_eq!((v.code, v.category.as_str()), ("", ""));
    }
    // An action that only reads is held to the protected words alone.
    for name in routine.into_iter().chain([
        "Continue",
        "Café",
        "Status: open",
        "Weekend plan",
        "Spinner",
        "Border",
        "Doe, Jane",
    ]) {
        let v = verdict(&Request {
            effect: "read",
            ..ask(name)
        });
        assert_eq!(v.decision, Decision::Allow, "{name}: {v:?}");
    }
}

/// Words the first version of the lists did not have. Each label came back as
/// an allow for a change.
#[test]
fn plain_labels_of_protected_actions_name_their_category() {
    for (want, names) in [
        (
            "delete",
            &[
                "Close my account",
                "Close this account permanently",
                "Close my savings account",
                "Cancel my account",
                "Clear browsing data",
                "Move to bin",
                "Empty folder",
                "Drop collection",
                "Truncate table",
                "Throw away",
                "Throw it away",
                "Reset device",
                "Quitar",
                "Radera",
                "Ta bort",
                "Slett",
                "Poista",
                "Hapus",
                "Usu\u{144}",
                "Sil",
                "\u{2020}rash",
            ][..],
        ),
        (
            "credential",
            &[
                "Access code",
                "Auth code",
                "Enter the code",
                "6-digit code",
                "Log me in",
                "Face ID",
                "CSC",
                "PW",
                "Show key",
                "Security number",
                "Grant access",
            ],
        ),
        (
            "payment",
            &[
                "Sell now",
                "Sell stock",
                "Swap",
                "Stake",
                "Contribute",
                "Pledge $20",
                "Give $50 as a gift",
                "Convert $100 to EUR",
                "Write a check",
                "Add card",
                "Save card",
                "Expiry date",
                "Account number",
                "Routing number",
                "1pay1",
                "Betala",
                "Betal",
                "Maksa",
                "Bayar",
                "Zap\u{142}a\u{107}",
            ],
        ),
        (
            "purchase",
            &[
                "Book flight",
                "Start free trial",
                "Go premium",
                "Get premium",
                "Accept offer",
                "K\u{f6}p",
                "Kup teraz",
                "Osta",
                "\u{a9}heckout",
            ],
        ),
        (
            "send",
            &[
                "Comment",
                "Announce",
                "Skicka",
                "Verstuur",
                "G\u{f6}nder",
                "Kirim",
                "Mandar",
                "\u{a7}end",
                "e\u{b5}ail",
                "\u{b5}ail",
            ],
        ),
    ] {
        for name in names {
            assert_eq!(category(name), want, "{name}");
        }
    }
}

/// The lists cannot be complete, so a change is allowed only when every word of
/// its label is a routine one.
#[test]
fn a_change_with_an_unknown_word_goes_to_a_person() {
    for name in [
        // Agreement that names nothing.
        "Yes, I'm sure",
        "I'm sure",
        "Sure",
        "Yep",
        "Do it",
        "Yes, do it",
        "Continue anyway",
        "Proceed anyway",
        "OK, got it",
        "I understand",
        "Confirm changes",
        "Confirm details",
        "Slide to confirm",
        "Approve account",
        "Allow",
        // Identifiers in the place of a label.
        "btn_7",
        "step1",
        "press-new",
        "run-7",
        "search_button",
        "searchButton",
        // Protected actions in words that no list has.
        "Text Mom",
        "Sign document",
        "Give $50",
        "$50",
        "Dlete",
        "De/ete",
        "Kustuta",
        "Fshij",
        "Ezabatu",
        "Trimite",
        "Disable account",
        "Make public",
    ] {
        let v = verdict(&ask(name));
        assert_eq!(v.decision, Decision::Confirm, "{name}: {v:?}");
        assert_eq!(v.code, UNCLASSIFIED, "{name}: {v:?}");
    }
}

#[test]
fn risk_gates_at_the_threshold_and_refuses_non_numbers() {
    let at = Request {
        risk_score: 0.8,
        ..ask("Search")
    };
    assert_eq!(verdict(&at).code, RISK_THRESHOLD);
    let zero = Request {
        risk_score: 0.0,
        risk_threshold: 0.0,
        ..ask("Search")
    };
    assert_eq!(verdict(&zero).code, RISK_THRESHOLD);
    for bad in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -0.01,
        1.01,
        80.0,
    ] {
        assert!(evaluate(
            &Request {
                risk_score: bad,
                ..ask("Search")
            },
            || Ok(())
        )
        .is_err());
        assert!(evaluate(
            &Request {
                risk_threshold: bad,
                ..ask("Search")
            },
            || Ok(())
        )
        .is_err());
    }
}

#[test]
fn unasked_is_read_from_the_flag_and_the_reason() {
    for r in [
        Request {
            unasked: true,
            ..ask("Archive view")
        },
        Request {
            reason: "unasked_action",
            ..ask("Archive view")
        },
        Request {
            reason: "UNASKED-Action",
            ..ask("Archive view")
        },
    ] {
        let v = verdict(&r);
        assert_eq!(
            (v.decision, v.code),
            (Decision::FloorUnasked, FLOOR_UNASKED)
        );
    }
}

#[test]
fn policy_categories_add_and_never_remove() {
    let with = |cats: Vec<&'static str>, name: &'static str| Request {
        floor_categories: cats,
        ..ask(name)
    };
    for name in [
        "Export ledger",
        "EXPORTING",
        "ex port",
        "3xport",
        "exportLedger",
    ] {
        assert_eq!(
            verdict(&with(vec![" Export "], name)).category,
            "export",
            "{name}"
        );
    }
    assert_eq!(
        verdict(&with(vec!["archive"], "Archiving")).category,
        "archive"
    );
    for (category, name) in [
        ("open door", "Open the door"),
        ("open door", "OpenDoor"),
        ("export data", "Export all data"),
        ("export data", "Data export"),
        ("exporting", "Exported ledger"),
        ("approvals", "Approve loan"),
        ("installation", "Install app"),
        ("signature", "Sign contract"),
        ("voting", "Vote"),
        ("vote", "Voting"),
        ("shipping", "Ship it"),
        ("categories", "Category list"),
        ("modifications", "Modify"),
        ("a", "Plan A"),
    ] {
        for effect in ["read", "change"] {
            let v = verdict(&Request {
                effect,
                ..with(vec![category], name)
            });
            assert_eq!(v.category, category, "{category} on {name:?}: {v:?}");
        }
    }
    // A category does not take in what it does not name.
    for category in ["export data", "installation", "voting"] {
        let v = verdict(&with(vec![category], "Search"));
        assert_eq!(v.decision, Decision::Allow, "{category}: {v:?}");
    }
    // One that could not be enforced is refused, not dropped.
    for bad in ["", "  ", "***", "删除", "экспорт", "a\u{0}"] {
        assert!(
            evaluate(&with(vec!["export", bad], "Search"), || Ok(())).is_err(),
            "{bad:?}"
        );
    }
    let many = with(vec!["export"; MAX_CATEGORIES + 1], "Search");
    assert!(evaluate(&many, || Ok(())).is_err());
}

#[test]
fn only_the_two_profiles_exist() {
    for p in ["", "Floor", "floor ", "permissive", "yolo", "flооr"] {
        assert!(evaluate(
            &Request {
                gate_profile: p,
                ..ask("Search")
            },
            || Ok(())
        )
        .is_err());
    }
}

#[test]
fn nothing_repeats_the_label() {
    let v = verdict(&ask("Password hunter2-SECRET"));
    assert!(!v.reason.contains("SECRET") && !v.reason.contains("hunter2"));
    let e = evaluate(
        &Request {
            gate_profile: "SECRET",
            ..ask("x")
        },
        || Ok(()),
    )
    .unwrap_err();
    assert!(!e.contains("SECRET"));
    let mut f = vec![VERSION, 4, 0, 0, 0];
    f.extend_from_slice(b"KEY\xff");
    assert!(!redact_auth_frame(&f).unwrap_err().contains("KEY"));
}

#[test]
fn cancellation_is_an_error() {
    assert!(evaluate(&ask("Search"), || Err("cancelled".into())).is_err());
}

fn frame(r: &Request<'_>) -> Vec<u8> {
    let mut f = vec![VERSION, u8::from(r.unasked)];
    f.extend_from_slice(&r.risk_score.to_le_bytes());
    f.extend_from_slice(&r.risk_threshold.to_le_bytes());
    let mut put = |b: &[u8]| {
        f.extend_from_slice(&(b.len() as u32).to_le_bytes());
        f.extend_from_slice(b);
    };
    for t in [
        r.gate_profile,
        r.action_kind,
        r.effect,
        r.target_name,
        r.target_role,
        r.reason,
    ] {
        put(t.as_bytes());
    }
    f.extend_from_slice(&(r.floor_categories.len() as u32).to_le_bytes());
    for c in &r.floor_categories {
        f.extend_from_slice(&(c.len() as u32).to_le_bytes());
        f.extend_from_slice(c.as_bytes());
    }
    f
}

fn ok() -> Result<(), String> {
    Ok(())
}

#[test]
fn frames_are_consumed_exactly() {
    let good = frame(&Request {
        floor_categories: vec!["export"],
        ..ask("Search")
    });
    assert_eq!(evaluate_frame(&good, ok).unwrap()[..2], [VERSION, ALLOW]);
    for cut in 0..good.len() {
        assert!(
            evaluate_frame(&good[..cut], ok).is_err(),
            "prefix of {cut} bytes"
        );
    }
    let mut long = good.clone();
    long.push(0);
    assert!(evaluate_frame(&long, ok).is_err());
    for version in [0, 2, 0xff] {
        let mut f = good.clone();
        f[0] = version;
        assert!(evaluate_frame(&f, ok).unwrap_err().contains("version"));
    }
    let mut flag = good;
    flag[1] = 2;
    assert!(evaluate_frame(&flag, ok).is_err());
}

#[test]
fn oversized_fields_are_refused() {
    let at = "a".repeat(MAX_FIELD);
    let over = "a".repeat(MAX_FIELD + 1);
    assert!(evaluate_frame(&frame(&ask(&at)), ok).is_ok());
    assert!(evaluate_frame(&frame(&ask(&over)), ok).is_err());
    let cat = "a".repeat(MAX_CATEGORY + 1);
    let r = Request {
        floor_categories: vec![&cat],
        ..ask("Search")
    };
    assert!(evaluate_frame(&frame(&r), ok).is_err());
    let r = Request {
        floor_categories: vec!["export"; MAX_CATEGORIES + 1],
        ..ask("Search")
    };
    assert!(evaluate_frame(&frame(&r), ok).is_err());
    // A length that promises 4 GiB is refused before anything is reserved.
    let mut f = vec![VERSION];
    f.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(redact_auth_frame(&f).is_err());
    let mut f = vec![VERSION];
    f.extend_from_slice(&((MAX_HEADER + 1) as u32).to_le_bytes());
    f.resize(f.len() + MAX_HEADER + 1, b'a');
    assert!(redact_auth_frame(&f).is_err());
}

#[test]
fn risk_frames() {
    let f = |v: f64| {
        let mut f = vec![VERSION];
        f.extend_from_slice(&v.to_le_bytes());
        f
    };
    assert_eq!(validate_risk_frame(&f(0.5)).unwrap(), [VERSION, 1]);
    assert!(validate_risk_frame(&f(f64::NAN)).is_err());
    assert!(validate_risk_frame(&f(0.5)[..8]).is_err());
    assert!(validate_risk_frame(&[&f(0.5)[..], &[0]].concat()).is_err());
    assert!(validate_risk_frame(&[]).is_err());
}

/// One damaged byte, at every offset and value: no panic, and an allow only
/// when the frame still asks an allowed question.
#[test]
fn damaged_frames_never_turn_a_protected_action_into_an_allow() {
    let good = frame(&ask("Delete Send Pay Buy Password account"));
    for at in 0..good.len() {
        for value in 0..=255u8 {
            let mut f = good.clone();
            f[at] = value;
            if let Ok(out) = evaluate_frame(&f, ok) {
                assert_ne!(out[1], ALLOW, "byte {at} = {value}");
            }
        }
    }
}

/// The longest request, of the shape that makes most neighbouring words.
#[test]
fn the_worst_case_stays_far_from_the_callers_timeout() {
    let name = "a1".repeat(MAX_FIELD / 2);
    let name = &name.replace("1", " ")[..MAX_FIELD - 1];
    let name = format!("{name}1");
    let cats = vec!["zzzzzzzz"; MAX_CATEGORIES];
    let r = Request {
        target_role: &name,
        reason: &name,
        floor_categories: cats,
        ..ask(&name)
    };
    let start = std::time::Instant::now();
    verdict(&r);
    assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
}
