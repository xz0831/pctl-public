//! `pctl view`: the document reader (mdv) with pctl's clipboard and `tell` behind its hooks.
use crate::{
    Core, clipboard,
    tell::{self, Verdict},
};
use anyhow::{Result, anyhow};
use mdv::view::{AskOutcome, AskRequest, CopyOutcome, Hooks, ViewOptions};
use std::path::Path;

/// The reader asks `pctl` about sessions; it must be this binary on this state, not an installed one.
pub(crate) fn export_env(core: &Core) {
    // SAFETY: called from the command's own thread (or the app's start) before any other thread
    // reads the environment.
    unsafe {
        if let Ok(exe) = std::env::current_exe() {
            std::env::set_var("PCTL_BIN", exe);
        }
        std::env::set_var("PCTL_STATE", &core.state);
        std::env::set_var("PCTL_TMUX", &core.tmux);
    }
}

pub fn run(core: &Core, path: &Path, options: ViewOptions, remote: bool) -> Result<()> {
    export_env(core);
    mdv::view::run(path, options, hooks(core, remote)).map_err(|e| anyhow!(e))
}

/// `remote`: the person is not at this computer (the app shows it from another one).
pub fn hooks(core: &Core, remote: bool) -> Hooks {
    let core = core.clone();
    Hooks {
        copy: Box::new(move |text| copy(text, remote)),
        ask: Box::new(move |request| ask(&core, request)),
    }
}

/// The `tell` behind a question, for a cell of the app rather than a `pctl view` process.
pub fn ask_hook(core: &Core) -> impl FnMut(&AskRequest) -> AskOutcome + use<> {
    let core = core.clone();
    move |request| ask(&core, request)
}

/// Use the same clipboard routing as an app drag. Never copy on the SSH server's desktop.
pub(crate) fn copy(text: &str, remote: bool) -> CopyOutcome {
    // The status line is a few characters wide in a narrow cell; the app copies a mouse drag itself.
    if remote {
        return CopyOutcome::Failed("drag to copy".into());
    }
    if text.len() >= clipboard::MAX_COPY {
        return CopyOutcome::Failed(format!(
            "too long to copy ({} characters)",
            text.chars().count()
        ));
    }
    match clipboard::copy_text(text) {
        Ok(way) => copy_outcome(&way, way.send_osc52()),
        Err(error) => CopyOutcome::Failed(error.to_string()),
    }
}

/// Only a copy known to have landed is `Copied`; a terminal known to drop OSC 52 is a failure.
fn copy_outcome(way: &clipboard::CopyWay, sent: bool) -> CopyOutcome {
    if way.command_ok {
        CopyOutcome::Copied
    } else if way.vte {
        CopyOutcome::Failed("this terminal ignores copying: Shift+drag, then ctrl+shift+c".into())
    } else if way.send_osc52() && sent {
        CopyOutcome::SentToTerminal
    } else {
        CopyOutcome::Failed("clipboard unavailable; Shift+drag and use your terminal's Copy".into())
    }
}

/// `tell` the recipient the question, if it is still the run the reader checked.
fn ask(core: &Core, request: &AskRequest) -> AskOutcome {
    let who = &request.recipient;
    let session = match core.session_get(&who.name) {
        Ok(s)
            if s["run_id"] == who.run_id.as_str()
                && s["agent_id"] == who.agent_id.as_str()
                && s["project"] == who.project.as_str()
                // Only ordinary document questions require the project's current main.
                && (who.policy != mdv::threads::RecipientPolicy::ProjectMain || s["project_main"] == true) =>
        {
            s
        }
        Ok(_) => return AskOutcome::Failed("no recipient: main or run changed; try again".into()),
        Err(e) => return AskOutcome::Failed(format!("{e:#}")),
    };
    let expected = serde_json::json!({"agent_id":who.agent_id,"run":who.run_id,"harness":session["harness"],"conversation":session["conversation"]});
    let _expected = match crate::session::Expecting::enter(core, &who.name, Some(&expected)) {
        Ok(guard) => guard,
        Err(e) => return AskOutcome::Failed(format!("{e:#}")),
    };
    ask_outcome(&tell::run(
        core,
        &tell::Request {
            to: who.name.clone(),
            text: request.message.clone(),
            wait: false,
            context: None,
            from_line: None,
            herdr: None,
        },
    ))
}

/// The words are the ones the reader's delivery state looks for.
fn ask_outcome(out: &tell::Outcome) -> AskOutcome {
    match out.result {
        Verdict::Blocked => AskOutcome::Blocked,
        Verdict::Reached => AskOutcome::Delivered("Reached".into()),
        Verdict::Queued => AskOutcome::Delivered("Queued".into()),
        Verdict::TypedUnconfirmed => AskOutcome::Delivered("Typed but unconfirmed".into()),
        // tell keeps it and delivers it once the main can take it: done here, so no resend.
        Verdict::QueuedBlocked => AskOutcome::Delivered("Held until unblocked".into()),
        Verdict::QueuedTyping => AskOutcome::Delivered("Held until typing ends".into()),
        Verdict::Held => AskOutcome::Delivered("Held until the session is restored".into()),
        v if v.exit_code() == 0 => AskOutcome::Delivered(out.plain()),
        v => AskOutcome::Failed(out.note.clone().unwrap_or_else(|| v.name().into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn way(command_ok: bool, honours_osc52: bool, vte: bool) -> clipboard::CopyWay {
        clipboard::CopyWay {
            command_ok,
            honours_osc52,
            vte,
        }
    }

    #[test]
    fn a_document_on_another_computer_is_not_copied_by_a_command_here() {
        assert!(matches!(
            copy("text", true),
            CopyOutcome::Failed(why) if why.contains("drag")
        ));
    }

    #[test]
    fn copy_result_is_honest() {
        assert_eq!(
            copy_outcome(&way(true, false, true), true),
            CopyOutcome::Copied
        );
        assert_eq!(
            copy_outcome(&way(false, true, false), true),
            CopyOutcome::SentToTerminal
        );
        assert!(matches!(
            copy_outcome(&way(false, false, false), true),
            CopyOutcome::Failed(_)
        ));
        assert!(matches!(
            copy_outcome(&way(false, false, true), true),
            CopyOutcome::Failed(why) if why.contains("Shift+drag")
        ));
        // Nothing reached the terminal and no command ran: not "Copied", not "sent".
        assert!(matches!(
            copy_outcome(&way(false, true, false), false),
            CopyOutcome::Failed(_)
        ));
    }

    #[test]
    fn tell_verdicts_map_to_ask_outcomes() {
        let out = |v, note: Option<&str>| tell::Outcome {
            status: None,
            result: v,
            to: "x-main".into(),
            context: None,
            reply: None,
            note: note.map(String::from),
            queue: None,
            dialog: false,
            cleanup: false,
            warning: None,
            stalled: false,
            log_origin: None,
        };
        assert_eq!(
            ask_outcome(&out(Verdict::Reached, None)),
            AskOutcome::Delivered("Reached".into())
        );
        assert_eq!(
            ask_outcome(&out(Verdict::Queued, None)),
            AskOutcome::Delivered("Queued".into())
        );
        assert_eq!(
            ask_outcome(&out(Verdict::QueuedTyping, None)),
            AskOutcome::Delivered("Held until typing ends".into())
        );
        assert_eq!(
            ask_outcome(&out(
                Verdict::MixedDraft,
                Some("review draft before resending")
            )),
            AskOutcome::Failed("review draft before resending".into())
        );
        assert_eq!(
            ask_outcome(&out(Verdict::Blocked, Some("waits"))),
            AskOutcome::Blocked
        );
        assert_eq!(
            ask_outcome(&out(Verdict::NotSent, Some("the session is stopped"))),
            AskOutcome::Failed("the session is stopped".into())
        );
        assert_eq!(
            ask_outcome(&out(Verdict::NoConnection, None)),
            AskOutcome::Failed("no_connection".into())
        );
    }
}
