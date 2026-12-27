// FileSystem watcher for config.yaml — T09.
//
// LEARN (background file watching):
//   - `notify` crate provides a cross-platform FS event source. The
//     recommended watcher on macOS is FSEvents via `RecommendedWatcher`.
//   - Events fire on write/create/remove. We read the file once it was left
//     alone for 200ms, because editors and sync tools replace it in several
//     steps (rename+create, etc.), and in between it is missing or half written.
//   - We run the watcher on a dedicated OS thread since notify's callback
//     interface is sync.

use crate::config_store::ConfigStore;
use crate::state::AppState;
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(200);

/// Take over what other programs write to the config file, and call `changed` each time. The watch
/// is on when this returns.
pub fn spawn_config_watcher(state: Arc<AppState>, changed: impl Fn() + Send + 'static) {
    let config_path = state.config_path.clone();
    let (tx, rx) = channel::<notify::Result<Event>>();
    let mut watcher: RecommendedWatcher = match notify::recommended_watcher(tx.clone()) {
        Ok(w) => w,
        Err(e) => {
            log::error!("notify init failed: {e}");
            return;
        }
    };

    // Watch the parent directory — watching a non-existent file fails.
    let parent = match config_path.parent() {
        Some(p) => p.to_path_buf(),
        None => {
            log::error!("config path has no parent: {config_path:?}");
            return;
        }
    };
    if std::fs::create_dir_all(&parent).is_err() {
        log::error!("could not create {parent:?}");
        return;
    }
    if let Err(e) = watcher.watch(&parent, RecursiveMode::NonRecursive) {
        log::error!("watcher.watch failed: {e}");
        return;
    }
    // Read it once more: it may have changed since procman started.
    let missed = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(config_path.clone());
    let _ = tx.send(Ok(missed));

    thread::spawn(move || {
        let _watcher = watcher; // dropping it ends the watch
        while wait_for_change(&rx, &config_path) {
            // Acquire the lock FIRST, then load. If we read disk before
            // locking, a concurrent createScript on the tokio side could
            // write a newer version while we're sitting on a stale read,
            // and then we'd overwrite the in-memory state with that stale
            // copy, dropping freshly-added entries. Locking first means
            // any in-flight writes complete (their save is atomic) before
            // we read, and the read always reflects the current truth.
            let mut guard = state.config.blocking_lock();
            match ConfigStore::load(&config_path) {
                // Our own save, or no actual change — skip the callback so we
                // don't bombard the UI with redundant reload events.
                Ok(cfg) if *guard == cfg => {}
                Ok(cfg) => {
                    *guard = cfg;
                    drop(guard);
                    log::info!("config reloaded from disk");
                    changed();
                }
                // Missing or broken: keep what we have. The next change is
                // read again.
                Err(e) => log::warn!("reload failed: {e}"),
            }
        }
    });
}

/// Wait until the config file changed and was then left alone for a moment.
/// False when the watch has ended.
fn wait_for_change(events: &Receiver<notify::Result<Event>>, config_path: &Path) -> bool {
    let mut quiet_at: Option<Instant> = None;
    loop {
        let event = match quiet_at {
            None => events.recv().map_err(RecvTimeoutError::from),
            Some(at) => events.recv_timeout(at.saturating_duration_since(Instant::now())),
        };
        match event {
            Ok(Ok(event)) if is_change(&event, config_path) => {
                quiet_at = Some(Instant::now() + DEBOUNCE);
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// When the whole folder is swapped, macOS reports the folder and not the file.
fn is_change(event: &Event, config_path: &Path) -> bool {
    let is_ours = |path: &Path| path == config_path || Some(path) == config_path.parent();
    event.paths.iter().any(|path| is_ours(path))
        && matches!(
            event.kind,
            EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{wait_until, Lab};
    use crate::types::AppConfig;
    use notify::event::{CreateKind, RemoveKind};
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::sync::Mutex;

    const LONGER_THAN_THE_DEBOUNCE: Duration = DEBOUNCE.saturating_mul(3);

    /// A config file with the project "shop", which procman has read and watches.
    struct Watched {
        lab: Lab,
        state: Arc<AppState>,
        /// The projects procman had each time it reported a change.
        reported: Arc<Mutex<Vec<Vec<String>>>>,
    }

    fn projects(config: &AppConfig) -> Vec<String> {
        config.projects.iter().map(|p| p.name.clone()).collect()
    }

    impl Watched {
        fn new() -> Self {
            Self::after_reading(|shop| shop)
        }

        /// `read` gives what procman got from the file when it started.
        fn after_reading(read: impl FnOnce(AppConfig) -> AppConfig) -> Self {
            let lab = Lab::new();
            let mut config = lab.config(vec![]);
            config.projects[0].name = "shop".into();
            let state = Arc::new(lab.state(read(config)));
            let reported = Arc::default();
            let watched = Self {
                lab,
                state,
                reported,
            };
            watched.write("shop");
            // macOS often still reports what was written just before a watch began.
            thread::sleep(DEBOUNCE);
            let (state, reported) = (Arc::clone(&watched.state), Arc::clone(&watched.reported));
            spawn_config_watcher(Arc::clone(&watched.state), move || {
                let now = projects(&state.config.blocking_lock());
                reported.lock().unwrap().push(now);
            });
            watched
        }

        /// Another program writes a config with one project.
        fn write(&self, project: &str) {
            self.write_to(&self.state.config_path, project);
        }

        fn write_to(&self, path: &Path, project: &str) {
            let mut config = self.lab.config(vec![]);
            config.projects[0].name = project.into();
            fs::write(path, serde_yaml::to_string(&config).unwrap()).unwrap();
        }

        fn remove(&self) {
            fs::remove_file(&self.state.config_path).unwrap();
        }

        /// Any change in procman writes the whole file.
        async fn change_the_theme(&self) {
            let change = |config: &mut AppConfig| config.settings.theme = "dark".into();
            self.state.mutate(change).await.unwrap();
        }

        fn on_disk(&self) -> Vec<String> {
            let yaml = fs::read(&self.state.config_path).unwrap();
            projects(&serde_yaml::from_slice(&yaml).unwrap())
        }

        fn reported(&self) -> Vec<Vec<String>> {
            self.reported.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn projects_are_not_lost_while_the_file_is_missing() {
        let watched = Watched::new();

        watched.remove();
        tokio::time::sleep(LONGER_THAN_THE_DEBOUNCE).await;
        watched.change_the_theme().await;

        assert_eq!(watched.on_disk(), ["shop"]);
        assert!(watched.reported().is_empty(), "{:?}", watched.reported());
    }

    /// For example at login, while a sync tool replaces it.
    #[tokio::test]
    async fn projects_are_not_lost_if_the_file_is_missing_just_when_procman_starts() {
        let watched = Watched::after_reading(|_shop| AppConfig::default());

        wait_until(|| watched.reported() == [["shop"]]).await;
        watched.change_the_theme().await;

        assert_eq!(watched.on_disk(), ["shop"]);
    }

    #[tokio::test]
    async fn a_file_that_was_missing_for_a_moment_is_read_when_it_is_back() {
        let watched = Watched::new();

        watched.remove();
        tokio::time::sleep(DEBOUNCE / 2).await;
        watched.write("blog");

        wait_until(|| watched.reported() == [["blog"]]).await;
        assert_eq!(watched.reported(), [["blog"]]);
        // Reading it is not a change that has to be read again.
        let touched = || {
            fs::metadata(&watched.state.config_path)
                .unwrap()
                .ctime_nsec()
        };
        let once = touched();
        tokio::time::sleep(LONGER_THAN_THE_DEBOUNCE).await;
        assert_eq!(touched(), once);
    }

    /// A backup of the folder is moved into its place. macOS reports nothing about the file then.
    #[tokio::test]
    async fn a_file_that_comes_back_with_its_folder_is_read() {
        let watched = Watched::new();
        let folder = watched.lab.dir.path();
        let backup = tempfile::tempdir().unwrap().keep();
        watched.write_to(&backup.join("config.yaml"), "blog");

        fs::rename(folder, backup.join("before")).unwrap();
        tokio::time::sleep(LONGER_THAN_THE_DEBOUNCE).await;
        fs::rename(&backup, folder).unwrap();

        wait_until(|| watched.reported() == [["blog"]]).await;
        watched.change_the_theme().await;
        assert_eq!(watched.on_disk(), ["blog"]);
    }

    #[tokio::test]
    async fn an_edit_is_reported_and_procmans_own_save_is_not() {
        let watched = Watched::new();

        watched.change_the_theme().await;
        tokio::time::sleep(LONGER_THAN_THE_DEBOUNCE).await;
        assert!(watched.reported().is_empty(), "{:?}", watched.reported());

        watched.write("blog");
        wait_until(|| watched.reported() == [["blog"]]).await;
        assert_eq!(watched.reported(), [["blog"]]);
    }

    /// The log database is in the same folder and can change all the time.
    #[tokio::test]
    async fn other_files_do_not_hold_up_an_edit() {
        let watched = Watched::new();
        let log = watched.state.config_path.with_file_name("logs.db");

        watched.write("blog");
        let read = wait_until(|| {
            fs::write(&log, "a line").unwrap();
            watched.reported() == [["blog"]]
        });
        assert!(read.await, "{:?}", watched.reported());
    }

    /// Another program writes the file in six steps with short pauses.
    #[test]
    fn a_file_that_is_still_being_written_is_not_read_yet() {
        let file = Path::new("/procman/config.yaml");
        let steps = [
            EventKind::Remove(RemoveKind::File),
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Any),
        ];
        let (tx, rx) = channel();
        let events = tx.clone(); // the watch goes on after the last step
        let writer = thread::spawn(move || {
            let write = |step| {
                thread::sleep(DEBOUNCE / 4);
                let now = Instant::now();
                let event = Event::new(step).add_path(file.into());
                events.send(Ok(event)).unwrap();
                now
            };
            steps.into_iter().cycle().take(6).map(write).collect()
        });

        assert!(wait_for_change(&rx, file));
        let read = Instant::now();

        let written: Vec<Instant> = writer.join().unwrap();
        // What is still in the queue was written after that.
        let before = &written[..written.len() - rx.try_iter().count()];
        let pause = read - *before.last().unwrap();
        assert!(pause >= DEBOUNCE, "it was read {pause:?} after a step");
    }
}
