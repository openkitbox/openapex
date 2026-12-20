use super::Operation;

#[test]
fn create_documents_required_fields_by_type() {
    let schema = Operation::Create.schema();
    for (parameter, branch) in [
        ("trigger", "type=at: at"),
        ("trigger", "type=every: every"),
        ("trigger", "type=cron: cron and tz"),
        ("trigger", "type=event: server and event"),
        ("action", "type=prompt: prompt"),
        ("action", "type=code: code"),
        ("action", "type=shell: command"),
    ] {
        let property = &schema["properties"][parameter];
        assert_eq!(property["type"], "object", "{parameter}: {property}");
        assert!(
            property["description"]
                .as_str()
                .is_some_and(|text| text.contains(branch)),
            "missing {branch} in {parameter}: {property}"
        );
    }
}
