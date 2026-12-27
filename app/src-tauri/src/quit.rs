// Quitting while scripts are running: ask first, then give every script the configured time.
//
// macOS asks the app delegate (`applicationShouldTerminate:`) before ⌘Q, the menu, the Dock, a
// log-out or `quit app` ends an app. Tauri leaves that method out, so none of them would ask;
// `install` adds it to Tauri's delegate.
//
// The question is a native alert and not part of the page, because quitting must also work when
// the page has crashed or the main window is gone.

use crate::commands::process::shutdown_timeout_ms;
use crate::process::ProcessManager;
use crate::state::AppState;
use objc2::ffi::class_addMethod;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Imp, Sel};
use objc2::{msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSApplicationTerminateReply,
};
use objc2_foundation::NSString;
use std::sync::{Arc, OnceLock};
use tauri::{AppHandle, Manager};

static APP: OnceLock<AppHandle> = OnceLock::new();

/// Call once, from Tauri's `setup`.
pub(crate) fn install(app: &AppHandle) {
    let _ = APP.set(app.clone());
    let delegate: Option<Retained<AnyObject>> =
        ns_app().and_then(|ns_app| unsafe { msg_send![&ns_app, delegate] });
    let added = delegate.is_some_and(|delegate| unsafe {
        class_addMethod(
            std::ptr::from_ref(delegate.class()).cast_mut(),
            sel!(applicationShouldTerminate:),
            std::mem::transmute::<ShouldTerminate, Imp>(should_terminate),
            c"Q@:@".as_ptr(),
        )
        .as_bool()
    });
    if !added {
        log::error!("quit: ⌘Q will stop running scripts without asking");
    }
}

/// Does what ⌘Q does.
pub(crate) fn request() {
    if let Some(ns_app) = ns_app() {
        // Once the current event is over: the alert runs an event loop of its own, and the caller
        // is still inside Tauri's.
        let nothing: Option<&AnyObject> = None;
        let () = unsafe {
            msg_send![&ns_app, performSelector: sel!(terminate:), withObject: nothing, afterDelay: 0.0f64]
        };
    }
}

pub(crate) async fn stop_all_scripts(state: &AppState, pm: &ProcessManager) {
    let timeout_ms = shutdown_timeout_ms(state).await;
    pm.kill_all_with_timeout(timeout_ms).await;
}

type ShouldTerminate =
    extern "C-unwind" fn(&AnyObject, Sel, &NSApplication) -> NSApplicationTerminateReply;

extern "C-unwind" fn should_terminate(
    _delegate: &AnyObject,
    _cmd: Sel,
    ns_app: &NSApplication,
) -> NSApplicationTerminateReply {
    let Some((app, pm)) = APP
        .get()
        .and_then(|app| Some((app, app.try_state::<ProcessManager>()?)))
    else {
        return NSApplicationTerminateReply::TerminateNow;
    };
    let reply = decide(pm.running_count(), |running| confirm(ns_app, running));
    if reply == NSApplicationTerminateReply::TerminateLater {
        // The window stays alive until the scripts have ended, and shows it.
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            stop_all_scripts(
                &app.state::<Arc<AppState>>(),
                &app.state::<ProcessManager>(),
            )
            .await;
            let _ = app.run_on_main_thread(|| {
                if let Some(ns_app) = self::ns_app() {
                    ns_app.replyToApplicationShouldTerminate(true);
                }
            });
        });
    }
    reply
}

/// `TerminateLater`: once the scripts are stopped.
fn decide(running: usize, confirm: impl FnOnce(usize) -> bool) -> NSApplicationTerminateReply {
    if running == 0 {
        NSApplicationTerminateReply::TerminateNow
    } else if confirm(running) {
        NSApplicationTerminateReply::TerminateLater
    } else {
        NSApplicationTerminateReply::TerminateCancel
    }
}

fn confirm(ns_app: &NSApplication, running: usize) -> bool {
    let (are, them) = match running {
        1 => ("process is", "it"),
        _ => ("processes are", "all of them"),
    };
    let alert = NSAlert::new(ns_app.mtm());
    alert.setMessageText(&NSString::from_str("Quit procman?"));
    alert.setInformativeText(&NSString::from_str(&format!(
        "{running} {are} still running. Quitting will stop {them}."
    )));
    alert.addButtonWithTitle(&NSString::from_str("Quit & stop all"));
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));
    // The Dock and a log-out ask apps to quit without bringing them to the front.
    ns_app.activate();
    alert.runModal() == NSAlertFirstButtonReturn
}

/// `None` off the main thread.
fn ns_app() -> Option<Retained<NSApplication>> {
    MainThreadMarker::new().map(NSApplication::sharedApplication)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quitting_asks_while_scripts_run_and_goes_by_the_answer() {
        let unasked = |_| panic!("nothing runs, so there is nothing to ask");
        assert_eq!(
            decide(0, unasked),
            NSApplicationTerminateReply::TerminateNow
        );
        assert_eq!(
            decide(2, |running| running == 2),
            NSApplicationTerminateReply::TerminateLater
        );
        assert_eq!(
            decide(2, |_| false),
            NSApplicationTerminateReply::TerminateCancel
        );
    }
}
