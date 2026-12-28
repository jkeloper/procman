// How process code reports to the UI.

use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// Tests run real child processes without an app, so there may be no UI to report to.
#[derive(Clone)]
pub struct UiEvents {
    app: Option<AppHandle>,
    #[cfg(test)]
    reported: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>,
}

impl UiEvents {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app: Some(app),
            #[cfg(test)]
            reported: Default::default(),
        }
    }

    #[cfg(test)]
    pub fn none() -> Self {
        Self {
            app: None,
            reported: Default::default(),
        }
    }

    /// What a page would have received as `event`, in order.
    #[cfg(test)]
    pub fn reported(&self, event: &str) -> Vec<serde_json::Value> {
        let reported = self.reported.lock().unwrap();
        let wanted = reported.iter().filter(|(name, _)| name == event);
        wanted.map(|(_, payload)| payload.clone()).collect()
    }

    pub fn app(&self) -> Option<&AppHandle> {
        self.app.as_ref()
    }

    pub fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) -> tauri::Result<()> {
        #[cfg(test)]
        self.reported
            .lock()
            .unwrap()
            .push((event.into(), serde_json::to_value(&payload).unwrap()));
        match &self.app {
            Some(app) => app.emit(event, payload),
            None => Ok(()),
        }
    }
}
