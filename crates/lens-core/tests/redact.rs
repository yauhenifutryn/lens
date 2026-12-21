use lens_core::redact::Redactor;

// Fake secrets are assembled at runtime so no secret-shaped literal sits in the source.
fn fake(parts: &[&str]) -> String {
    parts.concat()
}

#[test]
fn leaves_ordinary_text_alone() {
    let text = "Call with Anna at 3pm about the Q1 renewal. Budget is 40k.";
    assert_eq!(Redactor::new().redact(text), (text.to_string(), 0));
}

#[test]
fn redacts_openai_and_anthropic_keys() {
    let openai = fake(&["sk-", "proj-", &"aB3x".repeat(12)]);
    let anthropic = fake(&["sk-", "ant-", "api03-", &"Zq9_".repeat(10)]);
    let (out, n) = Redactor::new().redact(&format!("keys: {openai} and {anthropic} end"));
    assert!(!out.contains(&openai) && !out.contains(&anthropic));
    assert!(out.starts_with("keys: [REDACTED:"));
    assert!(out.ends_with(" end"));
    assert_eq!(n, 2);
}

#[test]
fn redacts_cloud_and_saas_tokens() {
    let samples = [
        fake(&["AKIA", "ABCDEFGHIJKLMNOP"]),
        fake(&["ghp_", &"a1B2".repeat(9)]),
        fake(&["github_pat_", &"x9".repeat(20)]),
        fake(&["xoxb-", "1234567890-", "abcdefghijKLMN"]),
        fake(&["sk_live_", &"q8".repeat(12)]),
        fake(&["AIza", &"S".repeat(35)]),
        fake(&["eyJhbGciOiJIUzI1NiJ9", ".", "eyJzdWIiOiIxMjM0NTY3ODkwIn0", ".", "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"]),
    ];
    let r = Redactor::new();
    for s in samples {
        let (out, n) = r.redact(&format!("value {s} here"));
        assert!(!out.contains(&s), "not redacted: {}", &s[..6]);
        assert_eq!(n, 1, "count for {}", &s[..6]);
    }
}

#[test]
fn redacts_bearer_and_assignments_keeping_the_label() {
    let token = "Tk7".repeat(10);
    let (out, _) = Redactor::new().redact(&format!("Authorization: Bearer {token}\npassword = hunter2hunter2"));
    assert!(!out.contains(&token) && !out.contains("hunter2hunter2"));
    assert!(out.contains("Authorization: Bearer") && out.contains("password ="));
}

#[test]
fn redacts_private_key_blocks() {
    let block = format!("-----BEGIN RSA {}-----\nMIIEow\nabc\n-----END RSA {}-----", "PRIVATE KEY", "PRIVATE KEY");
    let (out, _) = Redactor::new().redact(&format!("before\n{block}\nafter"));
    assert!(!out.contains("MIIEow"));
    assert!(out.starts_with("before\n") && out.ends_with("\nafter"));
}

#[test]
fn redacts_luhn_valid_card_numbers_only() {
    let r = Redactor::new();
    assert!(!r.redact("card 4111 1111 1111 1111").0.contains("4111 1111 1111 1111"));
    assert!(r.redact("ref 4111 1111 1111 1112").0.contains("4111 1111 1111 1112"));
    assert_eq!(r.redact("call +48 600 123 456").1, 0);
}

#[test]
fn redacts_sensitive_url_query_values() {
    let (out, n) = Redactor::new().redact_url("https://app.example.com/cb?code=abc123xyz&state=ok&access_token=zzz999");
    assert!(out.contains("state=ok"));
    assert!(!out.contains("abc123xyz") && !out.contains("zzz999"));
    assert_eq!(n, 2);
}

#[test]
fn does_not_double_count_already_redacted_values() {
    let (out, n) = Redactor::new().redact_url("https://x.com/?token=abcdefghijk");
    assert_eq!(n, 1, "{out}");
}

#[test]
fn redacts_one_time_codes_named_as_such() {
    let r = Redactor::new();
    for (text, code) in [
        ("Kod SMS z 21.12.2026, godzina 14:37:05\n48213377\nPotwierdź", "48213377"),
        ("Your verification code: 482133", "482133"),
        ("Your sign-in code, 18:02, 482133", "482133"),
        ("Security code is 482 133.", "482 133"),
        ("482133 is your Example verification code", "482133"),
    ] {
        let (out, n) = r.redact(text);
        assert!(!out.contains(code) && n == 1, "{text} -> {out}");
    }
    for text in ["Passcode: 4821 for the Zoom call", "verification code sent on 21.12.2026", "the security code review of 2026", "order 482133 shipped", "Kod SMS nie dotarł?\nWyślij nowy"] {
        assert_eq!(r.redact(text).0, text);
    }
}

#[test]
fn redacts_valid_national_id_numbers_only() {
    let r = Redactor::new();
    // 44051401359 is the published example of a valid PESEL.
    assert!(!r.redact("PESEL\n44051401359\nName").0.contains("44051401359"));
    for text in ["ref 44051401358", "ref 44991401359", "phone 48600123456"] {
        assert_eq!(r.redact(text).0, text);
    }
}
