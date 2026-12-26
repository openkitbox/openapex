use ox_automation::types::UnattendedGrant;

fn grant() -> UnattendedGrant {
    UnattendedGrant {
        version: UnattendedGrant::VERSION,
        owner_session: "owner".to_owned(),
        owner_agent: "apex".to_owned(),
        shell: true,
        execute: true,
        tools: vec!["read".to_owned()],
        sessions: vec!["owner".to_owned()],
        subagents: vec!["general".to_owned()],
    }
}

#[test]
fn accepts_values_at_each_individual_limit() {
    let mut grant = grant();
    grant.owner_session = "s".repeat(256);
    grant.owner_agent = "a".repeat(256);
    grant.tools = vec!["t".repeat(256)];
    grant.sessions = vec!["s".repeat(256)];
    grant.subagents = vec!["a".repeat(256)];

    assert!(
        grant
            .validate(&grant.owner_session, &grant.owner_agent)
            .is_ok()
    );
}

#[test]
fn preserves_the_existing_per_list_count_limits() {
    let mut grant = grant();
    grant.tools = vec!["tool".to_owned(); 128];
    grant.sessions.clear();
    grant.subagents.clear();

    assert!(
        grant
            .validate(&grant.owner_session, &grant.owner_agent)
            .is_ok()
    );
}

#[test]
fn rejects_an_oversized_owner_or_grant_element() {
    let mut cases = Vec::new();

    let mut owner_session = grant();
    owner_session.owner_session = "s".repeat(257);
    cases.push(owner_session);

    let mut owner_agent = grant();
    owner_agent.owner_agent = "a".repeat(257);
    cases.push(owner_agent);

    let mut tool = grant();
    tool.tools = vec!["t".repeat(257)];
    cases.push(tool);

    let mut session = grant();
    session.sessions = vec!["s".repeat(257)];
    cases.push(session);

    let mut subagent = grant();
    subagent.subagents = vec!["a".repeat(257)];
    cases.push(subagent);

    for grant in cases {
        assert!(
            grant
                .validate(&grant.owner_session, &grant.owner_agent)
                .is_err(),
            "oversized grant value must fail closed"
        );
    }
}

#[test]
fn rejects_a_grant_with_too_many_total_elements() {
    let mut grant = grant();
    grant.tools = vec!["tool".to_owned(); 128];
    grant.sessions = vec!["session".to_owned(); 128];
    grant.subagents = vec!["subagent".to_owned()];

    assert!(
        grant
            .validate(&grant.owner_session, &grant.owner_agent)
            .is_err()
    );
}

#[test]
fn rejects_a_grant_with_too_many_total_string_bytes() {
    let mut grant = grant();
    grant.tools = vec!["t".repeat(256); 128];
    grant.sessions = vec!["s".repeat(256); 128];

    assert!(
        grant
            .validate(&grant.owner_session, &grant.owner_agent)
            .is_err()
    );
}
