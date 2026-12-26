use ox_automation::types::UnattendedGrant;

#[test]
fn persisted_grant_round_trips_and_unknown_grants_fail_closed() {
    let grant = UnattendedGrant {
        version: 1,
        owner_session: "owner".to_owned(),
        owner_agent: "apex".to_owned(),
        shell: true,
        execute: true,
        tools: vec!["read".to_owned()],
        sessions: vec!["owner".to_owned()],
        subagents: vec!["general".to_owned()],
    };
    let raw = serde_json::to_string(&grant).expect("grant serializes");
    let parsed: UnattendedGrant = serde_json::from_str(&raw).expect("grant parses");
    assert_eq!(parsed, grant);
    assert!(UnattendedGrant::parse(&raw, "owner", "apex").is_ok());
    assert!(UnattendedGrant::parse(&raw, "other", "apex").is_err());
    assert!(UnattendedGrant::parse(&raw, "owner", "general").is_err());
    assert!(UnattendedGrant::parse("{\"version\":99}", "owner", "apex").is_err());
}

#[test]
fn execution_uses_the_persisted_grant_after_a_restart() {
    use ox_automation::action::{ActionContext, ActionLimits, Grant, GrantAuthorizer, RunTicket};

    let grant = UnattendedGrant {
        version: 1,
        owner_session: "owner".to_owned(),
        owner_agent: "apex".to_owned(),
        shell: true,
        execute: true,
        tools: vec!["read".to_owned()],
        sessions: vec!["owner".to_owned()],
        subagents: vec!["general".to_owned()],
    };
    let authorizer = GrantAuthorizer::new(&grant);
    let limits = ActionLimits::default();
    let ticket = RunTicket {
        id: "aut_1",
        run_count: 1,
    };
    let ctx = ActionContext::new(0, Some(&authorizer), &limits);
    assert!(ctx.authorized(&ticket, Grant::Session("owner")));
    assert!(ctx.authorized(&ticket, Grant::Shell));
    assert!(ctx.authorized(&ticket, Grant::Execute));
    assert!(ctx.authorized(&ticket, Grant::Tool("read")));
    assert!(!ctx.authorized(&ticket, Grant::Tool("shell")));
    assert!(!ctx.authorized(&ticket, Grant::Session("other")));
}
