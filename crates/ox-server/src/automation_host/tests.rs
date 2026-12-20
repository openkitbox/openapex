use super::*;
use ox_automation::action::{ActionContext, ActionLimits, Grant};

#[test]
fn execution_requires_a_matching_process_local_grant() {
    let grants = Arc::new(GrantBook::default());
    let ticket = RunTicket {
        id: "aut_1",
        run_count: 1,
    };
    let limits = ActionLimits::default();
    let ctx = ActionContext::new(0, Some(grants.as_ref()), &limits);
    assert!(!ctx.authorized(&ticket, Grant::Session("owner")));
    let mut approved = Grants::default();
    approved.sessions.insert("owner".to_owned());
    grants
        .grants
        .lock()
        .expect("grant book")
        .insert(ticket.id.to_owned(), approved);
    assert!(ctx.authorized(&ticket, Grant::Session("owner")));
    assert!(!ctx.authorized(&ticket, Grant::Session("other")));
    assert!(!ctx.authorized(&ticket, Grant::Shell));
    assert!(!ctx.authorized(&ticket, Grant::Execute));
    assert!(!ctx.authorized(&ticket, Grant::Subagent("general")));
    assert!(!ctx.authorized(&ticket, Grant::Tool("read")));
    let restarted = GrantBook::default();
    assert!(!restarted.allows(&ticket, Grant::Session("owner")));
    grants.forget(ticket.id);
    assert!(!ctx.authorized(&ticket, Grant::Session("owner")));
}
