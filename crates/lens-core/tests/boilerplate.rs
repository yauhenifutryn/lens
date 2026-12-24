use lens_core::boilerplate::Boilerplate;

const CHROME: &str = "Hide sidebar\nBack\nForward\nNew\nSearch\nArtifacts";

fn chat(body: &str) -> String {
    format!("{CHROME}\n{body}\nAdd\nSend")
}

#[test]
fn labels_shared_by_most_windows_are_dropped_and_content_kept() {
    let a = chat("Anna: can you send the pricing?\nMe: sure, today");
    let b = chat("Build failed on main\nRetry");
    let c = chat("Lunch on Friday?");
    let d = "Settings\nBack\nGeneral".to_string();
    let bp = Boilerplate::learn(&[&a, &b, &c, &d]);
    let cleaned = bp.strip(&a);
    assert_eq!(cleaned, "Anna: can you send the pricing?\nMe: sure, today");
    assert!(bp.strip(&d).contains("Settings") && bp.strip(&d).contains("General"));
}

#[test]
fn too_few_windows_to_tell_changes_nothing() {
    let a = chat("one");
    let b = chat("two");
    assert_eq!(Boilerplate::learn(&[&a, &b]).strip(&a), a);
}

#[test]
fn long_repeated_lines_are_content_not_chrome() {
    let long = "This paragraph is long enough that it is surely real content and not a button label, even if it repeats.";
    let texts: Vec<String> = (0..4).map(|i| format!("{long}\nwindow {i}")).collect();
    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    assert!(Boilerplate::learn(&refs).strip(&texts[0]).contains(long));
}

#[test]
fn a_list_beside_many_pages_is_not_the_page() {
    // Each chat shows the other chats' names; the list changes, so no name is on most of them.
    let texts: Vec<String> = (0..40).map(|i| {
        let list: Vec<String> = (i / 4..i / 4 + 2).map(|k| format!("Trip number {k}")).collect();
        format!("New chat\n{}\nwhat we said about topic {i}", list.join("\n"))
    }).collect();
    let bp = Boilerplate::learn(&texts.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(bp.strip(&texts[9]), "Trip number 2\nTrip number 3\nwhat we said about topic 9");
    assert_eq!(bp.body(&texts[9]), "what we said about topic 9");
    let few = Boilerplate::learn(&["a list\nx", "a list\ny", "a list\nz", "other\nq"]);
    assert_eq!(few.body("a list\nx"), "a list\nx", "a few windows do not make a list");
}
