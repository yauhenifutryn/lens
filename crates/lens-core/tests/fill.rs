use lens_core::fill::{build_messages, clean_draft, clean_text, hint_mode, is_repeat, retry_note, related_terms, FieldTarget, FillSettings, Hotkey, Modifier};
use serde_json::json;

fn field(value: &str) -> FieldTarget {
    FieldTarget {
        app_name: "Safari".into(),
        bundle_id: "com.apple.Safari".into(),
        window_title: "Inbox - Gmail".into(),
        url: Some("https://mail.google.com/mail/u/0/#inbox".into()),
        role: "AXTextArea".into(),
        name: Some("Message Body".into()),
        value: value.into(),
    }
}

#[test]
fn hotkey_parses_and_rejects_garbage() {
    let h = Hotkey::parse("ctrl+option+k").unwrap();
    assert_eq!(h.key, "k");
    assert!(h.modifiers.contains(&Modifier::Control) && h.modifiers.contains(&Modifier::Option));
    let h = Hotkey::parse("Cmd + Shift + Space").unwrap();
    assert_eq!(h.key, "space");
    assert!(h.modifiers.contains(&Modifier::Command) && h.modifiers.contains(&Modifier::Shift));
    assert!(Hotkey::parse("k").is_err(), "a bare key would fire while typing");
    assert!(Hotkey::parse("ctrl+").is_err());
    assert!(Hotkey::parse("hyper+k").is_err());
}

#[test]
fn messages_carry_field_and_context_and_rules() {
    let ctx = json!({ "in_front": { "title": "Re: pricing", "text": "Anna: can you send the price for 50 seats?" } });
    let msgs = build_messages(&field("Hi Anna,"), &ctx, &FillSettings::default());
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0]["role"], "system");
    let system = msgs[0]["content"].as_str().unwrap();
    assert!(system.contains("only"), "anti-invention rule present");
    assert!(system.contains("never a copy"), "anti-echo rule present");
    let user = msgs[1]["content"].as_str().unwrap();
    assert!(user.contains("Hi Anna,"), "current field text is sent");
    assert!(user.contains("50 seats"), "observed context is sent");
    assert!(user.contains("Message Body"));
}

#[test]
fn context_is_capped() {
    let big = "x".repeat(50_000);
    let ctx = json!({ "in_front": { "text": big } });
    let s = FillSettings { max_context_chars: 4000, ..FillSettings::default() };
    let msgs = build_messages(&field(""), &ctx, &s);
    assert!(msgs[1]["content"].as_str().unwrap().chars().count() < 6000);
}

#[test]
fn clean_draft_strips_wrappers_and_repeated_prefix() {
    assert_eq!(clean_draft("```\nThanks, Anna!\n```", ""), "Thanks, Anna!");
    assert_eq!(clean_draft("\"Thanks, Anna!\"", ""), "Thanks, Anna!");
    assert_eq!(clean_draft("  Thanks.  \n", ""), "Thanks.");
    // The model repeated what is already in the field: insert only the continuation.
    assert_eq!(clean_draft("Hi Anna, the price is 40 EUR per seat.", "Hi Anna,"), " the price is 40 EUR per seat.");
    // A continuation after text without trailing space gets one.
    assert_eq!(clean_draft("the price is 40 EUR.", "Hi Anna,"), " the price is 40 EUR.");
    // No space added after a newline or for an empty field.
    assert_eq!(clean_draft("Best,\nJenya", "Thanks!\n"), "Best,\nJenya");
    assert_eq!(clean_draft("Hello", ""), "Hello");
}

#[test]
fn settings_defaults() {
    let s = FillSettings::default();
    assert!(s.enabled);
    assert_eq!(s.hotkey, "ctrl+option+k");
    assert_eq!(s.model, "gpt-6-luna");
    assert_eq!(s.reasoning_effort.as_deref(), Some("low"), "low thinking: fastest setting that kept quality");
    let parsed: FillSettings = serde_json::from_str(r#"{"hotkey":"cmd+shift+space"}"#).unwrap();
    assert_eq!(parsed.hotkey, "cmd+shift+space");
    assert_eq!(parsed.model, "gpt-6-luna");
}

#[test]
fn an_empty_field_gets_a_guess_not_a_question() {
    let ctx = json!({ "in_front": { "title": "general - START Warsaw - Slack", "text": "Board to-dos for Monday" } });
    let msgs = build_messages(&field(""), &ctx, &FillSettings::default());
    let system = msgs[0]["content"].as_str().unwrap();
    assert!(system.contains("best guess"), "the model is told to guess the intent");
    assert!(system.contains("Never write a placeholder for the whole message"), "no '[What would you like to say?]'");
    assert!(system.contains("already sent"), "anti-repeat rule present");
    let user = msgs[1]["content"].as_str().unwrap();
    assert!(user.contains("most likely"), "the empty-field instruction asks for the most likely message");
    assert!(user.contains("reply to the newest message"), "the default intent sits next to the field");
}

#[test]
fn related_terms_pick_names_and_topics_from_the_place_in_front() {
    let text = "Adam Pasierski 9:37 AM\nBoard to-dos for Monday\nRem: Collect feedback from each Sprint team\n\
                Jakub: Find a second partner for the defence hackathon\nReply\nReply\nSend\nRem please check the room";
    let t = related_terms("general - START Warsaw - Slack", text, 8);
    assert!(t.contains(&"rem".to_string()), "a person named twice ranks high: {t:?}");
    assert!(t.contains(&"sprint".to_string()) || t.contains(&"hackathon".to_string()), "{t:?}");
    assert!(!t.contains(&"reply".to_string()) && !t.contains(&"send".to_string()), "interface words are not topics: {t:?}");
    assert!(!t.contains(&"the".to_string()) && !t.contains(&"for".to_string()), "stopwords dropped: {t:?}");
    assert!(t.len() <= 8);
}

#[test]
fn repeats_of_what_was_just_sent_are_caught() {
    let sent = vec!["Rem, any update on the UW room for ~30 people?".to_string(), "ok".to_string()];
    assert!(is_repeat("Rem, any update on the UW room for ~30 people?", &sent));
    assert!(is_repeat("rem any update on the uw room for 30 people", &sent), "case and punctuation do not matter");
    assert!(is_repeat("Rem, any update on the UW room for ~30 people? Thanks!", &sent), "a sent message with a tail added is still a repeat");
    assert!(!is_repeat("Thanks Rem, WSB works for us.", &sent));
    assert!(!is_repeat("ok, sounds good, I will book it for Friday", &sent), "very short sent texts do not count");
}

#[test]
fn drafts_lose_em_dashes() {
    assert_eq!(clean_draft("Focus on the backups—WSB and The Heart—for now.", ""), "Focus on the backups, WSB and The Heart, for now.");
    assert_eq!(clean_draft("Thursday — the safest bet.", ""), "Thursday, the safest bet.");
}

#[test]
fn the_user_is_named_so_drafts_speak_as_them() {
    let s = FillSettings { user_name: Some("Jenya Futrin".into()), ..FillSettings::default() };
    let msgs = build_messages(&field(""), &json!({}), &s);
    let user = msgs[1]["content"].as_str().unwrap();
    assert!(user.contains("The user is Jenya Futrin"), "name given");
    assert!(user.contains("third person"));
    let none = build_messages(&field(""), &json!({}), &FillSettings::default());
    assert!(!none[1]["content"].as_str().unwrap().contains("The user is"));
}

#[test]
fn the_thread_in_front_comes_first_and_drafts_stay_short() {
    let msgs = build_messages(&field(""), &json!({}), &FillSettings::default());
    let system = msgs[0]["content"].as_str().unwrap();
    assert!(system.contains("newest message"), "answer the newest message in the thread in front");
    assert!(system.contains("background"), "other windows are background, not the topic");
    assert!(system.contains("as long as"), "length follows the user's own messages");
}

#[test]
fn an_empty_or_repeated_draft_for_an_empty_field_is_asked_for_again() {
    let sent = vec!["Rem, any update on the UW room for ~30 people?".to_string()];
    assert!(retry_note("", &sent, "").is_some(), "an empty answer gets one more try");
    assert!(retry_note("  \n", &sent, "").is_some(), "whitespace is empty too");
    assert!(retry_note("Rem, any update on the UW room for ~30 people?", &sent, "").is_some());
    assert!(retry_note("Thanks, I'll check it on my phone.", &sent, "").is_none());
    assert!(retry_note("", &sent, &"A long document that is continued. ".repeat(20)).is_none(), "a continuation may be empty when the text is complete");
}

#[test]
fn short_field_text_is_a_hint_that_the_draft_replaces() {
    assert!(hint_mode("ask rem about room"));
    assert!(hint_mode("Hi Anna,"), "a short start is rewritten as a whole message that keeps it");
    assert!(!hint_mode(""), "an empty field is not a hint");
    assert!(!hint_mode("   \n"));
    assert!(!hint_mode(&"long document text ".repeat(40)), "long text is continued at the cursor, never replaced");
}

#[test]
fn hint_prompt_asks_for_the_whole_message_and_puts_the_hint_first() {
    let user = build_messages(&field("say yes but ask for friday"), &json!({}), &FillSettings::default())[1]["content"].as_str().unwrap().to_string();
    assert!(user.contains("say yes but ask for friday"));
    assert!(user.contains("hint"), "the field text is named as the user's hint");
    assert!(user.contains("complete text the field should contain"), "the model returns the whole field, which replaces it");
    let system = build_messages(&field(""), &json!({}), &FillSettings::default())[0]["content"].as_str().unwrap().to_string();
    assert!(system.contains("as long as"), "length follows what the place needs");
}

#[test]
fn clean_text_keeps_the_whole_draft_for_a_hint() {
    assert_eq!(clean_text("\"Hi Anna, the price is 40 EUR per seat.\""), "Hi Anna, the price is 40 EUR per seat.");
    assert_eq!(clean_text("Yes—Friday works?"), "Yes, Friday works?");
}

#[test]
fn an_empty_answer_to_a_hint_is_asked_for_again() {
    assert!(retry_note("", &[], "ask rem about room").is_some());
    assert!(retry_note("Rem, any news on the room?", &[], "ask rem about room").is_none());
}
