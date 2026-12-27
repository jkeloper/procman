// How process code reports to the UI.

use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// Tests run real child processes without an app, so there may be no UI to report to.
#[derive(Clone)]
pub struct UiEvents(Option<AppHandle>);

impl UiEvents {
    pub fn new(app: AppHandle) -> Self {
        Self(Some(app))
    }

    #[cfg(test)]
    pub fn none() -> Self {
        Self(None)
    }

    pub fn app(&self) -> Option<&AppHandle> {
        self.0.as_ref()
    }

    pub fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) -> tauri::Result<()> {
        match &self.0 {
            Some(app) => app.emit(event, payload),
            None => Ok(()),
        }
    }
}
