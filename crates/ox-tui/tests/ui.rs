//! Minimal `ui` tests: approval fail-closed readiness, picker navigation,
//! and question/wait card rendering.

use ox_tui::contracts::{ApprovalFacts, CatalogRow, Question, Viewport};
use ox_tui::ui::{
    ApprovalPresenter, NotReadyReason, Picker, QuestionPresenter, Readiness, approval_readiness,
};

fn facts() -> ApprovalFacts {
    ApprovalFacts {
        request_id: "req-1".to_owned(),
        settled_generation: 24,
        file: Some("src/main.rs".to_owned()),
        diff_visible: true,
        controls_visible: true,
        document: vec!["approve? src/main.rs".to_owned()],
        scroll: 0,
    }
}

fn viewport() -> Viewport {
    Viewport {
        cols: 100,
        rows: 24,
        composer_lines: 1,
    }
}

#[test]
fn approval_ready_only_when_all_credentials_hold() {
    assert_eq!(approval_readiness(&facts(), &viewport()), Readiness::Ready);
}

#[test]
fn each_failing_credential_is_fail_closed() {
    let mut f = facts();
    f.diff_visible = false;
    assert_eq!(
        approval_readiness(&f, &viewport()),
        Readiness::NotReady {
            reason: NotReadyReason::DiffHidden
        }
    );
    f = facts();
    f.controls_visible = false;
    assert!(matches!(
        approval_readiness(&f, &viewport()),
        Readiness::NotReady {
            reason: NotReadyReason::ControlsHidden
        }
    ));
    f = facts();
    let short = Viewport {
        rows: 20,
        ..viewport()
    };
    assert_eq!(
        approval_readiness(&f, &short),
        Readiness::NotReady {
            reason: NotReadyReason::GeometryMismatch
        }
    );
    f = facts();
    let resizing = Viewport {
        composer_lines: 0,
        ..viewport()
    };
    assert_eq!(
        approval_readiness(&f, &resizing),
        Readiness::NotReady {
            reason: NotReadyReason::Resizing
        }
    );
}

#[test]
fn yes_choices_disabled_when_not_ready_but_no_always_allowed() {
    let ready = ApprovalPresenter::choices(Readiness::Ready);
    assert_eq!(ready.len(), 3);
    assert!(ready.iter().all(|choice| choice.enabled));
    let not_ready = ApprovalPresenter::choices(Readiness::NotReady {
        reason: NotReadyReason::DiffHidden,
    });
    assert!(
        not_ready[0].label.starts_with("! "),
        "yes marked: {:?}",
        not_ready[0]
    );
    assert!(!not_ready[0].enabled);
    assert!(!not_ready[1].enabled);
    assert_eq!(
        not_ready[1].hint.as_deref(),
        Some("scroll to the end to review")
    );
    assert!(not_ready[2].enabled, "reject must always be available");
    assert_eq!(not_ready[2].label, "No, reject");
}

#[test]
fn picker_navigation_and_visible_window_are_bounded() {
    let mut picker = Picker::new();
    assert!(picker.is_empty());
    picker.set_rows(
        ["a", "b", "c", "d", "e", "f"]
            .iter()
            .map(|id| CatalogRow {
                id: (*id).to_owned(),
                title: (*id).to_uppercase(),
                subtitle: None,
            })
            .collect(),
    );
    assert_eq!(picker.len(), 6);
    assert_eq!(picker.selected().map(|row| row.id.as_str()), Some("a"));
    picker.move_selection(2);
    assert_eq!(picker.selected().map(|row| row.id.as_str()), Some("c"));
    picker.move_selection(-100);
    assert_eq!(picker.selected().map(|row| row.id.as_str()), Some("a"));
    picker.move_selection(100);
    assert_eq!(picker.selected().map(|row| row.id.as_str()), Some("f"));
    picker.window_height = 3;
    let (start, visible) = picker.visible();
    // Centred window around the last item (index 5) in 6 rows: start 4.
    assert_eq!(start, 4);
    assert_eq!(visible.len(), 2);
}

#[test]
fn question_card_shows_options_and_wait_state() {
    let question = Question {
        id: "q-1".to_owned(),
        session_id: "s-1".to_owned(),
        field_key: "q0".to_owned(),
        prompt: "Which plan?".to_owned(),
        options: vec!["A".to_owned(), "B".to_owned()],
        freeform: true,
        multiple: false,
    };
    let idle = QuestionPresenter::lines(&question, false);
    assert_eq!(idle.first().map(String::as_str), Some("Which plan?"));
    assert!(idle.iter().any(|line| line.contains("1. A")));
    assert!(idle.iter().any(|line| line.contains("free-form")));
    let waiting = QuestionPresenter::lines(&question, true);
    assert!(waiting.iter().any(|line| line.contains("Waiting")));
}
