//! The Save all / Discard / Cancel quit modal and its vote logic, for workspaces holding unsaved documents.

use dear_app::imgui::{Ui, WindowFlags};

use crate::workspace::ExitVote;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitChoice {
    SaveAll,
    Discard,
    Cancel,
}

/// One frame of the quit decision. A failed save keeps the guard up and returns its error.
pub fn exit_vote(
    unsaved: bool,
    choice: Option<ExitChoice>,
    save_all: impl FnOnce() -> Result<(), String>,
) -> (ExitVote, Option<String>) {
    if !unsaved {
        return (ExitVote::Ready, None);
    }
    match choice {
        None => (ExitVote::Waiting, None),
        Some(ExitChoice::Cancel) => (ExitVote::Cancel, None),
        Some(ExitChoice::Discard) => (ExitVote::Ready, None),
        Some(ExitChoice::SaveAll) => match save_all() {
            Ok(()) => (ExitVote::Ready, None),
            Err(error) => (ExitVote::Waiting, Some(error)),
        },
    }
}

/// Draws the modal opened with `ui.open_popup(id)`. A failed save lands in `error` and keeps it open.
pub fn draw_exit_modal(
    ui: &Ui,
    id: &str,
    heading: &str,
    items: &[String],
    error: &mut Option<String>,
    can_save: bool,
    decide: impl FnOnce(Option<ExitChoice>) -> (ExitVote, Option<String>),
) -> ExitVote {
    let Some(_popup) = ui.begin_modal_popup_config(id).flags(WindowFlags::ALWAYS_AUTO_RESIZE).begin() else {
        return ExitVote::Waiting;
    };
    ui.text_wrapped(heading);
    for item in items {
        ui.text_wrapped(format!("* {item}"));
    }
    if let Some(error) = error.as_deref() {
        ui.text_colored([1.0, 0.4, 0.4, 1.0], error);
    }
    ui.separator();
    let mut choice = None;
    if can_save {
        if ui.button("Save all and quit") {
            choice = Some(ExitChoice::SaveAll);
        }
        ui.same_line();
    }
    if ui.button("Discard all and quit") {
        choice = Some(ExitChoice::Discard);
    }
    ui.same_line();
    if ui.button("Cancel") {
        choice = Some(ExitChoice::Cancel);
    }
    let (vote, failure) = decide(choice);
    *error = failure;
    if vote != ExitVote::Waiting {
        ui.close_current_popup();
    }
    vote
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_state_waits_then_follows_the_choice() {
        assert_eq!(exit_vote(false, None, || unreachable!()).0, ExitVote::Ready);
        assert_eq!(exit_vote(true, None, || unreachable!()).0, ExitVote::Waiting);
        assert_eq!(exit_vote(true, Some(ExitChoice::Cancel), || unreachable!()).0, ExitVote::Cancel);
        assert_eq!(exit_vote(true, Some(ExitChoice::Discard), || unreachable!()).0, ExitVote::Ready);
        assert_eq!(exit_vote(true, Some(ExitChoice::SaveAll), || Ok(())).0, ExitVote::Ready);
    }

    #[test]
    fn failed_save_keeps_the_guard_up() {
        let (vote, error) = exit_vote(true, Some(ExitChoice::SaveAll), || Err("disk full".into()));
        assert_eq!((vote, error.as_deref()), (ExitVote::Waiting, Some("disk full")));
    }
}
