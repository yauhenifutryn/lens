use lens_core::fill::{same_conversation, build_messages, clean_draft, clean_text, copy_note, elsewhere_texts, hint_mode, is_repeat, pick_sent, repeated, retry_note, related_terms, sent_texts, FieldTarget, FillSettings, Hotkey, Modifier, SentMessage};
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
    assert_eq!(s.model, "gpt-6.2-sol");
    assert_eq!(s.reasoning_effort.as_deref(), Some("low"), "low thinking: fastest setting that kept quality");
    let parsed: FillSettings = serde_json::from_str(r#"{"hotkey":"cmd+shift+space"}"#).unwrap();
    assert_eq!(parsed.hotkey, "cmd+shift+space");
    assert_eq!(parsed.model, "gpt-6.2-sol");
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


fn sent(app: &str, title: &str, mins_ago: f64, text: &str) -> SentMessage {
    SentMessage { app: app.into(), title: title.into(), url: None, at: 10_000.0 - mins_ago * 60.0, text: text.into() }
}

#[test]
fn sent_messages_from_this_conversation_and_related_ones_elsewhere_are_kept() {
    let rows = vec![
        sent("Safari", "(2) Anna Nowak (DM) - Slack", 1.0, "Here are the venue options: Norblina and Powisle."),
        sent("Safari", "Anna Nowak (DM) - Slack", 600.0, "Morning! Back from the trip."),
        sent("Safari", "Re: Winter meetup budget - Gmail", 90.0, "The meetup budget is 20,500 PLN in total."),
        sent("WhatsApp", "Kasia", 120.0, "Dinner Friday at 8?"),
        sent("Safari", "Ola (DM) - Slack", 5.0, "ok"),
    ];
    let terms = vec!["meetup".to_string(), "budget".to_string()];
    let got = pick_sent(&rows, "Safari", "Anna Nowak (DM) - Slack", None, &terms, 10_000.0);
    let texts: Vec<&str> = got.iter().map(|v| v["text"].as_str().unwrap()).collect();
    assert_eq!(got[0]["where"], "this conversation", "newest from this conversation first: {got:?}");
    assert!(texts[0].contains("venue options"), "unread count in the title does not split the conversation");
    assert!(texts.iter().any(|t| t.contains("Back from the trip")), "older messages in the same conversation count too");
    assert!(texts.iter().any(|t| t.contains("20,500")), "related message in another app is kept");
    assert!(!texts.iter().any(|t| t.contains("Dinner")), "unrelated, older message elsewhere is left out");
    assert!(!texts.contains(&"ok"), "one-word messages are noise");
    let elsewhere = got.iter().find(|v| v["text"].as_str().unwrap().contains("20,500")).unwrap();
    assert!(elsewhere["where"].as_str().unwrap().contains("Winter meetup budget"), "says where it was sent: {elsewhere}");
    assert_eq!(got[0]["when"], "1 min ago");
}

#[test]
fn already_sent_goes_into_its_own_block_near_the_field() {
    let ctx = json!({
        "in_front": { "title": "Anna", "text": "Anna: venues and budget please" },
        "typing": [{ "after": "Venues: Norblina and Powisle, both free in January.", "already_sent": true }],
        "you_already_sent": [{ "where": "this conversation", "when": "1 min ago", "text": "Venues: Norblina and Powisle, both free in January." },
                             { "where": "Gmail, Re: budget", "when": "2 h ago", "text": "Budget is 20,500 PLN." }],
    });
    let msgs = build_messages(&field(""), &ctx, &FillSettings::default());
    let user = msgs[1]["content"].as_str().unwrap();
    let block = user.find("ALREADY SENT").expect("labelled block");
    assert!(block > user.find("OBSERVED CONTEXT").unwrap() && block < user.find("FIELD\n").unwrap(), "between the context and the field");
    assert_eq!(user.matches("Norblina and Powisle").count(), 2, "listed once in the block, plus once in typing: not duplicated by the JSON");
    assert!(user.contains("Gmail, Re: budget, 2 h ago"));
    assert_eq!(sent_texts(&ctx), vec!["Venues: Norblina and Powisle, both free in January.".to_string()],
        "typing and the block are merged without duplicates; what went out elsewhere may be reused here");
    assert!(user.contains("IN THIS CONVERSATION") && user.contains("ELSEWHERE"), "two groups: never restate vs reuse in short");
    let system = msgs[0]["content"].as_str().unwrap();
    assert!(system.contains("newest message") && system.contains("elsewhere"), "decision rules present");
}

#[test]
fn a_paraphrase_of_a_sent_message_counts_as_a_repeat() {
    let s = vec!["Here are the venue options: Fabryka Norblina (up to 300 people) and Elektrownia Powisle (up to 200).".to_string()];
    let d = "The venue options are Fabryka Norblina (up to 300 people) and Elektrownia Powisle (up to 200). The budget is 20,500 PLN.";
    assert!(is_repeat(d, &s), "most of a sent message reappears");
    assert_eq!(repeated(d, &s).as_deref(), Some(s[0].as_str()));
    assert!(!is_repeat("The approved budget is 20,500 PLN in total.", &s), "new content is not a repeat");
    assert!(!is_repeat("Fabryka Norblina holds the date until Friday.", &s), "naming one venue again is fine");
}

#[test]
fn copying_a_message_sent_elsewhere_gets_a_shorter_retry() {
    let ctx = json!({
        "in_front": { "title": "Anna (DM) - Slack", "text": "Anna: any news on pricing?" },
        "you_already_sent": [{ "where": "Gmail, Re: demo", "when": "1 h ago", "text": "Hi Anna, for 50 seats you'd be on the Team plan: 15 EUR per seat per month, and annual billing gives 2 months free. Data stays on each Mac. Jenya" },
                             { "where": "this conversation", "when": "2 h ago", "text": "Morning! I will check the pricing today." }],
    });
    let elsewhere = elsewhere_texts(&ctx);
    assert_eq!(elsewhere.len(), 1, "only messages sent in other places");
    let copy = "I emailed you: for 50 seats you'd be on the Team plan: 15 EUR per seat per month, and annual billing gives 2 months free. Data stays on each Mac.";
    assert!(copy_note(copy, &elsewhere, "").is_some(), "most of the earlier message copied out");
    assert!(copy_note("Sent it by email an hour ago: Team plan, 15 EUR per seat per month.", &elsewhere, "").is_none(), "the key fact plus a pointer is fine");
    assert!(copy_note(copy, &elsewhere, &"A long document that is continued here. ".repeat(20)).is_none(), "continuations are left alone");
    let short = vec!["Deck: Partners / 2027 / v3.".to_string()];
    assert!(copy_note("It is in Partners / 2027 / v3.", &short, "").is_none(), "a short message has to be repeated to answer at all");
}

#[test]
fn conversations_are_told_apart_by_title_or_by_a_chat_specific_url() {
    let claude_a = Some("https://claude.ai/epitaxy/local_aaa");
    let claude_b = Some("https://claude.ai/epitaxy/local_bbb");
    // The Claude app's window is always titled "Claude": the per-chat URL decides.
    assert!(same_conversation("Claude", "Claude", claude_a, "Claude", "Claude", claude_a));
    assert!(!same_conversation("Claude", "Claude", claude_a, "Claude", "Claude", claude_b));
    // ChatGPT's URL is the same for every chat: the title typed under decides.
    let app_url = Some("app://-/index.html");
    assert!(same_conversation("ChatGPT", "Board notes", app_url, "ChatGPT", "Board notes", app_url));
    assert!(!same_conversation("ChatGPT", "Board notes", app_url, "ChatGPT", "Immigration office", app_url));
    // WhatsApp Web: one bare URL and a generic title for every chat, so nothing is "this conversation".
    let wa = Some("https://web.whatsapp.com/");
    assert!(!same_conversation("Safari", "(2) WhatsApp", wa, "Safari", "WhatsApp", wa));
    // Same title, different web pages: different conversations; unread counts do not matter.
    assert!(!same_conversation("Safari", "Inbox - Gmail", Some("https://mail.google.com/#inbox/a"), "Safari", "Inbox - Gmail", Some("https://mail.google.com/#inbox/b")));
    assert!(same_conversation("Safari", "(3) Anna (DM) - Slack", Some("https://app.slack.com/client/T1/D1"), "Safari", "Anna (DM) - Slack", Some("https://app.slack.com/client/T1/D1")));
    assert!(!same_conversation("Safari", "Anna", None, "WhatsApp", "Anna", None), "different apps");
}

#[test]
fn messages_from_other_chats_in_the_same_app_are_not_this_conversation() {
    let mut a = sent("ChatGPT", "Board notes", 2.0, "Summarise the board notes for Monday please");
    let mut b = sent("ChatGPT", "Immigration office", 5.0, "Draft a polite email to the immigration office");
    a.url = Some("app://-/index.html".into());
    b.url = a.url.clone();
    let got = pick_sent(&[a, b], "ChatGPT", "Immigration office", Some("app://-/index.html"), &[], 10_000.0);
    let here: Vec<&str> = got.iter().filter(|v| v["where"] == "this conversation").map(|v| v["text"].as_str().unwrap()).collect();
    assert_eq!(here, vec!["Draft a polite email to the immigration office"]);
    assert!(got.iter().any(|v| v["where"] == "ChatGPT, Board notes"), "the other chat is elsewhere: {got:?}");
}

#[test]
fn a_long_thread_in_front_does_not_crowd_out_related_work() {
    let chat: String = (0..2000).map(|i| format!("old message {i}\n")).collect::<String>() + "Ryan: looking forward to our call today!";
    let ctx = json!({
        "now": "2026-12-17 15:53",
        "in_front": { "app": "Safari", "title": "viktor.com Position - Gmail", "text": chat },
        "typing": [],
        "related_work": [{ "app": "Claude", "title": "Viktor launch case build spec", "passage": "slides for the Ryan interview are ready", "yours": true }],
        "background_other_windows": [{ "app": "Safari", "title": "News", "text": "n".repeat(5000) }],
        "events": (0..50).map(|i| json!({ "kind": "snapshot", "n": i })).collect::<Vec<_>>(),
    });
    let s = FillSettings { max_context_chars: 12_000, ..FillSettings::default() };
    let user = build_messages(&field(""), &ctx, &s)[1]["content"].as_str().unwrap().to_string();
    assert!(user.contains("slides for the Ryan interview are ready"), "related work survives the cap");
    assert!(user.contains("looking forward to our call today"), "the newest message in front survives");
    assert!(user.chars().count() < 14_500, "{}", user.chars().count());
}

#[test]
fn related_work_ranks_the_users_own_work_on_shared_names_first() {
    use lens_core::fill::{rank_related, RelatedCandidate};
    let c = |title: &str, text: &str, typed: bool, worked_on: bool| RelatedCandidate {
        id: 0, app: "Claude".into(), title: title.into(), url: None, at: 100.0, text: text.into(), typed, worked_on };
    let terms: Vec<String> = ["ryan", "viktor", "position", "interview"].iter().map(|t| t.to_string()).collect();
    let got = rank_related(vec![
        c("News", "viktor posted a new position on the careers page", false, false),
        c("Launch case", "Slides for the Viktor interview with Ryan: launch case", false, true),
        c("Groceries", "milk bread interview", true, false),
        c("Notes", "I prepared the slides for Ryan at Viktor", true, false),
    ], &terms, 3);
    let titles: Vec<&str> = got.iter().map(|r| r.title.as_str()).collect();
    assert_eq!(titles, vec!["Notes", "Launch case", "News"], "one shared word is not related; the user's own text first");
    assert!(got[0].passage.contains("prepared the slides"));
}

#[test]
fn schedules_in_text_are_recognised() {
    use lens_core::fill::mentions_schedule;
    assert!(mentions_schedule("Meeting booked: Thu 17 Dec, 5:00pm with Ryan Anderson"));
    assert!(mentions_schedule("Spotkanie jutro o 14:30"));
    assert!(mentions_schedule("Your interview is in the calendar for Thursday 17:00"));
    assert!(!mentions_schedule("The invoice total was 3901 PLN"));
    assert!(!mentions_schedule("call me maybe"));
}

#[test]
fn the_prompt_allows_a_brief_mention_of_shared_work_but_not_unrelated_background() {
    let system = build_messages(&field(""), &json!({}), &FillSettings::default())[0]["content"].as_str().unwrap().to_string();
    assert!(system.contains("related_work"));
    assert!(system.contains("unrelated"));
}

#[test]
fn the_users_own_name_is_not_a_shared_topic() {
    use lens_core::fill::without_user_name;
    let terms: Vec<String> = ["yauheni", "ryan", "futryn", "viktor"].iter().map(|t| t.to_string()).collect();
    assert_eq!(without_user_name(terms, Some("Yauheni Futryn (Jenya)")), vec!["ryan".to_string(), "viktor".to_string()]);
}

#[test]
fn ai_assistants_are_a_different_audience_from_people() {
    use lens_core::fill::audience;
    assert_eq!(audience("Claude", None), "assistant");
    assert_eq!(audience("Safari", Some("https://chatgpt.com/c/1")), "assistant");
    assert_eq!(audience("Safari", Some("https://mail.google.com/mail/u/0")), "people");
    assert_eq!(audience("Slack", None), "people");
}

#[test]
fn voice_samples_are_real_messages_to_people_in_similar_places() {
    use lens_core::fill::voice_samples;
    let rows = vec![
        sent("Claude", "Lens", 5.0, "pls fix teh tests and run evrything again"),
        sent("Slack", "Anna Nowak (DM)", 30.0, "Sure, I'll send the venue list by Friday."),
        sent("Slack", "Tomasz (DM)", 60.0, "Works for me, see you at 10."),
        sent("Slack", "Tomasz (DM)", 61.0, "ok"),
        sent("Safari", "Re: pricing - Gmail", 90.0, "Hi Ola, thanks for the quick reply. The Team plan works for us. Best, Jenya"),
    ];
    let terms: Vec<String> = vec!["anna".into(), "venue".into()];
    let got = voice_samples(&rows, "Slack", "Anna Nowak (DM)", None, &terms, 3);
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], "Sure, I'll send the venue list by Friday.", "same conversation first");
    assert!(got.iter().all(|t| !t.contains("teh")), "messages to AI assistants are not samples for people");
    assert!(!got.contains(&"ok".to_string()), "too short to show a voice");
}

#[test]
fn edit_ratio_counts_changed_words() {
    use lens_core::fill::edit_ratio;
    assert_eq!(edit_ratio("Thanks, see you at 5", "Thanks, see you at 5"), 0.0);
    assert!((edit_ratio("Thanks, see you at 5", "Thanks, see you at 6") - 0.2).abs() < 1e-9);
    assert_eq!(edit_ratio("Thanks", ""), 1.0);
}

#[test]
fn the_prompt_uses_voice_samples_for_tone_never_typos() {
    let system = build_messages(&field(""), &json!({}), &FillSettings::default())[0]["content"].as_str().unwrap().to_string();
    assert!(system.contains("HOW THE USER WRITES") && system.contains("typos"));
}

#[test]
fn voice_samples_come_from_the_same_site_not_only_the_same_browser() {
    use lens_core::fill::voice_samples;
    let mut slack = sent("Safari", "general (Channel) - Slack", 5.0, "sure just bring the chairs");
    slack.url = Some("https://app.slack.com/client/T1/C1".into());
    let mut mail = sent("Safari", "Re: slot - Gmail", 500.0, "Hi Ola, I booked the slot on Friday. Best, Jenya");
    mail.url = Some("https://mail.google.com/mail/u/0/#inbox/a".into());
    let got = voice_samples(&[slack, mail], "Safari", "Re: offer - Gmail", Some("https://mail.google.com/mail/u/0/#inbox/b"), &[], 1);
    assert!(got[0].starts_with("Hi Ola"), "an email sounds like the user's emails: {got:?}");
}

#[test]
fn quoted_mail_below_a_reply_is_not_the_users_wording() {
    use lens_core::fill::own_part;
    assert_eq!(own_part("Works for me.\n\nBest,\nJenya\n\nOn Mon, 5 Jan 2026 at 10:20, Ola Nowak <ola@example.com> wrote:\n> Hello"), "Works for me.\n\nBest,\nJenya");
    assert_eq!(own_part("On Tuesday I wrote: nothing"), "On Tuesday I wrote: nothing");
}

#[test]
fn how_the_user_writes_stands_next_to_the_field_not_in_the_json() {
    let ctx = json!({ "in_front": { "text": "x".repeat(20_000) }, "voice_samples": ["sure, bring the chairs"], "voice_note": "- short",
        "voice_corrections": [{ "draft": "Could you kindly confirm?", "sent": "is it confirmed?" }] });
    let user = build_messages(&field(""), &ctx, &FillSettings::default())[1]["content"].as_str().unwrap().to_string();
    let at = |s: &str| user.find(s).unwrap_or_else(|| panic!("missing {s}"));
    assert!(at("HOW THE USER WRITES") > at("OBSERVED CONTEXT") && at("HOW THE USER WRITES") < at("FIELD\napp:"));
    assert!(at("is it confirmed?") > at("Could you kindly confirm?"));
    assert!(user.contains("sure, bring the chairs") && !user.contains("voice_samples"));
    let none = build_messages(&field(""), &json!({}), &FillSettings::default())[1]["content"].as_str().unwrap().to_string();
    assert!(!none.contains("HOW THE USER WRITES"));
}

#[test]
fn the_usual_length_is_measured_where_the_message_goes() {
    use lens_core::fill::{usual_words, voice_samples};
    let mut rows: Vec<_> = ["sure, bring the blue chairs too", "the lamp works again", "no idea, ask whoever has the keys", "lets paint it on friday then", "ok"]
        .iter().map(|t| sent("Slack", "general", 5.0, t)).collect();
    rows.push(sent("Mail", "Re: offer", 5.0, &"word ".repeat(120)));
    rows.push(sent("Claude", "Lens", 5.0, &"prompt ".repeat(300)));
    assert_eq!(usual_words(&rows, "Slack", None), Some((6, 6)), "typical and long, in words");
    assert_eq!(usual_words(&rows, "Mail", None), None, "one message shows no habit");
    let address = vec![sent("Slack", "general", 5.0, "Main Street 12/4, 00-001")];
    assert!(voice_samples(&address, "Slack", "general", None, &[], 3).is_empty(), "an address or a code shows no voice");
}

#[test]
fn the_words_of_the_newest_message_are_looked_up() {
    use lens_core::fill::newest_words;
    let chat = format!("{}Kim Berg\n2:51 PM\nHello!\nKim Berg\n2:57 PM\nWhich plumber did you call last winter? The same leak is back.", "older talk about holidays\n".repeat(60));
    let w = newest_words(&chat, "ask kim about the garage", 60);
    for x in ["plumber", "winter", "leak", "garage"] {
        assert!(w.contains(&x.to_string()), "{x}: {w:?}");
    }
    for x in ["the", "which", "berg", "holidays"] {
        assert!(!w.contains(&x.to_string()), "{x} is not what the message asks about: {w:?}");
    }
    let long = format!("{} The invoice for the greenhouse is missing.", "Words before it. ".repeat(100));
    assert_eq!(newest_words(&long, "", 34), vec!["missing", "greenhouse"], "the end of a long message, whole words only");
}

#[test]
fn only_pages_that_match_the_newest_message_about_as_well_as_the_best_are_looked_up() {
    use lens_core::fill::pick_looked_up;
    // (page, rank): lower ranks match better; the page in front is left out by the caller.
    let hits = vec![(1, "Mail", "Leak repair", -8.0), (2, "Mail", "Leak repair", -7.5), (3, "Slack", "random", -4.5), (4, "Safari", "News", -2.0)];
    let got = pick_looked_up(&hits, |h| (h.1.to_string(), h.2.to_string()), |h| h.3, 4);
    assert_eq!(got.iter().map(|h| h.0).collect::<Vec<_>>(), vec![1, 3], "one per page, none far below the best");
}

#[test]
fn room_left_by_short_sections_goes_to_the_related_pages() {
    use lens_core::fill::room;
    let small = json!({ "now": "x", "in_front": { "text": "short" }, "typing": [], "events": [], "you_already_sent": ["y".repeat(9000)] });
    let big = json!({ "now": "x", "in_front": { "text": "long ".repeat(3000) }, "typing": [], "background_other_windows": [{ "text": "z".repeat(9000) }] });
    let open = ["related_work", "looked_up"];
    let (a, b) = (room(&small, "related_work", &open, 12_000), room(&big, "related_work", &open, 12_000));
    assert!(a > 5000 && a < 9000, "what was sent has its own block and takes no room here: {a}");
    assert!((1500..4000).contains(&b), "{b}");
}

#[test]
fn a_page_cut_to_fit_keeps_its_newest_end() {
    let page: String = (0..400).map(|i| format!("line {i} of the channel\n")).collect::<String>() + "the newest line";
    let ctx = json!({ "in_front": { "text": "f ".repeat(6000) }, "background_other_windows": [{ "app": "Slack", "title": "general", "text": page }] });
    let user = build_messages(&field(""), &ctx, &FillSettings { max_context_chars: 6000, ..FillSettings::default() })[1]["content"].as_str().unwrap().to_string();
    assert!(user.contains("the newest line"));
}

#[test]
fn the_prompt_treats_a_denial_as_a_fact() {
    let system = build_messages(&field(""), &json!({}), &FillSettings::default())[0]["content"].as_str().unwrap().to_string();
    assert!(system.contains("A denial is a fact too"));
    assert!(system.contains("looked_up") && system.contains("earlier_on_page"));
}

#[test]
fn a_draft_that_drops_the_start_the_user_typed_is_asked_for_again() {
    use lens_core::fill::retry_note;
    let start = "Hi both,\n\nThanks for coming. What we agreed:\n\n1. Kim orders the pump by Friday.\n2. ";
    let note = |draft: &str| retry_note(draft, &[], start);
    assert!(note("Lee clears the cellar.\n3. We meet again on Monday.").is_some_and(|n| n.contains("word for word")), "it replaces the field, so the start would be gone");
    assert_eq!(note("Hi both,\n\nThanks for coming. What we agreed:\n\n1. Kim orders the pump by Friday.\n2. Lee clears the cellar."), None);
    assert_eq!(note("Hi both, thanks for coming. Kim orders the pump by Friday, and Lee clears the cellar."), None, "rewritten, as an instruction can ask");
    assert_eq!(retry_note("Sure, Friday works. Shall we say ten?", &[], "yes friday, ask what time"), None, "a hint is not a start");
}
